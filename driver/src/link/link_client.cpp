#include "link/link_client.h"

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <string>

namespace ulnk::link {

namespace {
constexpr size_t kMaxOutbox = 64;  // queued messages; frames beyond this are dropped

uint64_t now_ns() {
    return uint64_t(std::chrono::duration_cast<std::chrono::nanoseconds>(
                        std::chrono::steady_clock::now().time_since_epoch())
                        .count());
}

int hexval(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

std::string link_file_path() {
    char buf[MAX_PATH * 2]{};
    DWORD n = GetEnvironmentVariableA("UNLINK_LINK_DIR", buf, DWORD(sizeof(buf)));
    std::string dir;
    if (n > 0 && n < sizeof(buf)) {
        dir.assign(buf, n);
    } else {
        n = GetEnvironmentVariableA("LOCALAPPDATA", buf, DWORD(sizeof(buf)));
        if (n == 0 || n >= sizeof(buf)) return {};
        dir.assign(buf, n);
        dir += "\\Unlink";
    }
    return dir + "\\driver-link.token";
}

bool read_file(const std::string& path, std::string& out) {
    FILE* f = nullptr;
    if (fopen_s(&f, path.c_str(), "rb") != 0 || !f) return false;
    char buf[256];
    const size_t n = std::fread(buf, 1, sizeof(buf), f);
    std::fclose(f);
    out.assign(buf, n);
    return n > 0;
}

// Sends everything or fails. The socket is blocking with a send timeout.
bool send_all(SOCKET s, const uint8_t* p, size_t n) {
    while (n) {
        const int w = send(s, reinterpret_cast<const char*>(p), int(n > 65536 ? 65536 : n), 0);
        if (w <= 0) return false;
        p += w;
        n -= size_t(w);
    }
    return true;
}
}  // namespace

bool parse_target(const char* text, size_t len, LinkTarget& out) {
    bool have_port = false, have_token = false;
    size_t i = 0;
    while (i < len) {
        size_t e = i;
        while (e < len && text[e] != '\n' && text[e] != '\r') ++e;
        const std::string line(text + i, e - i);
        i = e + 1;
        if (line.rfind("port=", 0) == 0) {
            const std::string v = line.substr(5);
            if (v.empty() || v.size() > 5) return false;
            unsigned long port = 0;
            for (char c : v) {
                if (c < '0' || c > '9') return false;
                port = port * 10 + unsigned(c - '0');
            }
            if (port == 0 || port > 65535) return false;
            out.port = uint16_t(port);
            have_port = true;
        } else if (line.rfind("token=", 0) == 0) {
            const std::string v = line.substr(6);
            if (v.size() != kTokenLen * 2) return false;
            for (size_t k = 0; k < kTokenLen; ++k) {
                const int hi = hexval(v[2 * k]), lo = hexval(v[2 * k + 1]);
                if (hi < 0 || lo < 0) return false;
                out.token[k] = uint8_t(hi * 16 + lo);
            }
            have_token = true;
        }
    }
    return have_port && have_token;
}

void LinkClient::start() {
    if (thread_.joinable()) return;
    stop_ = false;
    thread_ = std::thread(&LinkClient::run, this);
}

void LinkClient::stop() {
    stop_ = true;
    if (thread_.joinable()) thread_.join();
}

LinkSnapshot LinkClient::snapshot() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return snapshot_;
}

bool LinkClient::enqueue(std::vector<uint8_t> bytes, bool droppable) {
    if (!connected_.load()) {
        ++dropped_;
        return false;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    if (droppable && outbox_.size() >= kMaxOutbox) {
        ++dropped_;
        return false;
    }
    outbox_.push_back(std::move(bytes));
    return true;
}

bool LinkClient::send_config(const StreamConfigMsg& config) {
    auto bytes = encode_stream_config(config);
    {
        std::lock_guard<std::mutex> lock(mutex_);
        last_config_ = bytes;  // replayed on reconnect, even if not connected now
    }
    return enqueue(std::move(bytes), false);
}

bool LinkClient::send_frame(const FrameMsg& frame) { return enqueue(encode_frame(frame), true); }
bool LinkClient::send_haptic(const HapticMsg& haptic) { return enqueue(encode_haptic(haptic), true); }

void LinkClient::run() {
    WSADATA wsa{};
    if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) return;
    unsigned backoff_ms = 250;
    while (!stop_.load()) {
        bool served = false;
        const std::string path = link_file_path();
        std::string text;
        LinkTarget target;
        if (!path.empty() && read_file(path, text) && parse_target(text.data(), text.size(), target)) {
            SOCKET s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
            if (s != INVALID_SOCKET) {
                sockaddr_in addr{};
                addr.sin_family = AF_INET;
                addr.sin_port = htons(target.port);
                addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                const DWORD timeout_ms = 2000;
                setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, reinterpret_cast<const char*>(&timeout_ms),
                           sizeof(timeout_ms));
                const DWORD poll_ms = 5;  // reads poll so the loop also drains the outbox
                setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&poll_ms),
                           sizeof(poll_ms));
                const BOOL nodelay = TRUE;
                setsockopt(s, IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char*>(&nodelay),
                           sizeof(nodelay));
                if (connect(s, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) == 0) {
                    served = serve(uintptr_t(s), target);
                }
                closesocket(s);
            }
        }
        connected_ = false;
        state_ = uint16_t(LinkState::Disconnected);
        {
            std::lock_guard<std::mutex> lock(mutex_);
            snapshot_ = LinkSnapshot{};
            have_sequence_ = false;
            outbox_.clear();
        }
        backoff_ms = served ? 250 : (backoff_ms < 4000 ? backoff_ms * 2 : 4000);
        for (unsigned waited = 0; waited < backoff_ms && !stop_.load(); waited += 50) Sleep(50);
    }
    WSACleanup();
}

}  // namespace ulnk::link

namespace ulnk::link {

// Runs one connection to completion. Returns true if the server accepted us (Welcome).
bool LinkClient::serve(uintptr_t sock, const LinkTarget& target) {
    const SOCKET s = SOCKET(sock);
    if (!send_all(s, encode_hello(target.token, GetCurrentProcessId()).data(), 8 + 28)) return false;

    Decoder decoder;
    bool welcomed = false;
    uint8_t buf[4096];
    while (!stop_.load()) {
        const int n = recv(s, reinterpret_cast<char*>(buf), int(sizeof(buf)), 0);
        if (n == 0) break;  // server closed
        if (n < 0) {
            const int err = WSAGetLastError();
            if (err != WSAETIMEDOUT && err != WSAEWOULDBLOCK) break;
        } else {
            decoder.push(buf, size_t(n));
        }
        Message m;
        while (decoder.next(m)) {
            if (!welcomed) {
                if (m.kind != Kind::Welcome || m.welcome.version != kVersion) return false;
                welcomed = true;
                state_ = uint16_t(LinkState::Idle);
                std::vector<uint8_t> config;
                {
                    std::lock_guard<std::mutex> lock(mutex_);
                    config = last_config_;
                    if (!config.empty()) outbox_.push_back(std::move(config));
                }
                connected_ = true;
                continue;
            }
            switch (m.kind) {
            case Kind::Tracking: {
                std::lock_guard<std::mutex> lock(mutex_);
                // Sequence numbers restart per connection; anything not newer is stale.
                if (have_sequence_ && int32_t(m.tracking.sequence - last_sequence_) <= 0) break;
                have_sequence_ = true;
                last_sequence_ = m.tracking.sequence;
                snapshot_.have_tracking = true;
                snapshot_.tracking = m.tracking;
                snapshot_.received_ns = now_ns();
                break;
            }
            case Kind::Status:
                state_ = uint16_t(m.status);
                break;
            case Kind::KeyframeRequest:
                keyframe_requested_ = true;
                break;
            case Kind::Floor: {
                std::lock_guard<std::mutex> lock(mutex_);
                snapshot_.floor_y = m.floor_y;
                snapshot_.floor_revision += 1;
                break;
            }
            case Kind::Latency: {
                std::lock_guard<std::mutex> lock(mutex_);
                snapshot_.latency = m.latency;
                snapshot_.latency_revision += 1;
                break;
            }
            case Kind::Bye:
                return welcomed;
            default:
                return welcomed;  // Welcome twice or Reject after Welcome: protocol error
            }
        }
        if (decoder.failed()) return welcomed;

        std::vector<std::vector<uint8_t>> pending;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            pending.swap(outbox_);
        }
        for (const auto& bytes : pending)
            if (!send_all(s, bytes.data(), bytes.size())) return welcomed;
    }
    if (welcomed) send_all(s, encode_bye().data(), 8);
    return welcomed;
}

}  // namespace ulnk::link

namespace ulnk::link {
bool server_advertised() {
    const std::string path = link_file_path();
    std::string text;
    LinkTarget target;
    return !path.empty() && read_file(path, text) && parse_target(text.data(), text.size(), target);
}
}  // namespace ulnk::link
