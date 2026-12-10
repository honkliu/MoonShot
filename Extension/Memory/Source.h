#pragma once

#include <charconv>
#include <cstdint>
#include <filesystem>
#include <fstream>
#include <limits>
#include <stdexcept>
#include <string>
#include <string_view>
#include <nlohmann/json.hpp>

namespace moonshot::memory {

inline nlohmann::json ReadSource(const std::filesystem::path& directory, const std::string& locator) {
    constexpr std::string_view prefix = "memory:records.jsonl#";
    if (!locator.starts_with(prefix))
        throw std::invalid_argument("invalid memory source locator");
    const auto separator = locator.find(':', prefix.size());
    if (separator == std::string::npos)
        throw std::invalid_argument("invalid memory source range");
    auto number = [](std::string_view text) {
        uint64_t value = 0;
        const auto [end, error] = std::from_chars(text.data(), text.data() + text.size(), value);
        if (error != std::errc{} || end != text.data() + text.size())
            throw std::invalid_argument("invalid memory source range");
        return value;
    };
    const auto offset = number(std::string_view(locator).substr(prefix.size(), separator - prefix.size()));
    const auto length = number(std::string_view(locator).substr(separator + 1));
    const auto path = directory / "records.jsonl";
    const auto size = std::filesystem::file_size(path);
    if (!length || offset > size || length > size - offset || length > SIZE_MAX
        || offset > static_cast<uint64_t>(std::numeric_limits<std::streamoff>::max())
        || length > static_cast<uint64_t>(std::numeric_limits<std::streamsize>::max()))
        throw std::invalid_argument("invalid memory source range");
    std::ifstream input(path, std::ios::binary);
    input.seekg(static_cast<std::streamoff>(offset));
    std::string bytes(static_cast<size_t>(length), '\0');
    if (!input.read(bytes.data(), static_cast<std::streamsize>(bytes.size())))
        throw std::runtime_error("cannot read memory source");
    const auto event = nlohmann::json::parse(bytes);
    auto item = event.at("item");
    const auto& ns = item.at("namespace");
    if (!ns.is_array() || ns.empty())
        throw std::invalid_argument("record namespace must be a nonempty string array");
    for (const auto& part : ns) {
        if (!part.is_string() || part.get_ref<const std::string&>().empty())
            throw std::invalid_argument("namespace components must be nonempty strings");
    }
    if (!item.at("key").is_string() || item.at("key").get_ref<const std::string&>().empty())
        throw std::invalid_argument("key must be a nonempty string");
    return item;
}

}
