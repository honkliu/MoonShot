#ifdef _WIN32
#  ifndef WIN32_LEAN_AND_MEAN
#    define WIN32_LEAN_AND_MEAN
#  endif
#  include <winsock2.h>
#  include <ws2tcpip.h>
#else
#  include <arpa/inet.h>
#  include <cerrno>
#  include <fcntl.h>
#  include <netinet/in.h>
#  include <sys/select.h>
#  include <sys/socket.h>
#  include <unistd.h>
#endif

#include "moonshot.h"
#include "Memory.h"
#include "McpEndpoint.h"
#include "ServiceTools.h"

#include <httplib.h>
#include <nlohmann/json.hpp>

#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <future>
#include <iostream>
#include <limits>
#include <mutex>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace {

using json = nlohmann::json;

#ifdef _WIN32
using socket_t = SOCKET;
static constexpr socket_t INVALID_SOCKET_FD = INVALID_SOCKET;
#else
using socket_t = int;
static constexpr socket_t INVALID_SOCKET_FD = -1;
#endif

static constexpr size_t MAX_REQUEST_BYTES = 2 * 1024 * 1024;
static constexpr size_t MAX_ATTACHMENT_BYTES = 64 * 1024 * 1024;
// Base64 PDF attachments travel inside memory_put on /memmcp.
static constexpr size_t MAX_MEMORY_REQUEST_BYTES = MAX_ATTACHMENT_BYTES / 3 * 4 + MAX_REQUEST_BYTES;
static constexpr size_t MAX_PAGE_SIZE = 100;
static constexpr size_t MAX_EF_SEARCH = 1000000;
static constexpr size_t BGE_MAX_TEXT_BYTES = 65536;
static constexpr size_t MAX_DOCUMENT_BYTES = 1024 * 1024;
static constexpr long BGE_TIMEOUT_MS = 2000;
static constexpr std::string_view WIKI_LOCATOR_PREFIX = "wiki:";

static std::string PathText(const std::filesystem::path& path)
{
    const auto text = path.u8string();
    return {text.begin(), text.end()};
}

struct Options {
    std::string ListenAddress = "127.0.0.1";
    uint16_t Port = 9000;
    std::string IndexPath;
    std::string WebPath;
    std::string WikiDataPath;
    std::string BgeHost = "127.0.0.1";
    uint16_t BgePort = 8765;
    std::string ServiceFile;
    std::string Token;
    bool ExitOnStdinClose = false;
};

enum class SearchMode {
    Text,
    Vector,
    Hybrid,
};

struct SearchRequest {
    SearchMode Mode = SearchMode::Text;
    std::string Query;
    std::vector<float> Vector;
    std::string Streams = "AUTB";
    size_t Offset = 0;
    size_t Limit = 20;
    size_t EfSearch = 0;
};

struct SearchHit {
    size_t Rank = 0;
    uint64_t DocumentId = 0;
    float Score = 0.0f;
    std::string Path;
    std::string Kind;
    std::string ExternalId;
    std::string Title;
    std::string Url;
};

struct SearchResponse {
    SearchMode Mode = SearchMode::Text;
    double TookMs = 0.0;
    size_t Offset = 0;
    size_t Limit = 0;
    bool HasMore = false;
    std::vector<SearchHit> Results;
};

class ApiError : public std::runtime_error {
public:
    ApiError(int status, std::string code, std::string message)
        : std::runtime_error(std::move(message))
        , Status(status)
        , Code(std::move(code))
    {}

    int Status;
    std::string Code;
};

#ifdef _WIN32
class SocketRuntime {
public:
    SocketRuntime()
    {
        WSADATA data{};
        if (WSAStartup(MAKEWORD(2, 2), &data) != 0)
            throw std::runtime_error("WSAStartup failed");
    }

    ~SocketRuntime()
    {
        WSACleanup();
    }
};
#endif

static std::string HomeDirectory()
{
#ifdef _WIN32
    const char* home = std::getenv("USERPROFILE");
    return home ? home : "C:/Users/Default";
#else
    const char* home = std::getenv("HOME");
    return home ? home : "/tmp";
#endif
}

static std::string DefaultIndexPath()
{
    return (std::filesystem::path(HomeDirectory()) / "moon.idx").string();
}

static std::string ExpandUserPath(const std::string& path)
{
    if (path == "~")
        return HomeDirectory();
    if (path.starts_with("~/") || path.starts_with("~\\"))
        return (std::filesystem::path(HomeDirectory()) / path.substr(2)).string();
    return path;
}

static uint16_t ParsePort(const std::string& value, std::string_view option)
{
    char* end = nullptr;
    const long parsed = std::strtol(value.c_str(), &end, 10);
    if (value.empty() || !end || *end != '\0' || parsed < (option == "--port" ? 0 : 1) || parsed > 65535)
        throw std::runtime_error("invalid " + std::string(option) + " value");
    return static_cast<uint16_t>(parsed);
}

static Options ParseArguments(int argc, char** argv)
{
    Options options;
    options.IndexPath = DefaultIndexPath();
    options.WebPath = PathText(std::filesystem::absolute(std::filesystem::u8path(argv[0])).parent_path() / "web");

    for (int i = 1; i < argc; ++i) {
        const std::string arg = argv[i];
        if (arg == "--listen" && i + 1 < argc) {
            options.ListenAddress = argv[++i];
        } else if (arg == "--port" && i + 1 < argc) {
            options.Port = ParsePort(argv[++i], arg);
        } else if (arg == "--index" && i + 1 < argc) {
            options.IndexPath = ExpandUserPath(argv[++i]);
        } else if (arg == "--ui" && i + 1 < argc) {
            options.WebPath = ExpandUserPath(argv[++i]);
        } else if (arg == "--wiki-data" && i + 1 < argc) {
            options.WikiDataPath = ExpandUserPath(argv[++i]);
        } else if (arg == "--service-file" && i + 1 < argc) {
            options.ServiceFile = ExpandUserPath(argv[++i]);
        } else if (arg == "--exit-on-stdin-close") {
            options.ExitOnStdinClose = true;
        } else if (arg == "--token" && i + 1 < argc) {
            options.Token = argv[++i];
            if (options.Token.size() < 32 || !std::all_of(options.Token.begin(), options.Token.end(),
                    [](unsigned char ch) { return std::isalnum(ch) || ch == '-' || ch == '_'; }))
                throw std::runtime_error("--token requires at least 32 URL-safe characters");
        } else if ((arg == "--bge-host" || arg == "--gbe-host") && i + 1 < argc) {
            options.BgeHost = argv[++i];
        } else if ((arg == "--bge-port" || arg == "--gbe-port") && i + 1 < argc) {
            options.BgePort = ParsePort(argv[++i], arg);
        } else if (arg == "--help" || arg == "-h") {
            std::cout << "usage: shennong [--listen 127.0.0.1] [--port 9000] [--index ~/moon.idx] "
                         "[--ui <web-directory>] "
                         "[--wiki-data <wikiextractor-root>] "
                         "[--service-file <discovery-json>] [--token <bearer-token>] [--exit-on-stdin-close] "
                         "[--bge-host 127.0.0.1] [--bge-port 8765]\n";
            std::exit(0);
        } else {
            throw std::runtime_error("unknown or incomplete argument: " + arg);
        }
    }

    return options;
}

using EmbeddingDeadline = std::chrono::steady_clock::time_point;

static void CloseSocket(socket_t socket)
{
#ifdef _WIN32
    closesocket(socket);
#else
    close(socket);
#endif
}

static bool WouldBlock()
{
#ifdef _WIN32
    const int error = WSAGetLastError();
    return error == WSAEWOULDBLOCK || error == WSAEINPROGRESS;
#else
    return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINPROGRESS;
#endif
}

static bool WaitForSocket(socket_t socket, bool writable, EmbeddingDeadline deadline)
{
    const auto remaining = std::chrono::duration_cast<std::chrono::microseconds>(
        deadline - std::chrono::steady_clock::now());
    if (remaining <= std::chrono::microseconds::zero())
        return false;

    fd_set descriptors;
    FD_ZERO(&descriptors);
    FD_SET(socket, &descriptors);
    timeval timeout{
        static_cast<long>(remaining.count() / 1000000),
        static_cast<decltype(timeval::tv_usec)>(remaining.count() % 1000000),
    };
    return select(static_cast<int>(socket + 1),
                  writable ? nullptr : &descriptors,
                  writable ? &descriptors : nullptr,
                  nullptr,
                  &timeout) > 0;
}

static bool SendAll(socket_t socket,
                    const void* data,
                    size_t length,
                    EmbeddingDeadline deadline)
{
    const char* current = static_cast<const char*>(data);
    while (length > 0) {
        if (!WaitForSocket(socket, true, deadline))
            return false;
#ifdef _WIN32
        const int sent = send(socket, current,
                              static_cast<int>(std::min<size_t>(length, 64 * 1024)), 0);
#else
    const ssize_t sent = send(socket, current, length, MSG_NOSIGNAL);
#endif
    if (sent < 0 && WouldBlock())
        continue;
        if (sent <= 0)
            return false;
        current += sent;
        length -= static_cast<size_t>(sent);
    }
    return true;
}

static bool ConnectWithTimeout(socket_t socket,
                               const sockaddr* address,
                               socklen_t addressLength,
                               EmbeddingDeadline deadline)
{
#ifdef _WIN32
    u_long nonBlocking = 1;
    if (ioctlsocket(socket, FIONBIO, &nonBlocking) != 0)
        return false;
#else
    const int flags = fcntl(socket, F_GETFL, 0);
    if (flags < 0 || fcntl(socket, F_SETFL, flags | O_NONBLOCK) != 0)
        return false;
#endif

    const int result = connect(socket, address, addressLength);
    if (result != 0) {
#ifdef _WIN32
        const int error = WSAGetLastError();
        if (error != WSAEWOULDBLOCK && error != WSAEINPROGRESS)
            return false;
#else
        if (errno != EINPROGRESS)
            return false;
#endif

        if (!WaitForSocket(socket, true, deadline))
            return false;

        int socketError = 0;
        socklen_t errorLength = sizeof(socketError);
        if (getsockopt(socket, SOL_SOCKET, SO_ERROR,
                       reinterpret_cast<char*>(&socketError), &errorLength) != 0
            || socketError != 0) {
            return false;
        }
    }

    return true;
}

static bool ReceiveAll(socket_t socket,
                       void* data,
                       size_t length,
                       EmbeddingDeadline deadline)
{
    char* current = static_cast<char*>(data);
    while (length > 0) {
        if (!WaitForSocket(socket, false, deadline))
            return false;
#ifdef _WIN32
        const int received = recv(socket, current,
                                  static_cast<int>(std::min<size_t>(length, 64 * 1024)), 0);
#else
        const ssize_t received = recv(socket, current, length, 0);
#endif
    if (received < 0 && WouldBlock())
        continue;
        if (received <= 0)
            return false;
        current += received;
        length -= static_cast<size_t>(received);
    }
    return true;
}

class BgeEmbeddingClient {
public:
    BgeEmbeddingClient(std::string host, uint16_t port)
        : m_Host(std::move(host))
        , m_Port(port)
    {
        m_Address.sin_family = AF_INET;
        m_Address.sin_port = htons(m_Port);
        if (inet_pton(AF_INET, m_Host.c_str(), &m_Address.sin_addr) != 1)
            throw std::runtime_error("--bge-host must be a numeric IPv4 address");
    }

    std::optional<std::vector<float>> Embed(std::string_view text) const
    {
        if (text.empty() || text.size() > BGE_MAX_TEXT_BYTES)
            return std::nullopt;

        const EmbeddingDeadline deadline = std::chrono::steady_clock::now()
            + std::chrono::milliseconds(BGE_TIMEOUT_MS);
        const socket_t socket = ::socket(AF_INET, SOCK_STREAM, 0);
        if (socket == INVALID_SOCKET_FD)
            return std::nullopt;
        if (!ConnectWithTimeout(socket,
                                reinterpret_cast<const sockaddr*>(&m_Address),
                                sizeof(m_Address),
                                deadline)) {
            CloseSocket(socket);
            return std::nullopt;
        }

        const size_t payloadSize = text.size();
        const uint32_t length = static_cast<uint32_t>(payloadSize);
        uint32_t dimension = 0;
        std::array<int8_t, DOC_VECTOR_DIM> encoded{};
        const bool success = SendAll(socket, &length, sizeof(length), deadline)
            && SendAll(socket, text.data(), payloadSize, deadline)
            && ReceiveAll(socket, &dimension, sizeof(dimension), deadline)
            && dimension == DOC_VECTOR_DIM
            && ReceiveAll(socket, encoded.data(), encoded.size(), deadline);
        CloseSocket(socket);

        if (!success)
            return std::nullopt;

        std::vector<float> vector(DOC_VECTOR_DIM);
        for (size_t i = 0; i < vector.size(); ++i)
            vector[i] = static_cast<float>(encoded[i]) / 128.0f;
        return vector;
    }

    const std::string& Host() const { return m_Host; }
    uint16_t Port() const { return m_Port; }

private:
    std::string m_Host;
    uint16_t m_Port;
    sockaddr_in m_Address{};
};

static std::string_view SearchModeName(SearchMode mode)
{
    switch (mode) {
    case SearchMode::Text: return "text";
    case SearchMode::Vector: return "vector";
    case SearchMode::Hybrid: return "hybrid";
    }
    return "unknown";
}

static SearchMode ParseSearchMode(const json& body)
{
    if (!body.contains("mode") || !body["mode"].is_string())
        throw ApiError(422, "invalid_mode", "mode must be text, vector, or hybrid");

    const std::string mode = body["mode"].get<std::string>();
    if (mode == "text")
        return SearchMode::Text;
    if (mode == "vector")
        return SearchMode::Vector;
    if (mode == "hybrid")
        return SearchMode::Hybrid;
    throw ApiError(422, "invalid_mode", "mode must be text, vector, or hybrid");
}

static size_t ReadSize(const json& body,
                       std::string_view name,
                       size_t defaultValue,
                       size_t minimum,
                       size_t maximum)
{
    if (!body.contains(name))
        return defaultValue;

    const json& value = body.at(name);
    uint64_t parsed = 0;
    if (value.is_number_unsigned()) {
        parsed = value.get<uint64_t>();
    } else if (value.is_number_integer()) {
        const int64_t signedValue = value.get<int64_t>();
        if (signedValue < 0)
            throw ApiError(422, "invalid_pagination", std::string(name) + " is out of range");
        parsed = static_cast<uint64_t>(signedValue);
    } else {
        throw ApiError(422, "invalid_pagination", std::string(name) + " must be an integer");
    }

    if (parsed < minimum || parsed > maximum)
        throw ApiError(422, "invalid_pagination", std::string(name) + " is out of range");
    return static_cast<size_t>(parsed);
}

static std::string ParseFields(const json& body)
{
    if (!body.contains("fields"))
        return "AUTB";
    if (!body["fields"].is_array() || body["fields"].empty())
        throw ApiError(422, "invalid_fields", "fields must be a non-empty array");

    std::string streams;
    for (const json& fieldValue : body["fields"]) {
        if (!fieldValue.is_string())
            throw ApiError(422, "invalid_fields", "every field must be a string");

        const std::string field = fieldValue.get<std::string>();
        char stream = '\0';
        if (field == "anchor") stream = 'A';
        else if (field == "url") stream = 'U';
        else if (field == "title") stream = 'T';
        else if (field == "body") stream = 'B';
        else if (field == "meta") stream = 'M';
        else throw ApiError(422, "invalid_fields", "unknown search field: " + field);

        if (streams.find(stream) == std::string::npos)
            streams.push_back(stream);
    }
    return streams;
}

static std::vector<float> ParseVector(const json& body)
{
    if (!body.contains("vector"))
        return {};
    if (!body["vector"].is_array() || body["vector"].empty())
        throw ApiError(422, "invalid_vector", "vector must be a non-empty array");

    std::vector<float> vector;
    vector.reserve(body["vector"].size());
    for (const json& component : body["vector"]) {
        if (!component.is_number())
            throw ApiError(422, "invalid_vector", "every vector component must be numeric");
        const double value = component.get<double>();
        if (!std::isfinite(value)
            || std::abs(value) > static_cast<double>(std::numeric_limits<float>::max())) {
            throw ApiError(422, "invalid_vector", "every vector component must be finite");
        }
        vector.push_back(static_cast<float>(value));
    }
    return vector;
}

static SearchRequest ParseSearchRequest(const json& body, size_t documentCount)
{
    if (!body.is_object())
        throw ApiError(400, "invalid_request", "request body must be a JSON object");

    static constexpr std::array<std::string_view, 7> allowedFields{
        "mode", "query", "vector", "fields", "offset", "limit", "ef_search"
    };
    for (const auto& [name, _] : body.items()) {
        if (std::find(allowedFields.begin(), allowedFields.end(), name) == allowedFields.end())
            throw ApiError(400, "unknown_property", "unknown request property: " + name);
    }

    SearchRequest request;
    request.Mode = ParseSearchMode(body);
    if (request.Mode != SearchMode::Text)
        throw ApiError(503, "vector_search_disabled", "vector and hybrid search are disabled");
    if (body.contains("query")) {
        if (!body["query"].is_string())
            throw ApiError(422, "invalid_query", "query must be a string");
        request.Query = body["query"].get<std::string>();
    }
    request.Vector = ParseVector(body);
    request.Offset = ReadSize(body, "offset", 0, 0, documentCount == 0 ? 0 : documentCount - 1);
    request.Limit = ReadSize(body, "limit", 20, 1, MAX_PAGE_SIZE);

    const bool hasQuery = !request.Query.empty();
    const bool hasVector = !request.Vector.empty();
    const bool hasFields = body.contains("fields");
    const bool hasEfSearch = body.contains("ef_search");

    switch (request.Mode) {
    case SearchMode::Text:
        if (!hasQuery || hasVector)
            throw ApiError(422, "invalid_text_request", "text mode requires query and rejects vector");
        if (hasEfSearch)
            throw ApiError(422, "invalid_text_request", "ef_search is only valid in vector mode");
        request.Streams = ParseFields(body);
        break;

    case SearchMode::Vector:
        if (hasQuery == hasVector)
            throw ApiError(422, "invalid_vector_request", "vector mode requires exactly one of query or vector");
        if (hasFields)
            throw ApiError(422, "invalid_vector_request", "fields are not valid in vector mode");
        request.EfSearch = ReadSize(body, "ef_search",
                                    std::max<size_t>(200, request.Offset + request.Limit + 1),
                                    1, MAX_EF_SEARCH);
        if (request.EfSearch < request.Offset + request.Limit + 1)
            throw ApiError(422, "invalid_ef_search", "ef_search must cover the requested result window");
        break;

    case SearchMode::Hybrid:
        if (!hasQuery)
            throw ApiError(422, "invalid_hybrid_request", "hybrid mode requires query");
        if (hasEfSearch)
            throw ApiError(422, "invalid_hybrid_request", "ef_search does not affect current hybrid retrieval");
        request.Streams = ParseFields(body);
        break;
    }

    return request;
}

struct WikiLocator {
    std::filesystem::path RelativePath;
    uint64_t Offset = 0;
    uint64_t Length = 0;
};

struct WikiRecord {
    std::string ExternalId;
    std::string RevisionId;
    std::string Title;
    std::string Url;
    std::string Content;
};

static bool ParseUint64(std::string_view text, uint64_t& value)
{
    if (text.empty())
        return false;
    uint64_t parsed = 0;
    for (const char ch : text) {
        if (ch < '0' || ch > '9')
            return false;
        const uint64_t digit = static_cast<uint64_t>(ch - '0');
        if (parsed > (std::numeric_limits<uint64_t>::max() - digit) / 10)
            return false;
        parsed = parsed * 10 + digit;
    }
    value = parsed;
    return true;
}

static std::optional<WikiLocator> ParseWikiLocator(const std::string& locator)
{
    if (!locator.starts_with(WIKI_LOCATOR_PREFIX))
        return std::nullopt;

    const size_t marker = locator.rfind('#');
    const size_t separator = locator.rfind(':');
    if (marker == std::string::npos || separator == std::string::npos
        || marker <= WIKI_LOCATOR_PREFIX.size() || separator <= marker + 1) {
        throw ApiError(404, "document_not_found", "wiki document locator is invalid");
    }

    const std::string relativeText = locator.substr(
        WIKI_LOCATOR_PREFIX.size(), marker - WIKI_LOCATOR_PREFIX.size());
    if (relativeText.empty() || relativeText.find('\\') != std::string::npos
        || relativeText.find(':') != std::string::npos) {
        throw ApiError(404, "document_not_found", "wiki document locator is invalid");
    }

    WikiLocator parsed;
    parsed.RelativePath = std::filesystem::path(relativeText);
    if (parsed.RelativePath.is_absolute() || parsed.RelativePath.has_root_path())
        throw ApiError(404, "document_not_found", "wiki document locator is invalid");
    for (const auto& component : parsed.RelativePath) {
        if (component == "." || component == "..")
            throw ApiError(404, "document_not_found", "wiki document locator is invalid");
    }
    if (!ParseUint64(std::string_view(locator).substr(marker + 1, separator - marker - 1), parsed.Offset)
        || !ParseUint64(std::string_view(locator).substr(separator + 1), parsed.Length)
        || parsed.Length == 0) {
        throw ApiError(404, "document_not_found", "wiki document locator is invalid");
    }
    return parsed;
}

static bool IsWithin(const std::filesystem::path& root, const std::filesystem::path& candidate)
{
    auto rootIt = root.begin();
    auto candidateIt = candidate.begin();
    for (; rootIt != root.end(); ++rootIt, ++candidateIt) {
        if (candidateIt == candidate.end() || *rootIt != *candidateIt)
            return false;
    }
    return true;
}

static bool ReadJsonIdentifier(const json& value, const char* name, std::string& out)
{
    const auto it = value.find(name);
    if (it == value.end())
        return false;
    if (it->is_string()) {
        out = it->get<std::string>();
        return true;
    }
    if (it->is_number_unsigned()) {
        out = std::to_string(it->get<uint64_t>());
        return true;
    }
    if (it->is_number_integer()) {
        out = std::to_string(it->get<int64_t>());
        return true;
    }
    return false;
}

static bool ReadJsonString(const json& value, const char* name, std::string& out)
{
    const auto it = value.find(name);
    if (it == value.end() || !it->is_string())
        return false;
    out = it->get<std::string>();
    return true;
}

static std::filesystem::path RecordDirectory(const std::string& indexPath)
{
    const auto path = std::filesystem::u8path(indexPath);
    return path.filename() == "memory.idx" ? path.parent_path()
        : std::filesystem::path(path).concat(".records");
}

static bool IsAttachmentId(const std::string& id)
{
    return id.size() == 32 && std::all_of(id.begin(), id.end(), [](char c) {
        return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
    });
}

static bool IsAttachmentName(const std::string& name)
{
    return name.size() == 11 && name.starts_with("part-") && name.ends_with(".pdf")
        && std::isdigit(static_cast<unsigned char>(name[5])) && std::isdigit(static_cast<unsigned char>(name[6]));
}

static std::string DecodeBase64(const std::string& text)
{
    auto value = [](char c) -> int {
        if (c >= 'A' && c <= 'Z') return c - 'A';
        if (c >= 'a' && c <= 'z') return c - 'a' + 26;
        if (c >= '0' && c <= '9') return c - '0' + 52;
        return c == '+' ? 62 : c == '/' ? 63 : -1;
    };
    if (text.size() % 4 != 0)
        throw std::invalid_argument("attachment data must be base64");
    const size_t padding = text.ends_with("==") ? 2 : text.ends_with('=') ? 1 : 0;
    std::string out;
    out.reserve(text.size() / 4 * 3);
    for (size_t i = 0; i < text.size(); i += 4) {
        int quad[4];
        for (size_t j = 0; j < 4; ++j) {
            const bool pad = i + j >= text.size() - padding;
            quad[j] = pad ? 0 : value(text[i + j]);
            if (quad[j] < 0) throw std::invalid_argument("attachment data must be base64");
        }
        const uint32_t bits = (quad[0] << 18) | (quad[1] << 12) | (quad[2] << 6) | quad[3];
        out.push_back(static_cast<char>(bits >> 16));
        out.push_back(static_cast<char>(bits >> 8));
        out.push_back(static_cast<char>(bits));
    }
    out.resize(out.size() - padding);
    return out;
}

static std::string MakeRequestId();
static json SearchResponseJson(const SearchResponse& response, const std::string& requestId);

class SearchService {
public:
    SearchService(std::string indexPath,
                  std::string wikiDataPath,
                  std::string bgeHost,
                  uint16_t bgePort)
        : m_IndexPath(std::move(indexPath))
        , m_Embedding(std::move(bgeHost), bgePort)
        , m_Memory(RecordDirectory(m_IndexPath), std::filesystem::u8path(m_IndexPath))
    {
        if (!wikiDataPath.empty()) {
            std::error_code error;
            m_WikiDataRoot = std::filesystem::canonical(wikiDataPath, error);
            if (error || !std::filesystem::is_directory(*m_WikiDataRoot))
                throw std::runtime_error("wiki data root is not a directory: " + wikiDataPath);
        }
    }

    SearchResponse Search(SearchRequest request)
    {
        std::lock_guard guard(m_Mutex);
        auto& context = m_Memory.Context();
        const auto started = std::chrono::steady_clock::now();

        if ((request.Mode == SearchMode::Vector || request.Mode == SearchMode::Hybrid)
            && request.Vector.empty()) {
            if (request.Query.size() > BGE_MAX_TEXT_BYTES)
                throw ApiError(422, "query_too_long", "query is too large for embedding");
            auto vector = m_Embedding.Embed(request.Query);
            if (!vector)
                throw ApiError(503, "embedding_unavailable", "query embedding is unavailable");
            request.Vector = std::move(*vector);
        }

        if (!request.Vector.empty()) {
            const size_t dimension = context.VectorDimension();
            if (dimension > 0 && request.Vector.size() != dimension) {
                throw ApiError(422, "invalid_vector_dimension",
                               "expected " + std::to_string(dimension)
                               + " dimensions but received "
                               + std::to_string(request.Vector.size()));
            }
            double squaredNorm = 0.0;
            for (float component : request.Vector)
                squaredNorm += static_cast<double>(component) * component;
            if (!(squaredNorm > 0.0) || !std::isfinite(squaredNorm))
                throw ApiError(422, "invalid_vector", "vector must have a finite non-zero magnitude");
            if (dimension == 0 || (request.Mode == SearchMode::Vector && context.VectorCount() == 0))
                throw ApiError(503, "vector_search_unavailable", "the loaded index has no vector index");
        }

        const std::string query = request.Mode == SearchMode::Vector ? "" : request.Query;
        std::string text;
        auto required = std::make_shared<AndNode>();
        std::istringstream words(query);
        for (std::string word; words >> word;) {
            if (!word.starts_with("filter:")) { text += word + ' '; continue; }
            for (const auto& token : context.GetTokenizer()->Tokenize(word.c_str() + 7))
                required->children.push_back(std::make_shared<TermNode>(token + "M"));
        }
        std::unique_ptr<EvalTree> tree(context.GetCompiler()->Compile(text.c_str(), request.Streams.c_str(), nullptr, QueryCompileMode::WeakAndBigramBoostForDoc));
        if (!required->children.empty()) {
            if (tree->root) required->children.push_back(tree->root);
            tree->root = required;
        }
        tree->vector_query = request.Vector;
        std::unique_ptr<IndexSearchExecutor> executor(context.GetExecutor());
        const auto count = static_cast<size_t>(context.TotalDocumentCount());
        const auto needed = request.Offset + request.Limit + 1;
        size_t window = std::min(count, needed);
        std::vector<SearchResult> results;
        for (;;) {
            if (window > static_cast<size_t>(std::numeric_limits<int>::max()))
                throw ApiError(422, "result_window_too_large", "requested result window is too large");
            tree->vector_ef_search = request.Mode == SearchMode::Vector ? std::max(request.EfSearch, window) : request.EfSearch;
            results = executor->Execute(context.GetReader(tree.get()), static_cast<int>(window),
                                        tree->HasTextQuery() && tree->HasVectorQuery() ? &tree->vector_query : nullptr);
            const auto returned = results.size();
            std::erase_if(results, [&](const auto& hit) {
                return !m_Memory.IsActiveDocument(ReaderDocumentIDValue(hit.doc_id));
            });
            if (results.size() >= needed || returned < window || window >= count) break;
            window = std::min(count, window + std::max<size_t>(window, 1));
        }

        SearchResponse response;
        response.Mode = request.Mode;
        response.Offset = request.Offset;
        response.Limit = request.Limit;
        response.HasMore = results.size() > request.Offset + request.Limit;

        const size_t end = std::min(results.size(), request.Offset + request.Limit);
        response.Results.reserve(end > request.Offset ? end - request.Offset : 0);
        for (size_t i = request.Offset; i < end; ++i) {
            const SearchResult& result = results[i];
            const uint64_t documentId = ReaderDocumentIDValue(result.doc_id);
            SearchHit hit{
                i + 1,
                documentId,
                result.score,
                context.GetDocPath(documentId),
            };
            if (hit.Path.starts_with("memory:")) {
                const auto item = m_Memory.ResolveMemoryDocument(documentId);
                if (!item.is_null()) {
                    const auto& value = item.at("value");
                    hit.Kind = "memory";
                    hit.Title = item.at("key").get<std::string>();
                    if (value.is_object() && value.contains("title") && value.at("title").is_string()
                        && !value.at("title").get_ref<const std::string&>().empty())
                        hit.Title = value.at("title").get<std::string>();
                    if (value.is_object() && value.contains("url") && value.at("url").is_string())
                        hit.Url = value.at("url").get<std::string>();
                }
            }
            if (hit.Path.starts_with(WIKI_LOCATOR_PREFIX)) {
                try {
                    const WikiRecord record = ReadWikiRecord(hit.Path);
                    hit.Kind = "wiki";
                    hit.ExternalId = record.ExternalId;
                    hit.Title = record.Title;
                    hit.Url = record.Url;
                } catch (const ApiError&) {
                    hit.Kind = "wiki";
                }
            }
            response.Results.push_back(std::move(hit));
        }

        response.TookMs = std::chrono::duration<double, std::milli>(
            std::chrono::steady_clock::now() - started).count();
        return response;
    }

    json ReadyStatus() const
    {
        std::lock_guard guard(m_Mutex);
        const auto& context = m_Memory.PublishedContext();
        const IndexFileHeader& header = context.GetIndexFileHeader();
        return {
            {"status", "ready"},
            {"index", m_IndexPath},
            {"documents", m_Memory.ActiveDocumentCount()},
            {"avg_doc_len", header.IFH_AvgDocLength},
            {"vector_count", context.VectorCount()},
            {"vector_dim", context.VectorDimension()},
            {"wiki_data_configured", m_WikiDataRoot.has_value()},
            {"embedding", {
                {"configured", true},
                {"host", m_Embedding.Host()},
                {"port", m_Embedding.Port()},
            }},
        };
    }

    size_t DocumentCount() const
    {
        std::lock_guard guard(m_Mutex);
        return static_cast<size_t>(m_Memory.ActiveDocumentCount());
    }

    json SearchJson(const json& body)
    {
        std::lock_guard guard(m_Mutex);
        return SearchResponseJson(Search(ParseSearchRequest(body, DocumentCount())), MakeRequestId());
    }

    json Memory(const std::string& name, json args)
    {
        std::lock_guard guard(m_Mutex);
        static const std::map<std::string, std::string> operations{
            {"memory_put", "put"}, {"memory_get", "get"}, {"memory_search", "search"},
            {"memory_read", "read_source"}, {"memory_history", "history"},
            {"memory_delete", "delete"}, {"memory_info", "info"}};
        const auto attachments = name == "memory_put" ? PutAttachments(args) : std::filesystem::path();
        args["op"] = operations.at(name);
        if (!args.contains("namespace")) args["namespace"] = json::array({"memory"});
        json result;
        try {
            result = m_Memory.Execute(args);
        } catch (...) {
            std::error_code error;
            if (!attachments.empty()) std::filesystem::remove_all(attachments, error);
            throw;
        }
        if (name == "memory_read" && result.at("namespace") != args.at("namespace"))
            throw std::invalid_argument("source is outside requested namespace");
        return result;
    }

    // Writes the PDFs to attachments/<attachment_id>/ before the record that links to them.
    // Returns the new directory so a failed put can remove it.
    std::filesystem::path PutAttachments(json& args) const
    {
        if (!args.contains("attachment_id") && !args.contains("attachments")) return {};
        if (!args.contains("attachment_id") || !args.contains("attachments"))
            throw std::invalid_argument("attachment_id and attachments must be supplied together");
        const auto id = args.at("attachment_id").get<std::string>();
        if (!IsAttachmentId(id))
            throw std::invalid_argument("attachment_id must be 32 lowercase hexadecimal characters");
        std::vector<std::pair<std::string, std::string>> files;
        size_t total = 0;
        for (const auto& item : args.at("attachments")) {
            auto fileName = item.at("name").get<std::string>();
            if (!IsAttachmentName(fileName))
                throw std::invalid_argument("attachment name must be part-NN.pdf");
            for (const auto& [existing, _] : files)
                if (existing == fileName) throw std::invalid_argument("attachment names must be unique");
            auto data = DecodeBase64(item.at("data").get<std::string>());
            total += data.size();
            if (total > MAX_ATTACHMENT_BYTES)
                throw std::invalid_argument("attachments exceed 64 MiB");
            if (data.find("%PDF-") >= 1024)
                throw std::invalid_argument("attachment is not a PDF");
            files.emplace_back(std::move(fileName), std::move(data));
        }
        args.erase("attachment_id");
        args.erase("attachments");

        std::error_code error;
        const auto directory = std::filesystem::canonical(RecordDirectory(m_IndexPath), error);
        if (error) throw std::runtime_error("memory directory is unavailable");
        const auto root = directory / "attachments";
        std::filesystem::create_directory(root, error);
        if (error || std::filesystem::canonical(root, error) != root || error)
            throw std::runtime_error("attachment directory is unavailable");
        const auto folder = root / id;
        if (!std::filesystem::create_directory(folder, error))
            throw std::invalid_argument(error ? "attachment directory could not be created"
                                              : "attachment_id already exists");
        try {
            for (const auto& [fileName, data] : files) {
                std::ofstream output(folder / fileName, std::ios::binary | std::ios::trunc);
                output.write(data.data(), static_cast<std::streamsize>(data.size()));
                output.close();
                if (!output) throw std::runtime_error("attachment could not be written");
            }
        } catch (...) {
            std::filesystem::remove_all(folder, error);
            throw;
        }
        return folder;
    }

    std::filesystem::path MemoryAttachment(const std::string& id, const std::string& name) const
    {
        std::error_code error;
        const auto directory = std::filesystem::canonical(RecordDirectory(m_IndexPath), error);
        if (error) throw ApiError(404, "not_found", "PDF attachment not found");
        const auto root = std::filesystem::canonical(directory / "attachments", error);
        if (error || root != directory / "attachments")
            throw ApiError(404, "not_found", "PDF attachment not found");
        const auto expected = root / id / name;
        const auto file = std::filesystem::canonical(expected, error);
        if (error || file != expected || !std::filesystem::is_regular_file(file, error))
            throw ApiError(404, "not_found", "PDF attachment not found");
        return file;
    }

    json GetDocument(uint64_t documentId, const std::string& source = "") const
    {
        std::lock_guard guard(m_Mutex);
        if (source.starts_with("memory:"))
            return MemoryPreview(documentId, moonshot::memory::MemoryStore::ReadSource(RecordDirectory(m_IndexPath), source));
        const std::string path = m_Memory.DocumentSource(documentId);
        if (!source.empty() && source != path)
            throw ApiError(409, "document_changed", "document changed; search again");
        if (!m_Memory.IsActiveDocument(documentId))
            throw ApiError(404, "document_not_found", "document was not found");
        if (path.empty())
            throw ApiError(404, "document_not_found", "document was not found");
        if (path.starts_with("memory:"))
            return MemoryPreview(documentId, m_Memory.ResolveMemoryDocument(documentId));
        if (path.starts_with(WIKI_LOCATOR_PREFIX)) {
            WikiRecord record = ReadWikiRecord(path);
            return {
                {"document_id", std::to_string(documentId)},
                {"kind", "wiki"},
                {"external_id", std::move(record.ExternalId)},
                {"revision_id", std::move(record.RevisionId)},
                {"title", std::move(record.Title)},
                {"url", std::move(record.Url)},
                {"content", std::move(record.Content)},
            };
        }
        if (path.starts_with("http://") || path.starts_with("https://")) {
            return {
                {"document_id", std::to_string(documentId)},
                {"kind", "url"},
                {"url", path},
            };
        }

        const std::filesystem::path filePath(path);
        std::error_code error;
        if (!std::filesystem::is_regular_file(filePath, error) || error)
            throw ApiError(404, "document_not_found", "document file is unavailable");

        const uintmax_t fileSize = std::filesystem::file_size(filePath, error);
        if (error)
            throw ApiError(404, "document_not_found", "document file is unavailable");
        const size_t bytes = static_cast<size_t>(std::min<uintmax_t>(fileSize, MAX_DOCUMENT_BYTES));
        std::ifstream input(filePath, std::ios::binary);
        if (!input)
            throw ApiError(403, "document_unreadable", "document file cannot be read");
        std::string content(bytes, '\0');
        input.read(content.data(), static_cast<std::streamsize>(content.size()));
        content.resize(static_cast<size_t>(input.gcount()));
        if (content.find('\0') != std::string::npos)
            throw ApiError(415, "unsupported_document_type", "document is not a text file");

        std::string contentType = "text/plain; charset=utf-8";
        std::string extension = filePath.extension().string();
        std::transform(extension.begin(), extension.end(), extension.begin(),
                       [](unsigned char ch) { return static_cast<char>(std::tolower(ch)); });
        if (extension == ".md" || extension == ".markdown")
            contentType = "text/markdown; charset=utf-8";
        else if (extension == ".html" || extension == ".htm")
            contentType = "text/html; charset=utf-8";

        return {
            {"document_id", std::to_string(documentId)},
            {"kind", "file"},
            {"path", path},
            {"content_type", contentType},
            {"content", std::move(content)},
            {"truncated", fileSize > bytes},
        };
    }

private:
    static json MemoryPreview(uint64_t id, const json& item)
    {
        return {{"document_id", std::to_string(id)}, {"kind", "memory"},
                {"title", item.at("key")}, {"content_type", "application/json; charset=utf-8"},
                {"content", item.dump(2)}, {"truncated", false}};
    }

    WikiRecord ReadWikiRecord(const std::string& locator) const
    {
        if (!m_WikiDataRoot)
            throw ApiError(503, "wiki_data_unconfigured", "wiki data root is not configured");
        const auto parsed = ParseWikiLocator(locator);
        if (!parsed)
            throw ApiError(404, "document_not_found", "wiki document locator is invalid");

        std::error_code error;
        const std::filesystem::path filePath = std::filesystem::canonical(
            *m_WikiDataRoot / parsed->RelativePath, error);
        if (error || !IsWithin(*m_WikiDataRoot, filePath)
            || !std::filesystem::is_regular_file(filePath, error) || error) {
            throw ApiError(404, "document_not_found", "wiki document shard is unavailable");
        }

        const uintmax_t fileSize = std::filesystem::file_size(filePath, error);
        if (error || parsed->Offset > fileSize || parsed->Length > fileSize - parsed->Offset
            || parsed->Length > static_cast<uint64_t>(std::numeric_limits<size_t>::max())
            || parsed->Length > static_cast<uint64_t>(std::numeric_limits<std::streamsize>::max())) {
            throw ApiError(404, "document_not_found", "wiki document locator is out of bounds");
        }

        std::ifstream input(filePath, std::ios::binary);
        if (!input)
            throw ApiError(403, "document_unreadable", "wiki document shard cannot be read");
        input.seekg(static_cast<std::streamoff>(parsed->Offset));
        std::string bytes(static_cast<size_t>(parsed->Length), '\0');
        input.read(bytes.data(), static_cast<std::streamsize>(bytes.size()));
        if (input.gcount() != static_cast<std::streamsize>(bytes.size()))
            throw ApiError(404, "document_not_found", "wiki document record is incomplete");

        const json value = json::parse(bytes, nullptr, false);
        WikiRecord record;
        if (value.is_discarded() || !value.is_object()
            || !ReadJsonIdentifier(value, "id", record.ExternalId)
            || !ReadJsonIdentifier(value, "revid", record.RevisionId)
            || !ReadJsonString(value, "title", record.Title)
            || !ReadJsonString(value, "url", record.Url)
            || !ReadJsonString(value, "text", record.Content)) {
            throw ApiError(415, "invalid_wiki_document", "wiki document record is invalid");
        }
        return record;
    }

    std::string m_IndexPath;
    std::optional<std::filesystem::path> m_WikiDataRoot;
    BgeEmbeddingClient m_Embedding;
    mutable std::recursive_mutex m_Mutex;
    mutable moonshot::memory::MemoryStore m_Memory;
};

static std::string MakeRequestId()
{
    static std::atomic<uint64_t> sequence{0};
    const auto now = std::chrono::duration_cast<std::chrono::microseconds>(
        std::chrono::system_clock::now().time_since_epoch()).count();
    return std::to_string(now) + "-" + std::to_string(sequence.fetch_add(1));
}

static json SearchResponseJson(const SearchResponse& response, const std::string& requestId)
{
    json results = json::array();
    for (const SearchHit& hit : response.Results) {
        json result{
            {"rank", hit.Rank},
            {"document_id", std::to_string(hit.DocumentId)},
            {"score", std::isfinite(hit.Score) ? json(hit.Score) : json(nullptr)},
            {"path", hit.Path.empty() ? json(nullptr) : json(hit.Path)},
            {"source", hit.Path.empty() ? json(nullptr) : json(hit.Path)},
            {"kind", hit.Kind.empty() ? json(nullptr) : json(hit.Kind)},
            {"external_id", hit.ExternalId.empty() ? json(nullptr) : json(hit.ExternalId)},
            {"title", hit.Title.empty() ? json(nullptr) : json(hit.Title)},
            {"url", hit.Url.empty() ? json(nullptr) : json(hit.Url)},
        };
        results.push_back(std::move(result));
    }

    return {
        {"request_id", requestId},
        {"mode", SearchModeName(response.Mode)},
        {"took_ms", response.TookMs},
        {"offset", response.Offset},
        {"limit", response.Limit},
        {"returned", response.Results.size()},
        {"has_more", response.HasMore},
        {"next_offset", response.HasMore
            ? json(response.Offset + response.Results.size())
            : json(nullptr)},
        {"results", std::move(results)},
    };
}

static void SetJsonResponse(httplib::Response& response, int status, const json& body)
{
    response.status = status;
    response.set_content(body.dump(-1, ' ', false, json::error_handler_t::replace),
                         "application/json; charset=utf-8");
}

static void SetErrorResponse(httplib::Response& response,
                             int status,
                             const std::string& requestId,
                             std::string_view code,
                             std::string_view message)
{
    SetJsonResponse(response, status, {
        {"request_id", requestId},
        {"error", {
            {"code", code},
            {"message", message},
        }},
    });
}

static uint64_t ParseDocumentId(const std::string& value)
{
    errno = 0;
    char* end = nullptr;
    const unsigned long long parsed = std::strtoull(value.c_str(), &end, 10);
    if (value.empty() || !end || *end != '\0' || errno == ERANGE)
        throw ApiError(400, "invalid_document_id", "document ID must be an unsigned integer");
    return static_cast<uint64_t>(parsed);
}

static void ConfigureServer(httplib::Server& server,
                            SearchService& service,
                            const std::string& webPath)
{
    server.set_payload_max_length(MAX_MEMORY_REQUEST_BYTES);
    server.set_default_headers({{"Cache-Control", "no-store"}});
    server.Get("/", [](const httplib::Request&, httplib::Response& response) {
        response.set_redirect("/ui/");
    });
    std::error_code webError;
    const auto webRoot = std::filesystem::canonical(std::filesystem::u8path(webPath), webError);
    if (webError || !std::filesystem::is_directory(webRoot))
        throw std::runtime_error("failed to mount web UI directory: " + webPath);
    server.Get("/ui", [](const auto&, auto& response) { response.set_redirect("/ui/"); });
    // cpp-httplib joins URL slashes to native paths, which breaks Windows \\?\ paths.
    server.Get(R"(/ui/(.*))", [webRoot](const httplib::Request& request, httplib::Response& response) {
        const auto relative = std::filesystem::u8path(request.matches[1].str());
        std::error_code error;
        const auto file = std::filesystem::canonical(webRoot / (relative.empty() ? "index.html" : relative), error);
        if (error || !IsWithin(webRoot, file) || !std::filesystem::is_regular_file(file, error)) {
            SetErrorResponse(response, 404, MakeRequestId(), "not_found", "UI asset not found");
            return;
        }
        std::ifstream input(file, std::ios::binary);
        if (!input) { SetErrorResponse(response, 404, MakeRequestId(), "not_found", "UI asset not found"); return; }
        std::string content((std::istreambuf_iterator<char>(input)), std::istreambuf_iterator<char>());
        static const std::map<std::string, std::string> types{
            {".html", "text/html; charset=utf-8"}, {".js", "text/javascript; charset=utf-8"},
            {".css", "text/css; charset=utf-8"}, {".json", "application/json"},
            {".svg", "image/svg+xml"}, {".png", "image/png"}, {".jpg", "image/jpeg"},
            {".jpeg", "image/jpeg"}, {".ico", "image/x-icon"}, {".wasm", "application/wasm"},
            {".woff", "font/woff"}, {".woff2", "font/woff2"}};
        const auto type = types.find(file.extension().string());
        response.set_content(std::move(content), type == types.end() ? "application/octet-stream" : type->second);
    });

    server.Get("/v1/health/live", [](const httplib::Request&, httplib::Response& response) {
        SetJsonResponse(response, 200, {{"status", "alive"}});
    });

    server.Get(R"(/v1/memory/attachments/([0-9a-f]{32})/(part-[0-9]{2}\.pdf))",
        [&service](const httplib::Request& request, httplib::Response& response) {
            try {
                const auto file = service.MemoryAttachment(request.matches[1].str(), request.matches[2].str());
                std::error_code error;
                const auto size = std::filesystem::file_size(file, error);
                if (error || size > 64 * 1024 * 1024)
                    throw ApiError(404, "not_found", "PDF attachment not found");
                std::ifstream input(file, std::ios::binary);
                if (!input) throw ApiError(404, "not_found", "PDF attachment not found");
                std::string content(static_cast<size_t>(size), '\0');
                if (!input.read(content.data(), static_cast<std::streamsize>(size))
                    || content.find("%PDF-") >= 1024)
                    throw ApiError(404, "not_found", "PDF attachment not found");
                response.set_header("X-Content-Type-Options", "nosniff");
                response.set_header("Cache-Control", "no-store");
                response.set_content(std::move(content), "application/pdf");
            } catch (const ApiError& error) {
                SetErrorResponse(response, error.Status, MakeRequestId(), error.Code, error.what());
            }
        });

    server.Get("/v1/health/ready", [&service](const httplib::Request&, httplib::Response& response) {
        SetJsonResponse(response, 200, service.ReadyStatus());
    });

    server.Post("/v1/search", [&service](const httplib::Request& request,
                                         httplib::Response& response) {
        const std::string requestId = MakeRequestId();
        try {
            SetJsonResponse(response, 200, service.SearchJson(json::parse(request.body)));
        } catch (const json::parse_error&) {
            SetErrorResponse(response, 400, requestId, "invalid_json", "request body is not valid JSON");
        } catch (const ApiError& error) {
            SetErrorResponse(response, error.Status, requestId, error.Code, error.what());
        } catch (const std::exception& error) {
            std::cerr << "request " << requestId << " failed: " << error.what() << '\n';
            SetErrorResponse(response, 500, requestId, "internal_error", "search failed");
        }
    });

    server.Get(R"(/v1/documents/([0-9]+))", [&service](const httplib::Request& request,
                                                       httplib::Response& response) {
        const std::string requestId = MakeRequestId();
        try {
            const json document = service.GetDocument(ParseDocumentId(request.matches[1].str()),
                                                       request.get_param_value("source"));
            if (request.has_param("raw") && request.get_param_value("raw") == "1"
                && (document.at("kind") == "file" || document.at("kind") == "memory")) {
                response.status = 200;
                response.set_content(document.at("content").get<std::string>(),
                                     "text/plain; charset=utf-8");
            } else {
                SetJsonResponse(response, 200, document);
            }
        } catch (const ApiError& error) {
            SetErrorResponse(response, error.Status, requestId, error.Code, error.what());
        } catch (const std::exception& error) {
            std::cerr << "request " << requestId << " failed: " << error.what() << '\n';
            SetErrorResponse(response, 500, requestId, "internal_error", "document retrieval failed");
        }
    });

    server.set_error_handler([](const httplib::Request&, httplib::Response& response) {
        if (response.status == 404) {
            SetErrorResponse(response, 404, MakeRequestId(), "not_found", "endpoint not found");
        } else if (response.status == 405) {
            SetErrorResponse(response, 405, MakeRequestId(), "method_not_allowed", "method not allowed");
        }
    });
}

static void ConfigureAccess(httplib::Server& server, const Options& options)
{
    server.set_pre_routing_handler([token = options.Token](const httplib::Request& request,
                                                          httplib::Response& response) {
        using Result = httplib::Server::HandlerResponse;
        if (request.path != "/memmcp" && request.get_header_value_u64("Content-Length") > MAX_REQUEST_BYTES) {
            SetJsonResponse(response, 413, {{"error", "request body is too large"}});
            return Result::Handled;
        }
        const auto origin = request.get_header_value("Origin");
        if (!origin.empty() && origin != "http://" + request.get_header_value("Host")
            && origin != "https://" + request.get_header_value("Host")) {
            SetJsonResponse(response, 403, {{"error", "origin is not allowed"}});
            return Result::Handled;
        }
        if (token.empty()) return Result::Unhandled;
        if (request.path == "/" && request.has_param("token") && request.get_param_value("token") == token) {
            response.set_header("Set-Cookie", "shennong_token_" + token.substr(0, 16) + "=" + token + "; HttpOnly; SameSite=Lax; Path=/");
            response.set_header("Referrer-Policy", "no-referrer");
            response.set_redirect("/ui/");
            return Result::Handled;
        }
        bool authorized = request.get_header_value("Authorization") == "Bearer " + token;
        const auto cookies = request.get_header_value("Cookie");
        for (size_t start = 0; start < cookies.size();) {
            const auto end = cookies.find(';', start);
            auto cookie = cookies.substr(start, end == std::string::npos ? std::string::npos : end - start);
            const auto first = cookie.find_first_not_of(' ');
            if (first != std::string::npos && cookie.substr(first) == "shennong_token_" + token.substr(0, 16) + "=" + token) authorized = true;
            if (end == std::string::npos) break;
            start = end + 1;
        }
        if (authorized) return Result::Unhandled;
        response.set_header("WWW-Authenticate", "Bearer");
        SetJsonResponse(response, 401, {{"error", "authentication required"}});
        return Result::Handled;
    });
    server.set_exception_handler([](const auto&, auto& response, std::exception_ptr) {
        SetJsonResponse(response, 500, {{"error", "request processing failed"}});
    });
}

static void PublishServiceFile(const Options& options, int port)
{
    if (options.ServiceFile.empty()) return;
    const auto path = std::filesystem::u8path(options.ServiceFile);
    auto temporary = path;
    temporary += ".tmp";
    const json value{{"version", 1}, {"url", "http://" + options.ListenAddress + ":" + std::to_string(port)},
                     {"index_path", options.IndexPath}, {"token", options.Token},
#ifdef _WIN32
                     {"pid", GetCurrentProcessId()}
#else
                     {"pid", getpid()}
#endif
    };
    {
        std::ofstream output(temporary, std::ios::binary | std::ios::trunc);
        if (!output || !(output << value.dump() << '\n') || !output.flush())
            throw std::runtime_error("cannot write service discovery file");
    }
    std::filesystem::permissions(temporary, std::filesystem::perms::owner_read | std::filesystem::perms::owner_write,
                               std::filesystem::perm_options::replace);
#ifdef _WIN32
    if (!MoveFileExW(temporary.c_str(), path.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
        throw std::runtime_error("cannot publish service discovery file");
#else
    std::filesystem::rename(temporary, path);
#endif
}

} // namespace

static int Run(int argc, char** argv)
{
    try {
#ifdef _WIN32
        SocketRuntime socketRuntime;
#endif
        Options options = ParseArguments(argc, argv);
        const auto indexPath = std::filesystem::weakly_canonical(std::filesystem::absolute(std::filesystem::u8path(options.IndexPath)));
        std::filesystem::create_directories(indexPath.parent_path());
        options.IndexPath = PathText(indexPath);
        if (!options.ServiceFile.empty() && options.Token.empty())
            throw std::runtime_error("--service-file requires --token");
        if (!options.ServiceFile.empty() && options.ListenAddress != "127.0.0.1")
            throw std::runtime_error("managed service discovery requires --listen 127.0.0.1");

        std::cout << "ShenNong HTTP service starting\n"
                  << "Index: " << options.IndexPath << '\n'
                  << "Listen: " << options.ListenAddress << ':' << options.Port << '\n';

        SearchService service(options.IndexPath,
                      options.WikiDataPath,
                      options.BgeHost,
                      options.BgePort);
        httplib::Server server;
        ConfigureServer(server, service, options.WebPath);
        ConfigureAccess(server, options);
        moonshot::service::McpEndpoint searchMcp(server, "/mcp", moonshot::service::SearchTools(),
            [&service](const std::string& name, json args) -> json {
                if (name == "index_info") return service.ReadyStatus();
                if (name == "read_document") return service.GetDocument(ParseDocumentId(args.at("document_id").get<std::string>()), args.value("source", ""));
                if (!args.contains("mode")) args["mode"] = "text";
                return service.SearchJson(args);
            });
        moonshot::service::McpEndpoint memoryMcp(server, "/memmcp", moonshot::service::MemoryTools(),
            [&service](const std::string& name, const json& args) { return service.Memory(name, args); });

        const int port = options.Port == 0 ? server.bind_to_any_port(options.ListenAddress)
            : server.bind_to_port(options.ListenAddress, options.Port) ? options.Port : -1;
        if (port <= 0) throw std::runtime_error("failed to bind HTTP server");
        PublishServiceFile(options, port);

        std::cout << "Search UI: http://localhost:" << port << "/ui/\n"
                  << "Ready: http://localhost:" << port << "/v1/health/ready\n";
        std::cout.flush();
        bool listened;
        if (options.ExitOnStdinClose) {
            auto listening = std::async(std::launch::async, [&server] { return server.listen_after_bind(); });
            while (std::cin.get() != std::char_traits<char>::eof()) {}
            server.stop();
            listened = listening.get();
        } else {
            listened = server.listen_after_bind();
        }
        if (!listened)
            throw std::runtime_error("failed to bind HTTP server");
    } catch (const std::exception& error) {
        std::cerr << "shennong: " << error.what() << '\n';
        return 1;
    }
    return 0;
}

#ifdef _WIN32
int wmain(int argc, wchar_t** argv)
{
    std::vector<std::string> arguments;
    for (int i = 0; i < argc; ++i) arguments.push_back(PathText(std::filesystem::path(argv[i])));
    std::vector<char*> pointers;
    for (auto& argument : arguments) pointers.push_back(argument.data());
    return Run(argc, pointers.data());
}
#else
int main(int argc, char** argv) { return Run(argc, argv); }
#endif