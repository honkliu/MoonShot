#pragma once

#include <httplib.h>
#include <nlohmann/json.hpp>
#include <chrono>
#include <functional>
#include <map>
#include <mutex>
#include <string>

namespace moonshot::service {

class McpEndpoint {
public:
    using Json = nlohmann::json;
    using Call = std::function<Json(const std::string&, const Json&)>;

    McpEndpoint(httplib::Server& server, std::string path, Json tools, Call call);

private:
    struct Session {
        bool Initialized = false;
        std::string Protocol;
        std::chrono::steady_clock::time_point LastUsed;
    };

    void Post(const httplib::Request& request, httplib::Response& response);
    bool ValidateSession(const httplib::Request& request, httplib::Response& response,
                         bool initialized);
    Json m_Tools;
    Call m_Call;
    std::mutex m_Mutex;
    std::map<std::string, Session> m_Sessions;
};

}
