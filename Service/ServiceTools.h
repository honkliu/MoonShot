#pragma once

#include <nlohmann/json.hpp>

namespace moonshot::service {
using Json = nlohmann::json;

inline Json Tool(const char* name, const char* description, Json properties,
                 Json required = Json::array(), bool readOnly = true) {
    return {{"name", name}, {"description", description},
            {"inputSchema", {{"type", "object"}, {"properties", std::move(properties)},
                             {"required", std::move(required)}, {"additionalProperties", false}}},
            {"annotations", {{"readOnlyHint", readOnly}, {"destructiveHint", !readOnly},
                             {"openWorldHint", false}}}};
}

inline Json SearchTools() {
    const Json text{{"type", "string"}};
    const Json integer{{"type", "integer"}, {"minimum", 0}};
    return Json::array({
        Tool("search", "Search this index using text, vector, or hybrid retrieval. Read originals with read_document using the returned document_id and source. Text query syntax: words (most should match), OR, -word or NOT word to exclude, title:/body:/url:/anchor:/meta: to pick a field, meta:riverbrain to boost memory records, filter:riverbrain to return only memory records, -meta:riverbrain to exclude them.",
             {{"mode", {{"type", "string"}, {"enum", {"text", "vector", "hybrid"}}, {"default", "text"}}},
              {"query", text}, {"vector", {{"type", "array"}, {"minItems", 1}, {"items", {{"type", "number"}}}}},
              {"fields", {{"type", "array"}, {"minItems", 1}, {"items", {{"type", "string"}, {"enum", {"anchor", "url", "title", "body", "meta"}}}}}},
              {"offset", integer}, {"limit", {{"type", "integer"}, {"minimum", 1}, {"maximum", 100}}},
              {"ef_search", {{"type", "integer"}, {"minimum", 1}, {"maximum", 1000000}}}}),
        Tool("read_document", "Read an indexed original document. Supply source from the search hit to retain the correct original across index updates.",
             {{"document_id", {{"type", "string"}, {"minLength", 1}}}, {"source", text}}, {"document_id"}),
        Tool("index_info", "Get index metadata, document count, vector availability, and embedding configuration.", Json::object())});
}

inline Json MemoryTools() {
    const Json text{{"type", "string"}, {"minLength", 1}};
    const Json number{{"type", "integer"}, {"minimum", 0}};
    const Json scope{{"namespace", {{"type", "array"}, {"minItems", 1}, {"items", text}, {"default", {"memory"}}}}};
    auto properties = [&](Json fields) {
        fields.update(scope);
        return fields;
    };
    return Json::array({
        Tool("memory_put", "Store a keyed JSON record and publish its searchable revision. Earlier originals are retained. Optional PDF attachments are stored as files under attachment_id, not in the record.",
             properties({{"key", text}, {"value", {{"type", "object"}}},
                         {"index", {{"oneOf", Json::array({Json{{"type", "boolean"}}, Json{{"type", "array"}, {"items", text}}})}}},
                         {"attachment_id", text},
                         {"attachments", {{"type", "array"}, {"minItems", 1}, {"items", {{"type", "object"},
                             {"properties", {{"name", text}, {"data", text}}}, {"required", {"name", "data"}},
                             {"additionalProperties", false}}}}}}),
             {"key", "value"}, false),
        Tool("memory_get", "Get a keyed record, optionally at a historical revision.",
             properties({{"key", text}, {"revision", {{"type", "integer"}, {"minimum", 1}}}}), {"key"}),
        Tool("memory_search", "Search records in a namespace. Omit query to list recent records. Returns original source locators. The query uses the search syntax and only matches memory records; filter:X additionally requires the meta tag X.",
             properties({{"query", {{"type", "string"}}}, {"filter", {{"type", "object"}}}, {"limit", number}, {"offset", number}})),
        Tool("memory_read", "Read an original record revision using its packed source locator.",
             properties({{"locator", text}}), {"locator"}),
        Tool("memory_history", "Read revision events, including deletions, in a namespace.",
             properties({{"key", text}, {"after_revision", number}, {"limit", number}})),
        Tool("memory_delete", "Remove a key from active retrieval, preserving its original revision history.",
             properties({{"key", text}}), {"key"}, false),
        Tool("memory_info", "Get record count, revision, and persistent index and original-log paths.", properties(Json::object()))});
}
}
