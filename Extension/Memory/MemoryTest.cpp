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
    std::string historicalSource;
    {
        MemoryStore store(records, path);
        CheckOriginal(store, first, second, firstId);
        Require(store.ActiveDocumentCount() == 2, "wrong original active count");
        Require(store.Execute({{"op", "info"}}).at("index_path") == PathText(std::filesystem::canonical(path)), "index path is not canonical");
        bool locked = false;
        try { MemoryStore competing(workspace.path / "competing", path); }
        catch (const std::exception&) { locked = true; }
        Require(locked, "a second owner acquired the same index");
        const auto item = Put(store, "note", "obsoleteamber");
        historicalSource = item.at("source").at("locator").get<std::string>();
        Require(ActiveHits(store, "obsoleteamber") == std::vector<uint64_t>{firstId + 2}, "memory physical ID did not account for base documents");
        Require(store.ResolveMemoryDocument(firstId + 2, historicalSource).at("key") == "note", "memory resolver failed");
        Require(store.Context().VectorCount() == 2 && store.Context().GetDocDataEntry(firstId + 2)->DDE_VectorFormat == 0,
            "memory hash vectors were mixed into an imported vector space");
        CheckOriginal(store, first, second, firstId);
        Put(store, "note", "currentcobalt");
        Require(ActiveHits(store, "obsoleteamber").empty(), "superseded memory remains searchable");
        Require(store.ResolveMemoryDocument(firstId + 2, historicalSource).is_null(), "stale source resolved after document ID reuse");
        Require(MemoryStore::ReadSource(records, historicalSource).at("value").at("text") == "obsoleteamber", "historical locator was not stable");
        Put(store, "private", "currentcobalt", "two");
        Require(Search(store, "currentcobalt").size() == 1, "memory search crossed namespace boundary");
        Require(Search(store, "originalquartz").empty(), "ordinary document leaked into memory search");
        CheckOriginal(store, first, second, firstId);
        Require(store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "note"}}) == true, "delete failed");
        Require(Search(store, "currentcobalt").empty(), "deleted revision is still searchable");
        Require(store.ActiveDocumentCount() == 3, "active count includes deleted revision");
        CheckOriginal(store, first, second, firstId);
    }
    // Simulate a crash after a durable event but before public index publication.
    {
        std::ofstream log(records / "records.jsonl", std::ios::binary | std::ios::app);
        const Json item = {{"namespace", {"one"}}, {"key", "replayed"}, {"value", {{"text", "replayviolet"}}},
            {"revision", uint64_t{5}}, {"created_at", uint64_t{1}}, {"updated_at", uint64_t{1}}, {"index", nullptr}};
        log << Json({{"op", "put"}, {"revision", uint64_t{5}}, {"item", item}}).dump() << '\n';
    }
    {
        MemoryStore store(records, path);
        CheckOriginal(store, first, second, firstId);
        Require(Search(store, "obsoleteamber").empty() && Search(store, "currentcobalt").empty(), "old memory revisions reappeared on reopen");
        Require(Search(store, "replayviolet").size() == 1, "committed event was not replayed");
        Require(Search(store, "currentcobalt", "two").size() == 1, "other namespace did not survive reopen");
        Require(store.ActiveDocumentCount() == 4, "wrong active count after replay");
        Require(store.Context().VectorCount() == 2, "imported vectors did not survive replay or memory vectors mixed spaces");
    }
    {
        IndexContext native("", PathText(path).c_str());
        Require(native.TotalDocumentCount() == 4 && !native.HasDelta(), "public index is not consolidated for native readers");
        Require(VectorOf(native, firstId) == first && VectorOf(native, firstId + 1) == second, "reopened native vector bytes changed");
    }
}

void TestEmptyIndex() {
    Workspace workspace;
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 0 && store.Context().DocumentCount() == 0, "empty startup is not empty");
        Require(!store.IsActiveDocument(0) && store.DocumentSource(0).empty(), "empty index resolved a document");
        Require(Search(store, "absent").empty(), "empty search returned a hit");
        Put(store, "only", "emptytoput");
        Require(Search(store, "emptytoput").size() == 1, "empty-to-put transition failed");
        store.Execute({{"op", "delete"}, {"namespace", {"one"}}, {"key", "only"}});
        Require(store.Context().DocumentCount() == 0 && store.Context().VectorCount() == 0, "delete-to-empty retained documents/vectors");
    }
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 0 && Search(store, "emptytoput").empty(), "empty reopen resurrected a record");
        Put(store, "after", "reopenedempty");
        Require(Search(store, "reopenedempty").size() == 1, "reopened empty index is not writable");
    }
}

void TestLegacyMemoryIndex() {
    Workspace workspace;
    {
        const Json item = {{"namespace", {"one"}}, {"key", "legacy"}, {"value", {{"text", "legacyamber"}}},
            {"revision", uint64_t{1}}, {"created_at", uint64_t{1}}, {"updated_at", uint64_t{1}}, {"index", nullptr}};
        std::ofstream log(workspace.path / "records.jsonl", std::ios::binary);
        log << Json({{"op", "put"}, {"revision", uint64_t{1}}, {"item", item}}).dump() << '\n';
        IndexContext legacy;
        Document doc;
        doc.path = "memory:1";
        doc.body = "legacyamber";
        legacy.AddDocument(doc, false);
        Require(legacy.SaveIndex(PathText(workspace.path / "memory.idx").c_str()), "cannot create legacy index");
    }
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 1 && !store.IsActiveDocument(0), "legacy physical duplicate is active");
        Require(ActiveHits(store, "legacyamber") == std::vector<uint64_t>{1}, "legacy memory was not remapped");
        Put(store, "legacy", "legacysapphire");
        Require(ActiveHits(store, "legacyamber").empty(), "legacy obsolete posting is active");
        store.Execute({{"op", "put"}, {"namespace", {"one"}}, {"key", "legacy"}, {"value", {{"text", "notindexed"}}}, {"index", false}});
        Require(store.ActiveDocumentCount() == 0 && ActiveHits(store, "legacysapphire").empty(), "index=false retained a searchable revision");
    }
    {
        MemoryStore store(workspace.path);
        Require(store.ActiveDocumentCount() == 0 && ActiveHits(store, "legacyamber").empty(), "legacy posting resurrected on reopen");
        Require(store.Execute({{"op", "get"}, {"namespace", {"one"}}, {"key", "legacy"}}).at("value").at("text") == "notindexed", "legacy record compatibility was lost");
    }
}
}

int main() {
    try {
        TestExistingIndex();
        TestEmptyIndex();
        TestLegacyMemoryIndex();
        std::cout << "MemoryStore library tests passed\n";
        return 0;
    } catch (const std::exception& error) {
        std::cerr << error.what() << '\n';
        return 1;
    }
}
