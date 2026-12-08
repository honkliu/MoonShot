#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#include <csignal>
#include <sys/socket.h>
#include <unistd.h>
#endif
#include "Memory.h"
#include <iostream>

using Json = nlohmann::json;

Json Respond(moonshot::memory::MemoryStore& store, const std::string& line) {
    try { return store.Respond(Json::parse(line)); }
    catch (const std::exception& error) { return {{"ok", false}, {"error", error.what()}}; }
}

#ifdef _WIN32
using Socket = SOCKET;
constexpr Socket InvalidSocket = INVALID_SOCKET;
void Close(Socket socket) { closesocket(socket); }
#else
using Socket = int;
constexpr Socket InvalidSocket = -1;
void Close(Socket socket) { close(socket); }
#endif

void Serve(moonshot::memory::MemoryStore& store, const std::string& address) {
    if (!address.starts_with("127.0.0.1:")) throw std::invalid_argument("listen address must be 127.0.0.1:<port>");
    const auto portText = address.substr(10);
    size_t consumed = 0;
    const int port = std::stoi(portText, &consumed);
    if (consumed != portText.size() || port < 1 || port > 65535) throw std::invalid_argument("invalid listen port");
#ifdef _WIN32
    WSADATA data;
    if (WSAStartup(MAKEWORD(2, 2), &data) != 0) throw std::runtime_error("cannot initialize sockets");
#else
    std::signal(SIGPIPE, SIG_IGN);
#endif
    const auto listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener == InvalidSocket) throw std::runtime_error("cannot create listener");
    sockaddr_in endpoint{};
    endpoint.sin_family = AF_INET;
    endpoint.sin_port = htons(static_cast<uint16_t>(port));
    endpoint.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(listener, reinterpret_cast<sockaddr*>(&endpoint), sizeof(endpoint)) != 0 || listen(listener, SOMAXCONN) != 0) {
        Close(listener); throw std::runtime_error("cannot bind listener");
    }
    std::cerr << "Moonshot memory listening on " << address << '\n';
    for (;;) {
        const auto client = accept(listener, nullptr, nullptr);
        if (client == InvalidSocket) { Close(listener); throw std::runtime_error("cannot accept connection"); }
#ifdef _WIN32
        DWORD timeout = 30000;
#else
        timeval timeout{30, 0};
#endif
        setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&timeout), sizeof(timeout));
        setsockopt(client, SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char*>(&timeout), sizeof(timeout));
        std::string line;
        char buffer[8192];
        bool complete = false;
        for (;;) {
            const int count = recv(client, buffer, sizeof(buffer), 0);
            if (count <= 0) break;
            line.append(buffer, static_cast<size_t>(count));
            if (const auto end = line.find('\n'); end != std::string::npos) { line.resize(end); complete = true; break; }
        }
        if (complete) {
            const auto response = Respond(store, line).dump() + "\n";
            size_t sent = 0;
            while (sent < response.size()) {
                const int count = send(client, response.data() + sent, static_cast<int>(std::min<size_t>(response.size() - sent, INT_MAX)), 0);
                if (count <= 0) break;
                sent += count;
            }
        }
        Close(client);
    }
}

int Run(const std::vector<std::filesystem::path>& args) {
    try {
        if (args.size() != 1 && (args.size() != 3 || args[1] != "--listen")) throw std::invalid_argument("usage: moon_memory <workspace> [--listen 127.0.0.1:<port>]");
        moonshot::memory::MemoryStore store(args[0]);
        if (args.size() == 3) Serve(store, args[2].string());
        else for (std::string line; std::getline(std::cin, line);) std::cout << Respond(store, line).dump() << std::endl;
        return 0;
    } catch (const std::exception& error) { std::cerr << error.what() << '\n'; return 1; }
}

#ifdef _WIN32
int wmain(int argc, wchar_t** argv) {
    std::vector<std::filesystem::path> args;
    for (int i = 1; i < argc; ++i) args.emplace_back(argv[i]);
    return Run(args);
}
#else
int main(int argc, char** argv) {
    std::vector<std::filesystem::path> args;
    for (int i = 1; i < argc; ++i) args.emplace_back(argv[i]);
    return Run(args);
}
#endif
