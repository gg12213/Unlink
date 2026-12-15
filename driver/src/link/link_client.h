#pragma once
// Client side of the driver link (docs/driver-link.md): finds the server's per-user token
// file, connects over loopback, keeps the latest Tracking snapshot and the server state, and
// sends frames, stream config and haptics. All socket work happens on one background thread;
// callers never block on the network. Not verified against a real server yet.
#include <atomic>
#include <cstdint>
#include <mutex>
#include <thread>
#include <vector>

#include "link/link_codec.h"

namespace ulnk::link {

struct LinkTarget {
    uint16_t port = 0;
    uint8_t token[kTokenLen]{};
};

struct LinkSnapshot {
    bool have_tracking = false;
    TrackingMsg tracking;
    uint64_t received_ns = 0;  // local steady clock when `tracking` arrived
    uint32_t floor_revision = 0;  // increments each time the server reports the floor; 0 = never
    float floor_y = 0;            // floor height in the headset's tracking space (metres)
    uint32_t latency_revision = 0;  // increments each time the server reports picture latency
    LatencyMsg latency;             // the server's latest summary (microseconds)
};

class LinkClient {
public:
    LinkClient() = default;
    ~LinkClient() { stop(); }
    LinkClient(const LinkClient&) = delete;
    LinkClient& operator=(const LinkClient&) = delete;

    void start();
    void stop();

    bool connected() const { return connected_.load(); }
    LinkState state() const { return LinkState(state_.load()); }

    // Latest tracking on the current connection. Stale state is never replayed: a reconnect
    // clears it and only newer sequence numbers are accepted.
    LinkSnapshot snapshot() const;

    // True once after the server asked for a keyframe.
    bool take_keyframe_request() { return keyframe_requested_.exchange(false); }

    // Non-blocking. Returns false (and drops) when not connected or the queue is full, so a
    // slow or absent server can never stall the compositor.
    bool send_config(const StreamConfigMsg& config);
    bool send_frame(const FrameMsg& frame);
    bool send_haptic(const HapticMsg& haptic);

    uint64_t dropped() const { return dropped_.load(); }

private:
    void run();
    bool serve(uintptr_t sock, const LinkTarget& target);
    bool enqueue(std::vector<uint8_t> bytes, bool droppable);

    std::thread thread_;
    std::atomic<bool> stop_{false};
    std::atomic<bool> connected_{false};
    std::atomic<uint16_t> state_{uint16_t(LinkState::Disconnected)};
    std::atomic<bool> keyframe_requested_{false};
    std::atomic<uint64_t> dropped_{0};

    mutable std::mutex mutex_;
    LinkSnapshot snapshot_;
    bool have_sequence_ = false;
    uint32_t last_sequence_ = 0;
    std::vector<std::vector<uint8_t>> outbox_;
    std::vector<uint8_t> last_config_;  // resent after every reconnect
};

// Pure helper, exposed for tests: parses the token file's `port=` and `token=` lines.
bool parse_target(const char* text, size_t len, LinkTarget& out);

// True when a server has advertised itself (its token file exists and parses). The driver uses
// this to stay idle, and not hijack SteamVR, when no Unlink server is running.
bool server_advertised();

}  // namespace ulnk::link
