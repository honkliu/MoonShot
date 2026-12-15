#pragma once

#include <httplib.h>
#include <nlohmann/json.hpp>
#include <functional>
#include <string>

namespace moonshot::service {

// Stateless streamable HTTP MCP: no Mcp-Session-Id, every POST stands alone.
class McpEndpoint {
public:
    using Json = nlohmann::json;
    using Call = std::function<Json(const std::string&, const Json&)>;

    McpEndpoint(httplib::Server& server, std::string path, Json tools, Call call);

private:
    void Post(const httplib::Request& request, httplib::Response& response);
    Json m_Tools;
    Call m_Call;
};

}
