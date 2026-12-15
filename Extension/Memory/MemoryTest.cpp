#include "Memory.h"
#include "IndexContext.h"

#include <array>
#include <chrono>
#include <fstream>
#include <iostream>
#include <stdexcept>

namespace {
using moonshot::memory::MemoryStore;
using Json = nlohmann::json;

void Require(bool condition, const char* message) {
    if (!condition) throw std::runtime_error(message);
}

struct Workspace {
    std::filesystem::path path = std::filesystem::current_path() /
        ("memory-library-test-" + std::to_string(std::chrono::steady_clock::now().time_since_epoch().count()));
    Workspace() { std::filesystem::create_directories(path); }
    ~Workspace() { std::error_code error; std::filesystem::remove_all(path, error); }
};

std::string PathText(const std::filesystem::path& path) {
    const auto text = path.u8string();
    return {text.begin(), text.end()};
}

Json Put(MemoryStore& store, const char* key, const char* text, const char* ns = "one") {
    return store.Execute({{"op", "put"}, {"namespace", {ns}}, {"key", key}, {"value", {{"text", text}}}});
}

Json Search(MemoryStore& store, const char* query, const char* ns = "one") {
    return store.Execute({{"op", "search"}, {"namespace", {ns}}, {"query", query}});
}

std::vector<uint64_t> ActiveHits(MemoryStore& store, const char* query) {
    std::vector<uint64_t> result;
    const auto count = store.Context().TotalDocumentCount();
    if (!count) return result;
    for (const auto& hit : store.Context().Enqueue(query, {}, "TB", static_cast<int>(count)).Wait())
        if (store.IsActiveDocument(hit.doc_id)) result.push_back(ReaderDocumentIDValue(hit.doc_id));
    return result;
}

using VectorBytes = std::array<int8_t, DOC_VECTOR_STORAGE_MAX_DIM>;

VectorBytes VectorOf(IndexContext& context, uint64_t id) {
    const auto* entry = context.GetDocDataEntry(id);
    Require(entry && entry->DDE_VectorDim == DOC_VECTOR_DIM && entry->DDE_VectorFormat != 0, "missing stored vector");
    VectorBytes result;
    std::copy_n(entry->DDE_VectorData, result.size(), result.begin());
    return result;
}

void CheckOriginal(MemoryStore& store, const VectorBytes& first, const VectorBytes& second, uint64_t firstId) {
    Require(ActiveHits(store, "originalquartz") == std::vector<uint64_t>{firstId}, "original posting was lost");
    Require(ActiveHits(store, "importedzephyr") == std::vector<uint64_t>{firstId + 1}, "original delta posting was lost");
    Require(store.DocumentSource(firstId) == "never-created-original.txt", "original source changed");
    Require(store.ResolveMemoryDocument(firstId).is_null(), "ordinary document resolved as memory");
    Require(VectorOf(store.Context(), firstId) == first && VectorOf(store.Context(), firstId + 1) == second, "original vector bytes changed");
    const auto vectors = store.Context().VectorSearch(store.Context().CompileToVector("originalquartz"), 100);
    Require(std::any_of(vectors.begin(), vectors.end(), [firstId](const auto& hit) { return hit.doc_id == firstId; }), "original vector is not searchable");
    Require(!store.IsActiveDocument(firstId + store.Context().DocumentCount()), "document beyond the physical range is active");
}

void TestExistingIndex() {
    Workspace workspace;
    const auto path = workspace.path / "original.idx";
    const auto records = workspace.path / "original.idx.records";
    VectorBytes first, second;
    uint64_t firstId;
    {
        IndexContext original;
        Document doc;
        doc.doc_id = original.AllocateDocumentID();
        firstId = doc.doc_id;
        doc.path = "never-created-original.txt";
        doc.body = "originalquartz";
        original.AddDocument(doc);
        original.Build();
        first = VectorOf(original, firstId);
        Require(original.SaveIndex(PathText(path).c_str()), "cannot create original test index");
    }
    {
        IndexContext original("", PathText(path).c_str());
        Document doc;
        doc.doc_id = original.AllocateDocumentID();
        doc.path = "never-created-delta.txt";
        doc.body = "importedzephyr";
        original.AddDocument(doc);
        Require(original.SaveIndex(PathText(workspace.path / "original.delta.idx").c_str()), "cannot create original test delta");
        second = VectorOf(*original.GetDeltaContext(), firstId + 1);
    }
    {
        MemoryStore store(records, path);
        CheckOriginal(store, first, second, firstId);
        Require(store.ActiveDocumentCount() == 2, "wrong original active count");
        Require(store.Execute({{"op", "info"}}).at("index_path") == PathText(std::filesystem::canonical(path)), "index path is not canonical");
        bool locked = false;
        try { MemoryStore competing(workspace.path / "competing", path); }
        catch (const std::exception&) { locked = true; }
        Require(locked, "a second owner acquired the same index");
        Put(store, "note", "mixedquartz");
        Require(Search(store, "mixedquartz").size() == 1, "memory was not added to a regular index");
        Put(store, "note", "updatedquartz");
        Require(Search(store, "mixedquartz").empty() && Search(store, "updatedquartz").size() == 1, "mixed update failed");
        store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "note"}});
        Require(Search(store, "updatedquartz").empty(), "mixed delete failed");
        Require(!std::filesystem::exists(records / "memory.base.idx"), "opening a regular index created a snapshot");
        bool rejected = false;
        try { store.Execute({{"op", "compact"}}); }
        catch (const std::invalid_argument&) { rejected = true; }
        Require(rejected, "compaction renumbered an index with non-memory documents");
        CheckOriginal(store, first, second, firstId);
    }
    {
        MemoryStore store(records, path);
        CheckOriginal(store, first, second, firstId);
        Require(store.ActiveDocumentCount() == 2, "reopened regular index changed");
    }
    {
        IndexContext native("", PathText(path).c_str());
        Require(native.TotalDocumentCount() == 4 && native.DocumentCount() == 2 && native.HasDelta(), "public index lost historical documents");
        Require(VectorOf(native, firstId) == first && VectorOf(native, firstId + 1) == second, "reopened native vector bytes changed");
    }
}

void TestEmptyIndex() {
    Workspace workspace;
    {
        MemoryStore store(workspace.path);
        Require(!std::filesystem::exists(workspace.path / "memory.base.idx"), "empty workspace created a base index");
        Require(store.ActiveDocumentCount() == 0 && store.Context().DocumentCount() == 0, "empty startup is not empty");
        Require(!store.IsActiveDocument(0) && store.DocumentSource(0).empty(), "empty index resolved a document");
        Require(Search(store, "absent").empty(), "empty search returned a hit");
        Put(store, "only", "emptytoput");
        Require(!std::filesystem::exists(workspace.path / "memory.base.idx"), "adding a memory created a base index");
        Require(Search(store, "emptytoput").size() == 1, "empty-to-put transition failed");
        store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "only"}});
        Require(!std::filesystem::exists(workspace.path / "memory.base.idx"), "deleting a memory created a base index");
        Require(store.Context().DocumentCount() == 1 && !store.IsActiveDocument(0), "delete rewrote or retained the active document");
    }
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 0 && Search(store, "emptytoput").empty(), "empty reopen resurrected a record");
        Put(store, "after", "reopenedempty");
        Require(Search(store, "reopenedempty").size() == 1, "reopened empty index is not writable");
    }
}

void TestIncrementalRecovery() {
    Workspace workspace;
    const auto path = workspace.path / "memory.idx";
    const auto delta = workspace.path / "memory.delta.idx";
    std::string firstSource;
    {
        MemoryStore store(workspace.path);
        firstSource = Put(store, "z-first", "firstzircon").at("source").at("locator").get<std::string>();
        Put(store, "a-second", "secondzircon");
        store.Context();
        Require(store.DocumentSource(0) == firstSource, "adding a record rewrote existing document IDs");
        Require(ActiveHits(store, "firstzircon") == std::vector<uint64_t>{0}, "first incremental document disappeared");
        Require(ActiveHits(store, "secondzircon") == std::vector<uint64_t>{1}, "second incremental document missing");
    }

    const auto oldTime = std::filesystem::last_write_time(path) - std::chrono::hours(24);
    std::filesystem::last_write_time(path, oldTime);
    const auto recordedTime = std::filesystem::last_write_time(path);
    const auto mergeInput = workspace.path / "memory.idx.merge-input";
    const auto mergeDelta = workspace.path / "memory.idx.delta.merge-input";
    const auto deltaStaging = workspace.path / "memory.idx.delta.merge-input.staging";
    std::filesystem::copy_file(path, mergeInput);
    { std::ofstream interrupted(mergeDelta); interrupted << "incomplete"; }
    { std::ofstream interrupted(deltaStaging); interrupted << "incomplete"; }
    {
        MemoryStore store(workspace.path);
        Require(std::filesystem::last_write_time(path) == recordedTime, "normal reopen rewrote the index");
        Require(!std::filesystem::exists(mergeInput) && !std::filesystem::exists(mergeDelta) &&
            !std::filesystem::exists(deltaStaging),
            "interrupted private merge was not cleaned up");
        Require(store.DocumentSource(0) == firstSource && Search(store, "secondzircon").size() == 1,
            "normal reopen changed indexed documents");
    }

    const auto logPath = workspace.path / "records.jsonl";
    const auto offset = std::filesystem::file_size(logPath);
    const Json item = {{"namespace", {"one"}}, {"key", "pending"}, {"value", {{"text", "pendingzircon"}}},
        {"revision", uint64_t{3}}, {"created_at", uint64_t{1}}, {"updated_at", uint64_t{1}}, {"index", nullptr}};
    const auto event = Json({{"op", "put"}, {"revision", uint64_t{3}}, {"item", item}}).dump();
    {
        std::ofstream log(logPath, std::ios::binary | std::ios::app);
        log << event << '\n';
    }
    const auto locator = "memory:records.jsonl#" + std::to_string(offset) + ":" + std::to_string(event.size());
    auto writeDelta = [&] {
        IndexContext writer;
        Document doc;
        doc.doc_id = 2;
        doc.path = locator;
        doc.title = "pending";
        doc.body = item.at("value").dump();
        doc.meta = "riverbrain";
        writer.AddDocument(doc);
        Require(writer.SaveIndex(PathText(delta).c_str()), "cannot create pending test delta");
    };
    writeDelta();
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 3 && Search(store, "pendingzircon").size() == 1,
            "pending delta was not recovered");
        Require(std::filesystem::exists(delta) && store.Context().DocumentCount() == 2, "live memory delta was merged on open");
        store.Execute({{"op", "compact"}});
        Require(!std::filesystem::exists(delta) && store.Context().DocumentCount() == 3, "compaction did not fold the delta");
    }
    writeDelta();
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 3 && Search(store, "pendingzircon").size() == 1,
            "already merged delta was replayed twice");
        Require(!std::filesystem::exists(delta), "already merged delta was not removed");
    }
    {
        const Json missing = {{"namespace", {"one"}}, {"key", "missing"}, {"value", {{"text", "missingzircon"}}},
            {"revision", uint64_t{4}}, {"created_at", uint64_t{1}}, {"updated_at", uint64_t{1}}, {"index", nullptr}};
        std::ofstream log(logPath, std::ios::binary | std::ios::app);
        log << Json({{"op", "put"}, {"revision", uint64_t{4}}, {"item", missing}}).dump() << '\n';
    }
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 4 && Search(store, "missingzircon").size() == 1,
            "committed record without a delta was not recovered");
        Require(store.DocumentSource(0) == firstSource, "record recovery rebuilt existing documents");
    }
    {
        IndexContext native("", PathText(path).c_str());
        Require(native.TotalDocumentCount() == 4 && native.DocumentCount() == 3 && native.HasDelta(), "native reader saw an inconsistent index");
    }
}

void TestTombstonesAndBatching() {
    Workspace workspace;
    const auto path = workspace.path / "memory.idx";
    {
        MemoryStore store(workspace.path);
        const auto emptySize = std::filesystem::file_size(path);
        Put(store, "pet", "oldcat");
        Put(store, "other", "commonquartz");
        Require(std::filesystem::file_size(path) == emptySize, "writes published separately instead of batching");
        Require(Search(store, "oldcat").size() == 1, "initial batch missing");
        const auto before = std::filesystem::last_write_time(path);
        Put(store, "pet", "temporarybird");
        Put(store, "pet", "newdog commonquartz");
        Require(!store.IsActiveDocument(0), "old version is still active");
        Require(std::filesystem::last_write_time(path) == before, "update rewrote index");
        Require(Search(store, "oldcat").empty() && Search(store, "temporarybird").empty(), "obsolete version was returned");
        Require(Search(store, "newdog").size() == 1 && store.Context().TotalDocumentCount() == 3, "batch did not append only the latest version");
        Require(!store.Context().Enqueue("oldcat", {}, "TB", 3).Wait().empty(), "old posting was removed");
        Require(store.IsActiveDocument(2), "new document ID is not active");
        const auto beforeDelete = std::filesystem::last_write_time(path);
        store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "pet"}});
        Require(std::filesystem::last_write_time(path) == beforeDelete && !store.IsActiveDocument(2), "delete rewrote index or failed to invalidate");
        store.Execute({{"op", "put"}, {"namespace", {"one"}}, {"key", "other"}, {"value", {{"text", "privatequartz"}}}, {"index", false}});
        Require(Search(store, "commonquartz").empty(), "unindexed update returned an old version");
        Require(store.Execute({{"op", "get"}, {"namespace", {"one"}}, {"key", "other"}}).at("value").at("text") == "privatequartz", "unindexed value is unavailable");
        Put(store, "pet", "laterdog");
    }
    {
        MemoryStore store(workspace.path);
        Require(!store.IsActiveDocument(0) && !store.IsActiveDocument(1) && !store.IsActiveDocument(2), "restart resurrected old documents");
        Require(Search(store, "laterdog").size() == 1 && store.IsActiveDocument(3), "pending restart did not append a new document ID");
        Require(store.Context().TotalDocumentCount() == 4, "physical history was rebuilt on restart");
        Put(store, "other", "publicquartz");
        Require(Search(store, "publicquartz").size() == 1 && store.IsActiveDocument(4), "unindexed record was not reindexed");
        Put(store, "pending-delete", "neverpublished");
        store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "pending-delete"}});
        Require(Search(store, "neverpublished").empty() && store.Context().TotalDocumentCount() == 5, "deleted pending record was indexed");
    }
}

void SetDeltaLimit(const char* value) {
#ifdef _WIN32
    _putenv_s("MOONSHOT_MEMORY_DELTA_LIMIT", value);
#else
    if (*value) setenv("MOONSHOT_MEMORY_DELTA_LIMIT", value, 1);
    else unsetenv("MOONSHOT_MEMORY_DELTA_LIMIT");
#endif
}

void TestDeltaMergeRecoveryAndCompaction() {
    Workspace workspace;
    const auto path = workspace.path / "memory.idx";
    const auto delta = workspace.path / "memory.delta.idx";
    SetDeltaLimit("3");
    struct Restore { ~Restore() { SetDeltaLimit(""); } } restore;
    auto stats = [](MemoryStore& store) { return store.Execute({{"op", "info"}}).at("index"); };
    {
        MemoryStore store(workspace.path);
        Put(store, "a", "alphaone");
        Require(Search(store, "alphaone").size() == 1 && !std::filesystem::exists(delta), "first batch did not become the main index");
        const auto mainTime = std::filesystem::last_write_time(path);
        Put(store, "b", "betaone");
        Require(Search(store, "betaone").size() == 1, "delta record is not searchable");
        Put(store, "c", "gammaone");
        Require(Search(store, "gammaone").size() == 1, "second delta record is not searchable");
        Require(std::filesystem::last_write_time(path) == mainTime && std::filesystem::exists(delta), "delta flush rewrote the main index");
        Require(stats(store).at("main_documents") == 1 && stats(store).at("delta_documents") == 2, "wrong delta statistics");

        Put(store, "b", "betatwo");
        Require(Search(store, "betatwo").size() == 1 && Search(store, "betaone").empty(), "merged update is wrong");
        Require(!std::filesystem::exists(delta) && stats(store).at("main_documents") == 4, "delta limit did not merge");
        Require(stats(store).at("inactive_memory_documents") == 1, "wrong inactive statistics");

        Put(store, "e", "epsilonone");
        Require(store.PublishedContext().TotalDocumentCount() == 4 && stats(store).at("pending_memory_documents") == 1,
            "a read-only status flushed pending records");

        std::filesystem::create_directory(workspace.path / "memory.delta.idx.staging");
        bool failed = false;
        try { Search(store, "epsilonone"); }
        catch (const std::exception&) { failed = true; }
        Require(failed, "injected flush failure did not fail");
        Require(store.Execute({{"op", "get"}, {"namespace", {"one"}}, {"key", "e"}}).at("value").at("text") == "epsilonone",
            "flush failure poisoned the workspace");
        Require(Search(store, "epsilonone").size() == 1 && Search(store, "betatwo").size() == 1, "flush did not recover after failure");

        const auto compacted = store.Execute({{"op", "compact"}});
        Require(compacted.at("physical_documents_before") == 5 && compacted.at("physical_documents") == 4, "compaction kept inactive documents");
        Require(!std::filesystem::exists(delta) && stats(store).at("inactive_memory_documents") == 0, "compaction left a delta or tombstones");
        for (const auto* query : {"alphaone", "betatwo", "gammaone", "epsilonone"})
            Require(Search(store, query).size() == 1, "compaction lost an active record");
        Require(Search(store, "betaone").empty(), "compaction resurrected an old version");
    }
    {
        MemoryStore store(workspace.path);
        Require(stats(store).at("physical_documents") == 4 && stats(store).at("pending_memory_documents") == 0, "compacted index changed on reopen");
        Require(Search(store, "betatwo").size() == 1 && Search(store, "betaone").empty(), "reopened compacted index is wrong");
    }
}

void TestFieldStreams() {
    Workspace workspace;
    MemoryStore store(workspace.path);
    store.Execute({{"op", "put"}, {"namespace", {"one"}}, {"key", "page:1"},
        {"value", {{"url", "https://urlzircon.example/a"}, {"title", "titlezircon"}, {"text", "textzircon"}, {"summary", "summaryzircon"}}},
        {"index", {"url", "title", "text", "summary"}}});
    Put(store, "keyzircon", "notezircon");
    Require(Search(store, "textzircon").size() == 1, "page record was not indexed");
    auto hits = [&](const char* query, const char* streams) { return store.Context().Enqueue(query, {}, streams, 2).Wait().size(); };
    Require(hits("urlzircon.example", "U") == 1 && hits("urlzircon.example", "B") == 0, "url field is not in the URL stream");
    Require(hits("titlezircon", "T") == 1 && hits("titlezircon", "B") == 0, "title field is not in the title stream");
    Require(hits("summaryzircon", "A") == 1 && hits("summaryzircon", "B") == 0, "summary field is not in the anchor stream");
    Require(hits("textzircon", "B") == 1 && hits("textzircon", "T") == 0, "text field is not in the body stream");
    Require(hits("keyzircon", "T") == 1 && hits("page", "T") == 0, "title fallback to the key is wrong");
}
}

int main() {
    try {
        TestExistingIndex();
        TestEmptyIndex();
        TestIncrementalRecovery();
        TestTombstonesAndBatching();
        TestDeltaMergeRecoveryAndCompaction();
        TestFieldStreams();
        std::cout << "MemoryStore library tests passed\n";
        return 0;
    } catch (const std::exception& error) {
        std::cerr << error.what() << '\n';
        return 1;
    }
}
