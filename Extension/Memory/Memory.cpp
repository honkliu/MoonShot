#include "Memory.h"
#include "IndexContext.h"

#include <chrono>
#include <cstdio>
#include <fstream>
#include <map>
#include <set>
#include <stdexcept>
#ifdef _WIN32
#include <windows.h>
#include <io.h>
#else
#include <fcntl.h>
#include <sys/file.h>
#include <unistd.h>
#endif

namespace moonshot::memory {
namespace {
using Json = nlohmann::json;
using Namespace = std::vector<std::string>;
using Identity = std::pair<Namespace, std::string>;

struct WorkspaceLock {
#ifdef _WIN32
    HANDLE handle = INVALID_HANDLE_VALUE;
    ~WorkspaceLock() { if (handle != INVALID_HANDLE_VALUE) CloseHandle(handle); }
    void Open(const std::filesystem::path& path) {
        handle = CreateFileW(path.c_str(), GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        OVERLAPPED overlapped{};
        if (handle == INVALID_HANDLE_VALUE || !LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, MAXDWORD, MAXDWORD, &overlapped))
            throw std::runtime_error("workspace is already open; use one shared --listen server");
    }
#else
    int handle = -1;
    ~WorkspaceLock() { if (handle >= 0) close(handle); }
    void Open(const std::filesystem::path& path) {
        handle = open(path.c_str(), O_CREAT | O_RDWR, 0600);
        if (handle < 0 || flock(handle, LOCK_EX | LOCK_NB) != 0)
            throw std::runtime_error("workspace is already open; use one shared --listen server");
    }
#endif
};

Namespace ReadNamespace(const Json& value, const char* field) {
    if (!value.contains(field) || !value.at(field).is_array())
        throw std::invalid_argument("namespace must be a string array");
    Namespace result;
    for (const auto& part : value.at(field)) {
        if (!part.is_string() || part.get_ref<const std::string&>().empty())
            throw std::invalid_argument("namespace components must be nonempty strings");
        result.push_back(part.get<std::string>());
    }
    return result;
}

Identity ReadIdentity(const Json& value) {
    auto ns = ReadNamespace(value, "namespace");
    if (ns.empty()) throw std::invalid_argument("record namespace must not be empty");
    if (!value.contains("key") || !value.at("key").is_string() || value.at("key").get_ref<const std::string&>().empty())
        throw std::invalid_argument("key must be a nonempty string");
    return {std::move(ns), value.at("key").get<std::string>()};
}

size_t Page(const Json& request, const char* field, size_t fallback) {
    if (!request.contains(field)) return fallback;
    const auto& value = request.at(field);
    if (!value.is_number_integer() || (!value.is_number_unsigned() && value.get<int64_t>() < 0))
        throw std::invalid_argument(std::string(field) + " must be a nonnegative integer");
    auto result = value.get<uint64_t>();
    if (result > SIZE_MAX) throw std::invalid_argument("pagination overflow");
    return static_cast<size_t>(result);
}

bool MatchesFilter(const Json& value, const Json& filter) {
    if (!filter.is_object()) throw std::invalid_argument("filter must be an object");
    bool all = true;
    for (const auto& [field, expected] : filter.items()) {
        const Json actual = value.contains(field) ? value.at(field) : Json(nullptr);
        bool hasOperator = false;
        if (expected.is_object()) for (auto it = expected.begin(); it != expected.end(); ++it) hasOperator |= it.key().starts_with('$');
        if (!hasOperator) { all &= actual == expected; continue; }
        bool matched = true;
        for (const auto& [op, operand] : expected.items()) {
            if (op == "$eq") matched &= actual == operand;
            else if (op == "$ne") matched &= actual != operand;
            else if (op == "$in" || op == "$nin") {
                if (!operand.is_array()) throw std::invalid_argument("membership filter requires an array");
                const bool contains = std::find(operand.begin(), operand.end(), actual) != operand.end();
                matched &= op == "$in" ? contains : !contains;
            } else if (op == "$gt" || op == "$gte" || op == "$lt" || op == "$lte") {
                const bool comparable = (actual.is_number() && operand.is_number()) || (actual.is_string() && operand.is_string());
                matched &= comparable && (op == "$gt" ? actual > operand : op == "$gte" ? actual >= operand : op == "$lt" ? actual < operand : actual <= operand);
            } else throw std::invalid_argument("unsupported filter operator: " + op);
        }
        all &= matched;
    }
    return all;
}

void ValidateIndex(const Json& index) {
    if (index.is_null() || index.is_boolean()) return;
    if (index.is_array() && std::all_of(index.begin(), index.end(), [](const Json& v) { return v.is_string() && !v.get_ref<const std::string&>().empty(); })) return;
    throw std::invalid_argument("index must be null, a boolean, or an array of nonempty field paths");
}

void SelectedText(const Json& value, const std::string& path, std::vector<std::string>& out) {
    if (path.empty() || path == "$") { out.push_back(value.dump()); return; }
    auto selection = path;
    std::replace(selection.begin(), selection.end(), '[', '.');
    std::erase(selection, ']');
    const auto dot = selection.find('.');
    const auto head = selection.substr(0, dot);
    const auto tail = dot == std::string::npos ? std::string{} : selection.substr(dot + 1);
    if (head == "*" && (value.is_array() || value.is_object())) for (const auto& child : value) SelectedText(child, tail, out);
    else if (value.is_array() && !head.empty() && std::all_of(head.begin(), head.end(), [](char c) { return c >= '0' && c <= '9'; })) {
        const auto index = std::stoull(head);
        if (index < value.size()) SelectedText(value.at(index), tail, out);
    } else if (value.is_object() && value.contains(head)) SelectedText(value.at(head), tail, out);
}

uint64_t Now() {
    return static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count());
}
}

struct MemoryStore::Impl {
    WorkspaceLock lock;
    std::filesystem::path logPath;
    std::map<Identity, Json> items;
    uint64_t revision = 0;
    std::unique_ptr<IndexContext> index;
    std::vector<Identity> indexed;
    bool poisoned = false;

    explicit Impl(const std::filesystem::path& directory) {
        std::filesystem::create_directories(directory);
        lock.Open(directory / "memory.lock");
        logPath = directory / "records.jsonl";
        if (!std::filesystem::exists(logPath)) { std::ofstream create(logPath, std::ios::binary); if (!create) throw std::runtime_error("cannot create record log"); }
        std::ifstream input(logPath, std::ios::binary);
        if (!input) throw std::runtime_error("cannot read record log");
        const std::string bytes((std::istreambuf_iterator<char>(input)), std::istreambuf_iterator<char>());
        if (input.bad()) throw std::runtime_error("cannot read complete record log");
        const auto newline = bytes.rfind('\n');
        const size_t committed = newline == std::string::npos ? 0 : newline + 1;
        size_t start = 0;
        while (start < committed) {
            const auto end = bytes.find('\n', start);
            if (end == start) throw std::runtime_error("invalid empty event");
            if (end != start) {
                const auto event = Json::parse(bytes.substr(start, end - start));
                if (!event.contains("revision") || !event.at("revision").is_number_unsigned() || event.at("revision").get<uint64_t>() != revision + 1)
                    throw std::runtime_error("nonsequential event revision");
                const auto op = event.at("op").get<std::string>();
                if (op == "put") {
                    const auto& item = event.at("item");
                    const auto id = ReadIdentity(item);
                    if (!item.at("value").is_object() || item.at("revision") != event.at("revision") || !item.at("created_at").is_number_unsigned() || !item.at("updated_at").is_number_unsigned())
                        throw std::runtime_error("invalid stored item");
                    ValidateIndex(item.value("index", Json(nullptr)));
                    items[id] = item;
                } else if (op == "delete") items.erase(ReadIdentity(event));
                else throw std::runtime_error("invalid stored operation");
                ++revision;
            }
            start = end + 1;
        }
        input.close();
        if (committed != bytes.size()) std::filesystem::resize_file(logPath, committed);
    }

    void Append(const Json& event) {
        const auto bytes = event.dump() + "\n";
        FILE* file = nullptr;
#ifdef _WIN32
        _wfopen_s(&file, logPath.c_str(), L"ab");
#else
        file = fopen(logPath.c_str(), "ab");
#endif
        if (!file) { poisoned = true; throw std::runtime_error("cannot append record log"); }
        bool success = fwrite(bytes.data(), 1, bytes.size(), file) == bytes.size();
        success = fflush(file) == 0 && success;
#ifdef _WIN32
        success = _commit(_fileno(file)) == 0 && success;
#else
        success = fsync(fileno(file)) == 0 && success;
#endif
        success = fclose(file) == 0 && success;
        if (!success) { poisoned = true; throw std::runtime_error("cannot durably append record log; reopen workspace"); }
        ++revision;
        index.reset();
    }

    void BuildIndex() {
        if (index) return;
        auto next = std::make_unique<IndexContext>();
        indexed.clear();
        for (const auto& [id, item] : items) {
            if (item.value("index", Json(nullptr)) == false) continue;
            Document doc;
            doc.doc_id = indexed.size();
            doc.path = "memory:" + std::to_string(item.at("revision").get<uint64_t>());
            doc.title = id.second;
            const auto paths = item.value("index", Json(nullptr));
            if (paths.is_array()) {
                std::vector<std::string> text;
                for (const auto& path : paths) SelectedText(item.at("value"), path.get<std::string>(), text);
                for (const auto& part : text) doc.body += part + "\n";
            } else doc.body = item.at("value").dump();
            next->AddDocument(doc, false);
            indexed.push_back(id);
        }
        next->Build();
        index = std::move(next);
    }

    Json History(const Json& request) const {
        const auto prefix = ReadNamespace(request, "namespace");
        const auto after = Page(request, "after_revision", 0), limit = Page(request, "limit", 50);
        if (request.contains("key") && !request.at("key").is_string()) throw std::invalid_argument("key must be a string");
        std::ifstream input(logPath, std::ios::binary);
        if (!input) throw std::runtime_error("cannot read record log");
        Json result = Json::array();
        for (std::string line; result.size() < limit && std::getline(input, line);) {
            if (line.empty()) continue;
            const auto event = Json::parse(line);
            if (event.at("revision").get<uint64_t>() <= after) continue;
            const auto id = ReadIdentity(event.contains("item") ? event.at("item") : event);
            if (prefix.size() <= id.first.size() && std::equal(prefix.begin(), prefix.end(), id.first.begin()) && (!request.contains("key") || request.at("key") == id.second)) result.push_back(event);
        }
        return result;
    }

    Json Execute(const Json& request) {
        if (poisoned) throw std::runtime_error("workspace requires reopening after a persistence failure");
        const auto op = request.at("op").get<std::string>();
        if (op == "get") {
            const auto id = ReadIdentity(request);
            if (request.contains("revision")) {
                const auto requested = Page(request, "revision", 0);
                if (!requested) throw std::invalid_argument("revision must be a positive integer");
                const auto events = History({{"namespace", id.first}, {"key", id.second}, {"after_revision", requested - 1}, {"limit", 1}});
                if (!events.empty() && events[0].at("revision") == requested && events[0].contains("item") && ReadIdentity(events[0].at("item")) == id) return events[0].at("item");
                return nullptr;
            }
            const auto found = items.find(id);
            return found == items.end() ? Json(nullptr) : found->second;
        }
        if (op == "history") return History(request);
        if (op == "put") {
            const auto id = ReadIdentity(request);
            const auto& value = request.at("value");
            if (!value.is_object()) throw std::invalid_argument("value must be a JSON object");
            const auto policy = request.value("index", Json(nullptr));
            ValidateIndex(policy);
            const auto now = Now();
            const auto old = items.find(id);
            Json item = {{"namespace", id.first}, {"key", id.second}, {"value", value}, {"created_at", old == items.end() ? now : old->second.at("created_at").get<uint64_t>()}, {"updated_at", now}, {"revision", revision + 1}, {"index", policy}};
            Append({{"op", "put"}, {"revision", revision + 1}, {"item", item}});
            items[id] = item;
            return item;
        }
        if (op == "delete") {
            const auto id = ReadIdentity(request);
            const bool existed = items.contains(id);
            if (existed) { Append({{"op", "delete"}, {"revision", revision + 1}, {"namespace", id.first}, {"key", id.second}}); items.erase(id); }
            return existed;
        }
        if (op == "search") {
            const auto prefix = ReadNamespace(request, "namespace");
            const auto limit = Page(request, "limit", 10), offset = Page(request, "offset", 0);
            const auto filter = request.value("filter", Json(nullptr));
            if (!filter.is_null()) MatchesFilter(Json::object(), filter);
            const auto queryValue = request.value("query", Json(nullptr));
            if (!queryValue.is_null() && !queryValue.is_string()) throw std::invalid_argument("query must be a string or null");
            const auto query = queryValue.is_null() ? std::string{} : queryValue.get<std::string>();
            std::vector<std::pair<Identity, Json>> candidates;
            if (query.find_first_not_of(" \r\n\t") == std::string::npos) {
                for (const auto& [id, item] : items) candidates.emplace_back(id, nullptr);
                std::sort(candidates.begin(), candidates.end(), [&](const auto& a, const auto& b) { return items.at(a.first).at("revision").template get<uint64_t>() > items.at(b.first).at("revision").template get<uint64_t>(); });
            } else {
                BuildIndex();
                if (indexed.empty()) return Json::array();
                if (indexed.size() > INT_MAX) throw std::runtime_error("too many indexed documents");
                for (const auto& hit : index->Enqueue(query.c_str(), {}, "TB", static_cast<int>(indexed.size())).Wait()) {
                    const auto docId = ReaderDocumentIDValue(hit.doc_id);
                    if (docId < indexed.size()) candidates.emplace_back(indexed[docId], hit.score);
                }
                std::sort(candidates.begin(), candidates.end(), [](const auto& a, const auto& b) { return a.second != b.second ? a.second > b.second : a.first < b.first; });
            }
            Json result = Json::array();
            size_t skipped = 0;
            for (const auto& [id, score] : candidates) {
                if (result.size() >= limit) break;
                const auto& item = items.at(id);
                if (prefix.size() > id.first.size() || !std::equal(prefix.begin(), prefix.end(), id.first.begin()) || (!filter.is_null() && !MatchesFilter(item.at("value"), filter))) continue;
                if (skipped < offset) { ++skipped; continue; }
                auto found = item;
                found["score"] = score;
                result.push_back(std::move(found));
            }
            return result;
        }
        if (op == "list_namespaces") {
            const auto prefix = request.contains("prefix") ? ReadNamespace(request, "prefix") : Namespace{};
            const auto suffix = request.contains("suffix") ? ReadNamespace(request, "suffix") : Namespace{};
            const auto depth = Page(request, "max_depth", SIZE_MAX), limit = Page(request, "limit", 100), offset = Page(request, "offset", 0);
            std::set<Namespace> namespaces;
            for (const auto& [id, item] : items) {
                const auto& ns = id.first;
                if (prefix.size() > ns.size() || suffix.size() > ns.size()) continue;
                if (!std::equal(prefix.begin(), prefix.end(), ns.begin(), [](const auto& a, const auto& b) { return a == "*" || a == b; }) || !std::equal(suffix.rbegin(), suffix.rend(), ns.rbegin(), [](const auto& a, const auto& b) { return a == "*" || a == b; })) continue;
                namespaces.emplace(ns.begin(), ns.begin() + std::min(depth, ns.size()));
            }
            Json result = Json::array();
            size_t skipped = 0;
            for (const auto& ns : namespaces) { if (result.size() >= limit) break; if (skipped++ < offset) continue; result.push_back(ns); }
            return result;
        }
        if (op == "info") return {{"engine", "moonshot"}, {"records", items.size()}, {"revision", revision}};
        throw std::invalid_argument("unsupported operation: " + op);
    }
};

MemoryStore::MemoryStore(const std::filesystem::path& directory) : impl_(std::make_unique<Impl>(directory)) {}
MemoryStore::~MemoryStore() = default;
Json MemoryStore::Execute(const Json& request) { return impl_->Execute(request); }
Json MemoryStore::Respond(const Json& request) {
    try { return {{"ok", true}, {"result", Execute(request)}}; }
    catch (const std::exception& error) { return {{"ok", false}, {"error", error.what()}}; }
}
}
