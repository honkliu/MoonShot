#include "McpEndpoint.h"

#include <algorithm>
#include <random>

namespace moonshot::service {
namespace {
using Json = nlohmann::json;

void Reply(httplib::Response& response, int status, const Json& value) {
    response.status = status;
    response.set_content(value.dump(), "application/json");
}

void Error(httplib::Response& response, int status, const Json& id,
           int code, const std::string& message) {
    Reply(response, status, {{"jsonrpc", "2.0"}, {"id", id},
                            {"error", {{"code", code}, {"message", message}}}});
}

std::string SessionId() {
    std::random_device random;
    static constexpr char hex[] = "0123456789abcdef";
    std::string result;
    for (size_t i = 0; i < 32; ++i) {
        const auto value = random();
        result += hex[value & 15];
        result += hex[(value >> 4) & 15];
    }
    return result;
}

bool HasType(const Json& value, const std::string& type) {
    return type == "string" ? value.is_string()
         : type == "object" ? value.is_object()
         : type == "array" ? value.is_array()
         : type == "integer" ? value.is_number_integer()
         : type == "number" ? value.is_number()
         : type == "boolean" ? value.is_boolean() : false;
}

bool Validate(const Json& value, const Json& schema) {
    if (schema.contains("type") && !HasType(value, schema.at("type").get<std::string>())) return false;
    if (schema.contains("enum") && std::find(schema.at("enum").begin(), schema.at("enum").end(), value) == schema.at("enum").end()) return false;
    if (schema.contains("oneOf")) {
        size_t matches = 0;
        for (const auto& option : schema.at("oneOf")) matches += Validate(value, option);
        if (matches != 1) return false;
    }
    if (value.is_number() && schema.contains("minimum") && value < schema.at("minimum")) return false;
    if (value.is_number() && schema.contains("maximum") && value > schema.at("maximum")) return false;
    if (value.is_string() && schema.contains("minLength") && value.get_ref<const std::string&>().size() < schema.at("minLength").get<size_t>()) return false;
    if (value.is_array()) {
        if (schema.contains("minItems") && value.size() < schema.at("minItems").get<size_t>()) return false;
        if (schema.contains("items")) for (const auto& item : value) if (!Validate(item, schema.at("items"))) return false;
    }
    if (value.is_object() && schema.contains("properties")) {
        const auto& properties = schema.at("properties");
        for (const auto& [key, item] : value.items()) {
            if (properties.contains(key)) { if (!Validate(item, properties.at(key))) return false; }
            else if (schema.value("additionalProperties", true) == false) return false;
        }
        if (schema.contains("required")) for (const auto& key : schema.at("required"))
            if (!value.contains(key.get<std::string>())) return false;
    }
    return true;
}
}

McpEndpoint::McpEndpoint(httplib::Server& server, std::string path, Json tools, Call call)
    : m_Tools(std::move(tools)), m_Call(std::move(call)) {
    server.Post(path, [this](const auto& request, auto& response) { Post(request, response); });
    server.Get(path, [this](const auto& request, auto& response) {
        if (!ValidateSession(request, response, false)) return;
        response.status = 405;
        response.set_header("Allow", "POST, DELETE");
    });
    server.Delete(path, [this](const auto& request, auto& response) {
        if (!ValidateSession(request, response, false)) return;
        std::lock_guard guard(m_Mutex);
        m_Sessions.erase(request.get_header_value("Mcp-Session-Id"));
        response.status = 204;
    });
}

bool McpEndpoint::ValidateSession(const httplib::Request& request, httplib::Response& response,
                                  bool initialized) {
    std::lock_guard guard(m_Mutex);
    const auto now = std::chrono::steady_clock::now();
    for (auto it = m_Sessions.begin(); it != m_Sessions.end();) {
        if (now - it->second.LastUsed > std::chrono::minutes(30)) it = m_Sessions.erase(it);
        else ++it;
    }
    const auto id = request.get_header_value("Mcp-Session-Id");
    const auto found = m_Sessions.find(id);
    if (found == m_Sessions.end()) {
        Error(response, id.empty() ? 400 : 404, nullptr, -32000, "MCP session is missing or expired; initialize again");
        return false;
    }
    const auto protocol = request.get_header_value("MCP-Protocol-Version");
    if ((!protocol.empty() && protocol != found->second.Protocol)
        || (initialized && !found->second.Initialized)) {
        Error(response, 400, nullptr, -32600, "MCP session is not initialized or protocol version does not match");
        return false;
    }
    found->second.LastUsed = now;
    return true;
}

void McpEndpoint::Post(const httplib::Request& request, httplib::Response& response) {
    if (!request.get_header_value("Content-Type").starts_with("application/json")) {
        Error(response, 415, nullptr, -32600, "Content-Type must be application/json");
        return;
    }
    const auto body = Json::parse(request.body, nullptr, false);
    if (body.is_discarded()) { Error(response, 400, nullptr, -32700, "Parse error"); return; }
    const auto id = body.is_object() ? body.value("id", Json(nullptr)) : Json(nullptr);
    if (!body.is_object() || body.value("jsonrpc", Json()) != "2.0"
        || !body.contains("method") || !body.at("method").is_string()
        || (body.contains("id") && !id.is_string() && !id.is_number_integer())) {
        Error(response, 400, nullptr, -32600, "Invalid Request"); return;
    }
    const auto method = body.at("method").get<std::string>();
    const auto params = body.value("params", Json::object());
    if (!params.is_object()) { Error(response, 200, id, -32602, "params must be an object"); return; }
    if (method == "initialize") {
        if (!body.contains("id") || !params.contains("protocolVersion") || !params.at("protocolVersion").is_string()
            || !params.contains("capabilities") || !params.at("capabilities").is_object()
            || !params.contains("clientInfo") || !params.at("clientInfo").is_object()) {
            Error(response, 200, id, -32602, "Invalid initialize parameters"); return;
        }
        const auto requested = params.at("protocolVersion").get<std::string>();
        const std::string protocol = requested == "2025-06-18" || requested == "2025-11-25" ? requested : "2025-03-26";
        const auto session = SessionId();
        {
            // Expired sessions are evicted before enforcing the bounded session table.
            std::lock_guard guard(m_Mutex);
            const auto now = std::chrono::steady_clock::now();
            std::erase_if(m_Sessions, [&](const auto& entry) { return now - entry.second.LastUsed > std::chrono::minutes(30); });
            if (m_Sessions.size() >= 1024) { Error(response, 503, id, -32000, "Too many MCP sessions"); return; }
            m_Sessions.emplace(session, Session{false, protocol, now});
        }
        response.set_header("Mcp-Session-Id", session);
        Reply(response, 200, {{"jsonrpc", "2.0"}, {"id", id}, {"result", {
            {"protocolVersion", protocol}, {"capabilities", {{"tools", Json::object()}}},
            {"serverInfo", {{"name", "shennong"}, {"version", "1.0"}}}}}});
        return;
    }
    if (!ValidateSession(request, response, method != "notifications/initialized")) return;
    if (!body.contains("id")) {
        if (method == "notifications/initialized") {
            std::lock_guard guard(m_Mutex);
            const auto found = m_Sessions.find(request.get_header_value("Mcp-Session-Id"));
            if (found != m_Sessions.end()) found->second.Initialized = true;
        }
        response.status = 202;
        return;
    }
    Json result;
    if (method == "ping") result = Json::object();
    else if (method == "tools/list") result = {{"tools", m_Tools}};
    else if (method == "tools/call") {
        if (!params.contains("name") || !params.at("name").is_string()) {
            Error(response, 200, id, -32602, "Tool name must be a string"); return;
        }
        const auto name = params.at("name").get<std::string>();
        const auto found = std::find_if(m_Tools.begin(), m_Tools.end(), [&](const auto& tool) { return tool.at("name") == name; });
        if (found == m_Tools.end()) { Error(response, 200, id, -32602, "Unknown tool: " + name); return; }
        const auto args = params.value("arguments", Json::object());
        if (!Validate(args, found->at("inputSchema"))) {
            Error(response, 200, id, -32602, "Arguments do not match tool inputSchema"); return;
        }
        try {
            const auto value = m_Call(name, args);
            result = {{"content", Json::array({{{"type", "text"}, {"text", value.dump()}}})},
                      {"structuredContent", {{"result", value}}}, {"isError", false}};
        } catch (const std::exception& error) {
            result = {{"content", Json::array({{{"type", "text"}, {"text", error.what()}}})}, {"isError", true}};
        }
    } else { Error(response, 200, id, -32601, "Method not found"); return; }
    Reply(response, 200, {{"jsonrpc", "2.0"}, {"id", id}, {"result", std::move(result)}});
}
}
