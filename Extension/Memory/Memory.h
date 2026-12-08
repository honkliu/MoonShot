#pragma once

#include <filesystem>
#include <memory>
#include <nlohmann/json.hpp>

namespace moonshot::memory {

class MemoryStore {
public:
    explicit MemoryStore(const std::filesystem::path& directory);
    ~MemoryStore();
    MemoryStore(const MemoryStore&) = delete;
    MemoryStore& operator=(const MemoryStore&) = delete;

    nlohmann::json Execute(const nlohmann::json& request);
    nlohmann::json Respond(const nlohmann::json& request);

private:
    struct Impl;
    std::unique_ptr<Impl> impl_;
};

}
