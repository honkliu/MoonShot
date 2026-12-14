#pragma once

#include <filesystem>
#include <cstdint>
#include <memory>
#include <string>
#include <nlohmann/json.hpp>

class IndexContext;

namespace moonshot::memory {

class MemoryStore {
public:
    explicit MemoryStore(const std::filesystem::path& directory);
    // Imported vectors are preserved; their model identity is unknown, so new
    // memory records in an imported index receive lexical indexing only.
    MemoryStore(const std::filesystem::path& directory, const std::filesystem::path& indexPath);
    ~MemoryStore();
    MemoryStore(const MemoryStore&) = delete;
    MemoryStore& operator=(const MemoryStore&) = delete;

    nlohmann::json Execute(const nlohmann::json& request);
    nlohmann::json Respond(const nlohmann::json& request);
    static nlohmann::json ReadSource(const std::filesystem::path& directory, const std::string& locator);

    // Query-only context: the host serializes access, including readers/tasks,
    // against MemoryStore mutations and must not write through the context.
    // Context() publishes pending records into the memory delta and can
    // invalidate prior references; copied source locators remain stable.
    IndexContext& Context();
    // Currently published main+delta index without publishing pending records.
    const IndexContext& PublishedContext() const;
    bool IsActiveDocument(uint64_t docId) const;
    uint64_t ActiveDocumentCount() const;
    std::string DocumentSource(uint64_t docId) const;
    nlohmann::json ResolveMemoryDocument(uint64_t docId, const std::string& expectedSource = {}) const;

private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

}
