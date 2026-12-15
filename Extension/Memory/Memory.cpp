#include "Memory.h"
#include "Source.h"
#include "IndexContext.h"

#include <charconv>
#include <chrono>
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <map>
#include <mutex>
#include <optional>
#include <set>
#include <sstream>
#include <stdexcept>
#include <thread>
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

std::string PathText(const std::filesystem::path& path) {
    const auto text = path.u8string();
    return {text.begin(), text.end()};
}

std::filesystem::path DeltaPath(std::filesystem::path path) {
    const auto extension = path.extension();
    if (extension.empty()) path += ".delta.idx";
    else { path.replace_extension(); path += ".delta"; path += extension; }
    return path;
}

struct NativeDiagnostics {
    static std::mutex mutex;
    std::lock_guard<std::mutex> guard{mutex};
    std::streambuf* previous = std::cout.rdbuf(std::cerr.rdbuf());
    ~NativeDiagnostics() { std::cout.rdbuf(previous); }
};
std::mutex NativeDiagnostics::mutex;

bool MergeNative(IndexContext& index, const std::filesystem::path& output) {
    NativeDiagnostics diagnostics;
    return index.Merge(PathText(output).c_str());
}

#ifndef _WIN32
int OpenPublishedFile(const std::filesystem::path& path, int flags) {
    // Windows-backed POSIX mounts can briefly retain a negative lookup after
    // rename succeeds. Do not hand the published name to native readers yet.
    for (unsigned attempt = 0;; ++attempt) {
        const int file = open(path.c_str(), flags);
        if (file >= 0) return file;
        if (errno != ENOENT || attempt == 8)
            throw std::runtime_error("cannot open published memory index: " + PathText(path));
        std::this_thread::sleep_for(std::chrono::milliseconds(1u << attempt));
    }
}
#endif

void PublishFile(const std::filesystem::path& temporary, const std::filesystem::path& target) {
#ifdef _WIN32
    const auto file = CreateFileW(temporary.c_str(), GENERIC_WRITE, FILE_SHARE_READ, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) throw std::runtime_error("cannot flush memory index");
    const bool flushed = FlushFileBuffers(file) != 0;
    CloseHandle(file);
    if (!flushed || !MoveFileExW(temporary.c_str(), target.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
        throw std::runtime_error("cannot publish memory index: Windows error " + std::to_string(GetLastError()));
#else
    const int file = OpenPublishedFile(temporary, O_WRONLY);
    const bool flushed = fsync(file) == 0;
    close(file);
    if (!flushed) throw std::runtime_error("cannot flush memory index");
    std::filesystem::rename(temporary, target);
    const int directory = open(target.parent_path().c_str(), O_RDONLY | O_DIRECTORY);
    if (directory < 0) throw std::runtime_error("cannot flush index directory");
    const bool directoryFlushed = fsync(directory) == 0;
    close(directory);
    if (!directoryFlushed) throw std::runtime_error("cannot flush index directory");
    const int published = OpenPublishedFile(target, O_RDONLY);
    close(published);
#endif
}

void SaveEmptyIndex(const std::filesystem::path& path) {
    IndexFileHeader header{};
    std::memcpy(header.IFH_Magic, INDEX_FILE_MAGIC, sizeof(INDEX_FILE_MAGIC));
    header.IFH_Version = INDEX_FORMAT_VERSION;
    const auto end = sizeof(header) + PATH_PREFIX_SIDECAR_BYTES;
    header.IFH_HeadTermEntryOffset = header.IFH_LeafTermBlockOffset = header.IFH_DocDataOffset = end;
    header.IFH_IndexBlockOffset = header.IFH_TermMphfHeaderOffset = end;
    header.IFH_TermMphfDisplacementOffset = header.IFH_TermMphfEntryOffset = end;
    IndexBlockTable table;
    std::vector<uint8_t> sidecar(PATH_PREFIX_SIDECAR_BYTES);
    const PathPrefixSidecarHeader prefixHeader{};
    std::memcpy(sidecar.data(), &prefixHeader, sizeof(prefixHeader));
    if (!IndexSerializer::Save(header, table, nullptr, sidecar.data(), PathText(path).c_str()))
        throw std::runtime_error("cannot save empty memory index");
}

std::unique_ptr<IndexContext> LoadNativeIndex(const std::filesystem::path& path, bool loadDelta = false) {
    const auto text = PathText(path);
    if (!IndexSerializer::IsValidIndex(text.c_str())) throw std::runtime_error("invalid memory index: " + text);
    auto result = std::make_unique<IndexContext>("", text.c_str(), loadDelta);
    if (std::memcmp(result->GetIndexFileHeader().IFH_Magic, INDEX_FILE_MAGIC, sizeof(INDEX_FILE_MAGIC)) != 0)
        throw std::runtime_error("cannot load memory index: " + text);
    return result;
}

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

std::filesystem::path Suffixed(std::filesystem::path path, const char* suffix) {
    path += suffix;
    return path;
}

void RemoveIfPresent(const std::filesystem::path& path) {
    std::error_code ignored;
    std::filesystem::remove(path, ignored);
}

uint64_t DeltaLimit() {
    constexpr uint64_t fallback = 1024;
    const char* text = std::getenv("MOONSHOT_MEMORY_DELTA_LIMIT");
    if (!text || !*text) return fallback;
    uint64_t value = 0;
    const auto end = text + std::strlen(text);
    const auto [last, error] = std::from_chars(text, end, value);
    return error == std::errc{} && last == end && value > 0 ? value : fallback;
}
}

struct MemoryStore::Impl {
    WorkspaceLock lock;
    WorkspaceLock indexLock;
    std::filesystem::path logPath;
    std::filesystem::path indexPath;
    uint64_t baseFirstDocument = 0;
    uint64_t baseDocuments = 0;
    uint64_t memoryFirstDocument = 0;
    uint64_t originalDocuments = 0;
    std::map<uint64_t, std::pair<uint64_t, uint64_t>> sources;
    std::map<Identity, Json> items;
    uint64_t revision = 0;
    std::unique_ptr<IndexContext> index;
    std::vector<std::optional<Identity>> indexed;
    std::map<Identity, size_t> activeSlots;
    std::set<Identity> pending;
    uint64_t deltaLimit = DeltaLimit();
    bool poisoned = false;

    Impl(const std::filesystem::path& directory, const std::filesystem::path& requestedIndex) {
        std::filesystem::create_directories(directory);
        lock.Open(directory / "memory.lock");
        logPath = std::filesystem::weakly_canonical(std::filesystem::absolute(directory / "records.jsonl"));
        indexPath = std::filesystem::weakly_canonical(std::filesystem::absolute(requestedIndex));
        std::filesystem::create_directories(indexPath.parent_path());
        auto lockPath = indexPath;
        lockPath += ".memory.lock";
        indexLock.Open(lockPath);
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
                sources[revision] = {start, end - start};
            }
            start = end + 1;
        }
        input.close();
        if (committed != bytes.size()) std::filesystem::resize_file(logPath, committed);
        OpenIndex();
    }

    std::string Locator(const Json& item) const {
        const auto [offset, length] = sources.at(item.at("revision").get<uint64_t>());
        return "memory:records.jsonl#" + std::to_string(offset) + ":" + std::to_string(length);
    }

    Json Sourced(const Json& item) const {
        auto result = item;
        const auto [offset, length] = sources.at(item.at("revision").get<uint64_t>());
        result["source"] = {{"file", "records.jsonl"}, {"offset", offset}, {"length", length}, {"locator", Locator(item)}};
        return result;
    }

    void ResetIndexState() {
        index.reset();
        baseFirstDocument = baseDocuments = memoryFirstDocument = originalDocuments = 0;
        indexed.clear();
        activeSlots.clear();
        pending.clear();
    }

    void RemoveTemporaries() const {
        const auto mergeInput = Suffixed(indexPath, ".merge-input");
        const auto mergeDelta = DeltaPath(mergeInput);
        RemoveIfPresent(Suffixed(indexPath, ".staging"));
        RemoveIfPresent(Suffixed(DeltaPath(indexPath), ".staging"));
        RemoveIfPresent(Suffixed(mergeDelta, ".staging"));
        RemoveIfPresent(mergeDelta);
        RemoveIfPresent(mergeInput);
    }

    void OpenIndex() {
        if (!std::filesystem::exists(indexPath)) {
            auto temporary = indexPath;
            temporary += ".staging";
            SaveEmptyIndex(temporary);
            PublishFile(temporary, indexPath);
        }
        RecoverDelta();
        RemoveTemporaries();
        index = LoadNativeIndex(indexPath, true);
        if (index->DocumentCount())
            baseFirstDocument = reinterpret_cast<const DocDataEntry*>(index->RawDocData())->DDE_DocID;
        while (baseDocuments < index->DocumentCount()) {
            const auto id = baseFirstDocument + baseDocuments;
            if (index->GetDocPath(id).starts_with("memory:records.jsonl#")) break;
            if (index->GetDocDataEntry(id)) ++originalDocuments;
            ++baseDocuments;
        }
        memoryFirstDocument = baseFirstDocument + baseDocuments;
        ReconcileIndex();
    }

    // A delta that continues the main index stays live. A delta already
    // contained in the main index is left over from an interrupted merge.
    void RecoverDelta() {
        const auto deltaPath = DeltaPath(indexPath);
        if (!std::filesystem::exists(deltaPath)) return;
        auto delta = LoadNativeIndex(deltaPath);
        if (!delta->DocumentCount()) { delta.reset(); std::filesystem::remove(deltaPath); return; }
        const auto first = reinterpret_cast<const DocDataEntry*>(delta->RawDocData())->DDE_DocID;
        auto base = LoadNativeIndex(indexPath);
        const auto count = base->DocumentCount();
        if (first < count) {
            if (first + delta->DocumentCount() > count)
                throw std::runtime_error("memory delta overlaps index");
            for (uint64_t id = first; id < first + delta->DocumentCount(); ++id) {
                const auto path = delta->GetDocPath(id);
                if (!path.starts_with("memory:records.jsonl#") || base->GetDocPath(id) != path)
                    throw std::runtime_error("memory delta conflicts with index");
            }
            delta.reset();
            base.reset();
            std::filesystem::remove(deltaPath);
            return;
        }
        if (first != count) throw std::runtime_error("memory delta is not contiguous");
        bool memoryOnly = true;
        for (uint64_t id = first; memoryOnly && id < first + delta->DocumentCount(); ++id)
            memoryOnly = delta->GetDocPath(id).starts_with("memory:records.jsonl#");
        if (count && memoryOnly) return;
        delta.reset();
        base.reset();
        auto temporary = indexPath;
        temporary += ".staging";
        if (!count) std::filesystem::copy_file(deltaPath, temporary, std::filesystem::copy_options::overwrite_existing);
        else {
            // A delta written by another Moon tool is folded in once, so the
            // live delta only ever contains memory records rebuildable from the log.
            auto both = LoadNativeIndex(indexPath, true);
            if (!both->HasDelta() || !MergeNative(*both, temporary))
                throw std::runtime_error("cannot merge existing index delta");
        }
        PublishFile(temporary, indexPath);
        std::filesystem::remove(deltaPath);
    }

    void ReconcileIndex() {
        std::map<std::string, Identity> missing;
        for (const auto& [id, item] : items)
            if (item.value("index", Json(nullptr)) != false) missing.emplace(Locator(item), id);
        indexed.clear();
        activeSlots.clear();
        pending.clear();
        const auto count = index->TotalDocumentCount() - baseDocuments;
        for (uint64_t slot = 0; slot < count; ++slot) {
            const auto found = missing.find(index->GetDocPath(memoryFirstDocument + slot));
            if (found == missing.end()) indexed.emplace_back(std::nullopt);
            else {
                activeSlots.emplace(found->second, indexed.size());
                indexed.emplace_back(found->second);
                missing.erase(found);
            }
        }
        for (const auto& [path, id] : missing) pending.insert(id);
    }

    void Invalidate(const Identity& id) {
        pending.erase(id);
        const auto found = activeSlots.find(id);
        if (found == activeSlots.end()) return;
        indexed[found->second].reset();
        activeSlots.erase(found);
    }

    Document MemoryDocument(const Identity& id, const Json& item, uint64_t docId) const {
        if (docId > UINT32_MAX) throw std::runtime_error("too many indexed documents");
        Document doc;
        doc.doc_id = docId;
        doc.path = Locator(item);
        doc.meta = "riverbrain";
        const auto paths = item.value("index", Json(nullptr));
        if (paths.is_array()) {
            for (const auto& path : paths) {
                const auto& name = path.get_ref<const std::string&>();
                auto& field = name == "url" ? doc.url : name == "title" ? doc.title : name == "summary" ? doc.anchor : doc.body;
                std::vector<std::string> text;
                SelectedText(item.at("value"), name, text);
                for (const auto& part : text) field += part + "\n";
            }
        } else doc.body = item.at("value").dump();
        if (doc.title.empty()) doc.title = id.second;
        return doc;
    }

    std::vector<Identity> PendingBatch() const {
        std::vector<Identity> batch(pending.begin(), pending.end());
        std::sort(batch.begin(), batch.end(), [&](const auto& a, const auto& b) {
            return items.at(a).at("revision").template get<uint64_t>() < items.at(b).at("revision").template get<uint64_t>();
        });
        return batch;
    }

    // Rebuilds the existing delta (same docIDs, read back from the log) plus
    // the pending records, so the delta never needs Moon-side appends.
    std::unique_ptr<IndexContext> BuildDelta(uint64_t first, uint64_t existing, const std::vector<Identity>& batch) const {
        auto writer = std::make_unique<IndexContext>();
        const bool vectors = baseDocuments == 0;
        for (uint64_t docId = first; docId < first + existing; ++docId) {
            const auto item = ReadSource(logPath.parent_path(), index->GetDocPath(docId));
            writer->AddDocument(MemoryDocument(ReadIdentity(item), item, docId), vectors);
        }
        auto docId = first + existing;
        for (const auto& id : batch) writer->AddDocument(MemoryDocument(id, items.at(id), docId++), vectors);
        return writer;
    }

    void Recover() {
        RemoveTemporaries();
        try { ResetIndexState(); OpenIndex(); }
        catch (...) { poisoned = true; }
    }

    void FlushPending() {
        if (pending.empty()) return;
        const auto batch = PendingBatch();
        try {
            const auto mainCount = index->DocumentCount();
            const auto deltaFirst = baseFirstDocument + mainCount;
            const auto deltaCount = index->TotalDocumentCount() - mainCount;
            auto writer = BuildDelta(deltaFirst, deltaCount, batch);
            if (!mainCount) {
                const auto temporary = Suffixed(indexPath, ".staging");
                if (!writer->SaveIndex(PathText(temporary).c_str())) throw std::runtime_error("cannot save memory index");
                writer.reset();
                index.reset();
                PublishFile(temporary, indexPath);
            } else if (deltaCount + batch.size() < deltaLimit) {
                const auto deltaPath = DeltaPath(indexPath);
                const auto staging = Suffixed(deltaPath, ".staging");
                if (!writer->SaveIndex(PathText(staging).c_str())) throw std::runtime_error("cannot save memory delta");
                writer.reset();
                index.reset();
                PublishFile(staging, deltaPath);
            } else {
                const auto mergeInput = Suffixed(indexPath, ".merge-input");
                const auto mergeDelta = DeltaPath(mergeInput);
                const auto staging = Suffixed(mergeDelta, ".staging");
                const auto temporary = Suffixed(indexPath, ".staging");
                index.reset();
                RemoveTemporaries();
                std::error_code linkError;
                std::filesystem::create_hard_link(indexPath, mergeInput, linkError);
                if (linkError) std::filesystem::copy_file(indexPath, mergeInput);
                if (!writer->SaveIndex(PathText(staging).c_str())) throw std::runtime_error("cannot save memory delta");
                writer.reset();
                PublishFile(staging, mergeDelta);
                auto both = LoadNativeIndex(mergeInput, true);
                if (!both->HasDelta() || !MergeNative(*both, temporary)) throw std::runtime_error("cannot merge memory delta");
                both.reset();
                // A crash before the old delta is removed leaves a delta already
                // contained in the main index; RecoverDelta discards it.
                PublishFile(temporary, indexPath);
                std::filesystem::remove(DeltaPath(indexPath));
                RemoveTemporaries();
            }
            index = LoadNativeIndex(indexPath, true);
            for (const auto& id : batch) {
                activeSlots[id] = indexed.size();
                indexed.push_back(id);
            }
            pending.clear();
        } catch (...) {
            Recover();
            throw;
        }
    }

    // Renumbers active memory documents from zero; only for memory-only indexes.
    Json Compact() {
        if (baseDocuments) throw std::invalid_argument("compact requires an index that contains only memory records");
        const auto before = index->TotalDocumentCount();
        std::vector<Identity> live;
        for (const auto& [id, item] : items)
            if (item.value("index", Json(nullptr)) != false) live.push_back(id);
        std::sort(live.begin(), live.end(), [&](const auto& a, const auto& b) {
            return items.at(a).at("revision").template get<uint64_t>() < items.at(b).at("revision").template get<uint64_t>();
        });
        try {
            const auto temporary = Suffixed(indexPath, ".staging");
            if (live.empty()) SaveEmptyIndex(temporary);
            else {
                auto writer = std::make_unique<IndexContext>();
                uint64_t docId = 0;
                for (const auto& id : live) writer->AddDocument(MemoryDocument(id, items.at(id), docId++), true);
                if (!writer->SaveIndex(PathText(temporary).c_str())) throw std::runtime_error("cannot save compacted memory index");
            }
            index.reset();
            // Remove the delta first: a crash before publishing leaves the old
            // main index, whose missing records are then requeued as pending.
            std::filesystem::remove(DeltaPath(indexPath));
            PublishFile(temporary, indexPath);
            ResetIndexState();
            OpenIndex();
        } catch (...) {
            Recover();
            throw;
        }
        return {{"physical_documents_before", before}, {"physical_documents", index->TotalDocumentCount()}};
    }

    Json IndexStats() const {
        const auto total = index->TotalDocumentCount();
        const auto active = static_cast<uint64_t>(activeSlots.size());
        return {
            {"main_documents", index->DocumentCount()},
            {"delta_documents", total - index->DocumentCount()},
            {"physical_documents", total},
            {"original_documents", originalDocuments},
            {"active_memory_documents", active},
            {"inactive_memory_documents", static_cast<uint64_t>(indexed.size()) - active},
            {"pending_memory_documents", static_cast<uint64_t>(pending.size())},
            {"delta_limit", deltaLimit},
        };
    }

    void Append(const Json& event) {
        const auto bytes = event.dump() + "\n";
        const auto offset = std::filesystem::file_size(logPath);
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
        sources[revision] = {offset, bytes.size() - 1};
    }

    bool IsActiveDocument(uint64_t docId) const {
        if (poisoned) throw std::runtime_error("workspace requires reopening after a persistence failure");
        docId = ReaderDocumentIDValue(docId);
        if (docId < baseFirstDocument) return false;
        if (docId < memoryFirstDocument)
            return index->GetDocDataEntry(docId) && !index->GetDocPath(docId).starts_with("memory:");
        const auto slot = docId - memoryFirstDocument;
        return slot < indexed.size() && indexed[slot].has_value();
    }

    Json ResolveMemoryDocument(uint64_t docId, const std::string& expectedSource) const {
        docId = ReaderDocumentIDValue(docId);
        if (!IsActiveDocument(docId) || docId < memoryFirstDocument) return nullptr;
        const auto& item = items.at(*indexed[docId - memoryFirstDocument]);
        if (!expectedSource.empty() && expectedSource != Locator(item)) return nullptr;
        return Sourced(item);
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
        if (op == "read_source") return MemoryStore::ReadSource(logPath.parent_path(), request.at("locator").get<std::string>());
        if (op == "get") {
            const auto id = ReadIdentity(request);
            if (request.contains("revision")) {
                const auto requested = Page(request, "revision", 0);
                if (!requested) throw std::invalid_argument("revision must be a positive integer");
                const auto events = History({{"namespace", id.first}, {"key", id.second}, {"after_revision", requested - 1}, {"limit", 1}});
                if (!events.empty() && events[0].at("revision") == requested && events[0].contains("item") && ReadIdentity(events[0].at("item")) == id) return Sourced(events[0].at("item"));
                return nullptr;
            }
            const auto found = items.find(id);
            return found == items.end() ? Json(nullptr) : Sourced(found->second);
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
            Invalidate(id);
            items[id] = item;
            if (policy != false) pending.insert(id);
            return Sourced(item);
        }
        if (op == "delete") {
            const auto id = ReadIdentity(request);
            const bool existed = items.contains(id);
            if (existed) {
                Append({{"op", "delete"}, {"revision", revision + 1}, {"namespace", id.first}, {"key", id.second}});
                Invalidate(id);
                items.erase(id);
            }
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
                FlushPending();
                if (activeSlots.empty()) return Json::array();
                if (index->TotalDocumentCount() > INT_MAX) throw std::runtime_error("too many indexed documents");
                std::string text;
                auto required = std::make_shared<AndNode>();
                required->children.push_back(std::make_shared<TermNode>("riverbrainM"));
                std::istringstream words(query);
                for (std::string word; words >> word;) {
                    if (!word.starts_with("filter:")) { text += word + ' '; continue; }
                    for (const auto& token : index->GetTokenizer()->Tokenize(word.c_str() + 7))
                        required->children.push_back(std::make_shared<TermNode>(token + "M"));
                }
                std::unique_ptr<EvalTree> tree(index->Compile(text.c_str(), "TB", QueryCompileMode::WeakAndBigramBoostForDoc));
                if (tree->root) required->children.push_back(tree->root);
                tree->root = required->children.size() > 1 ? required : nullptr;
                std::unique_ptr<IndexSearchExecutor> executor(index->GetExecutor());
                for (const auto& hit : executor->Execute(index->GetReader(tree.get()), static_cast<int>(index->TotalDocumentCount()))) {
                    const auto docId = ReaderDocumentIDValue(hit.doc_id);
                    if (IsActiveDocument(docId)) candidates.emplace_back(*indexed[docId - memoryFirstDocument], hit.score);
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
                auto found = Sourced(item);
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
        if (op == "info") return {{"engine", "moonshot"}, {"records", items.size()}, {"revision", revision}, {"index_path", PathText(indexPath)}, {"records_path", PathText(logPath)}, {"index", IndexStats()}};
        if (op == "compact") return Compact();
        throw std::invalid_argument("unsupported operation: " + op);
    }
};

MemoryStore::MemoryStore(const std::filesystem::path& directory) : MemoryStore(directory, directory / "memory.idx") {}
MemoryStore::MemoryStore(const std::filesystem::path& directory, const std::filesystem::path& indexPath) : impl_(std::make_unique<Impl>(directory, indexPath)) {}
MemoryStore::~MemoryStore() = default;
IndexContext& MemoryStore::Context() {
    if (impl_->poisoned) throw std::runtime_error("workspace requires reopening after a persistence failure");
    impl_->FlushPending();
    return *impl_->index;
}
const IndexContext& MemoryStore::PublishedContext() const {
    if (impl_->poisoned) throw std::runtime_error("workspace requires reopening after a persistence failure");
    return *impl_->index;
}
bool MemoryStore::IsActiveDocument(uint64_t docId) const { return impl_->IsActiveDocument(docId); }
uint64_t MemoryStore::ActiveDocumentCount() const {
    if (impl_->poisoned) throw std::runtime_error("workspace requires reopening after a persistence failure");
    return impl_->originalDocuments + impl_->activeSlots.size() + impl_->pending.size();
}
std::string MemoryStore::DocumentSource(uint64_t docId) const {
    return IsActiveDocument(docId) ? impl_->index->GetDocPath(docId) : std::string{};
}
Json MemoryStore::ResolveMemoryDocument(uint64_t docId, const std::string& expectedSource) const {
    return impl_->ResolveMemoryDocument(docId, expectedSource);
}
Json MemoryStore::Execute(const Json& request) { return impl_->Execute(request); }
Json MemoryStore::ReadSource(const std::filesystem::path& directory, const std::string& locator) {
    return moonshot::memory::ReadSource(directory, locator);
}
Json MemoryStore::Respond(const Json& request) {
    try { return {{"ok", true}, {"result", Execute(request)}}; }
    catch (const std::exception& error) { return {{"ok", false}, {"error", error.what()}}; }
}
}
