#pragma once
// Driver link codec: the C++ side of docs/driver-link.md. Pure and I/O free (no sockets,
// clocks or logging) so it can be tested without SteamVR. Little-endian on the wire.
//
// Verification status: checked against the golden vectors in docs/driver-link.md by
// tests/codec_test.cpp. Never run against a real server and headset.
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <optional>
#include <vector>

namespace ulnk::link {

constexpr uint16_t kVersion = 1;
constexpr uint32_t kMaxBody = 8u * 1024u * 1024u;
constexpr size_t kTokenLen = 16;

enum class Type : uint16_t {
    Hello = 0x0001,
    Welcome = 0x0002,
    Reject = 0x0003,
    StreamConfig = 0x0010,
    Frame = 0x0011,
    Haptic = 0x0012,
    Tracking = 0x0020,
    Status = 0x0021,
    KeyframeRequest = 0x0022,
    Floor = 0x0023,
    Latency = 0x0024,
    Bye = 0x0030,
};

enum class LinkState : uint16_t { Idle = 0, Starting = 1, Streaming = 2, Disconnected = 3 };
enum class RejectReason : uint16_t { BadToken = 1, BadVersion = 2, Busy = 3 };

struct Pose {
    float orientation[4]{0, 0, 0, 1};  // x y z w
    float position[3]{0, 0, 0};
    int64_t time_ns = 0;  // headset clock
};

struct HeadEntry {
    bool valid = false;
    Pose pose;
};

struct ControllerEntry {
    bool pose_valid = false;
    bool input_valid = false;
    Pose pose;
    uint32_t pressed = 0;
    uint32_t touched = 0;
    float trigger = 0, grip = 0, stick_x = 0, stick_y = 0;
    // As the headset reports them, in its tracking space; only from a server that sends them.
    bool velocity_valid = false;
    float angular[3]{}, linear[3]{};
};

struct TrackingMsg {
    uint32_t sequence = 0;
    int64_t age_ns = 0;
    HeadEntry head;
    ControllerEntry left, right;
};

struct WelcomeMsg {
    uint16_t version = 0;
    uint64_t session = 0;
};

struct StreamConfigMsg {
    uint32_t width = 0, height = 0, fps_milli = 0, bitrate_kbps = 0;
    uint16_t codec = 1;  // 1 = HEVC
};

struct HapticMsg {
    uint8_t device = 0;  // 0 left, 1 right
    float duration_s = 0, frequency_hz = 0, amplitude = 0;
};

// Where the driver spent its time on one picture, in microseconds. Only durations cross the
// link: the driver and the server do not share a clock.
struct FrameTimingMsg {
    uint32_t copy_us = 0;    // compositor texture -> driver texture
    uint32_t wait_us = 0;    // copy finished -> encode started
    uint32_t encode_us = 0;  // the encoder
    uint32_t age_us = 0;     // compositor handed the picture over -> about to send
};

// Recent picture latency measured by the server (microseconds), for the performance panel.
struct LatencyMsg {
    uint32_t samples = 0;
    uint32_t total_p50_us = 0, total_p95_us = 0;
    uint32_t encode_p50_us = 0, encode_p95_us = 0;
    uint32_t server_p50_us = 0, server_p95_us = 0;
};

struct FrameMsg {
    uint64_t id = 0;
    bool keyframe = false;
    HeadEntry render_pose;
    bool has_timing = false;
    FrameTimingMsg timing;
    const uint8_t* data = nullptr;  // encode only: not owned
    uint32_t size = 0;
};

// ---- encoding --------------------------------------------------------------------------

namespace detail {
inline void put(std::vector<uint8_t>& b, const void* p, size_t n) {
    const auto* s = static_cast<const uint8_t*>(p);
    b.insert(b.end(), s, s + n);
}
inline void u16(std::vector<uint8_t>& b, uint16_t v) {
    b.push_back(uint8_t(v));
    b.push_back(uint8_t(v >> 8));
}
inline void u32(std::vector<uint8_t>& b, uint32_t v) {
    for (int i = 0; i < 4; ++i) b.push_back(uint8_t(v >> (8 * i)));
}
inline void u64(std::vector<uint8_t>& b, uint64_t v) {
    for (int i = 0; i < 8; ++i) b.push_back(uint8_t(v >> (8 * i)));
}
inline void f32(std::vector<uint8_t>& b, float v) {
    uint32_t bits;
    std::memcpy(&bits, &v, 4);
    u32(b, bits);
}
inline void pose(std::vector<uint8_t>& b, const Pose& p) {
    for (float v : p.orientation) f32(b, v);
    for (float v : p.position) f32(b, v);
    u64(b, uint64_t(p.time_ns));
}
inline void head(std::vector<uint8_t>& b, const HeadEntry& h) {
    u32(b, h.valid ? 1u : 0u);
    pose(b, h.valid ? h.pose : Pose{{0, 0, 0, 0}, {0, 0, 0}, 0});  // never leak a stale pose
}
inline std::vector<uint8_t> start(Type t, size_t body_hint) {
    std::vector<uint8_t> b;
    b.reserve(8 + body_hint);
    u32(b, 0);  // length, patched by finish
    u16(b, uint16_t(t));
    u16(b, 0);
    return b;
}
inline std::vector<uint8_t> finish(std::vector<uint8_t> b) {
    const uint32_t len = uint32_t(b.size() - 4);
    for (int i = 0; i < 4; ++i) b[size_t(i)] = uint8_t(len >> (8 * i));
    return b;
}
}  // namespace detail

inline std::vector<uint8_t> encode_hello(const uint8_t token[kTokenLen], uint32_t pid) {
    auto b = detail::start(Type::Hello, 28);
    detail::put(b, "ULNK", 4);
    detail::u16(b, kVersion);
    detail::u16(b, 0);
    detail::put(b, token, kTokenLen);
    detail::u32(b, pid);
    return detail::finish(std::move(b));
}

inline std::vector<uint8_t> encode_stream_config(const StreamConfigMsg& c) {
    auto b = detail::start(Type::StreamConfig, 20);
    detail::u32(b, c.width);
    detail::u32(b, c.height);
    detail::u32(b, c.fps_milli);
    detail::u32(b, c.bitrate_kbps);
    detail::u16(b, c.codec);
    detail::u16(b, 0);
    return detail::finish(std::move(b));
}

inline std::vector<uint8_t> encode_frame(const FrameMsg& f) {
    auto b = detail::start(Type::Frame, 76 + f.size);
    detail::u64(b, f.id);
    detail::u32(b, (f.keyframe ? 1u : 0u) | (f.has_timing ? 2u : 0u));
    detail::head(b, f.render_pose);
    if (f.has_timing) {
        detail::u32(b, f.timing.copy_us);
        detail::u32(b, f.timing.wait_us);
        detail::u32(b, f.timing.encode_us);
        detail::u32(b, f.timing.age_us);
    }
    detail::u32(b, f.size);
    if (f.size) detail::put(b, f.data, f.size);
    return detail::finish(std::move(b));
}

inline std::vector<uint8_t> encode_haptic(const HapticMsg& h) {
    auto b = detail::start(Type::Haptic, 16);
    b.push_back(h.device);
    b.push_back(0);
    b.push_back(0);
    b.push_back(0);
    detail::f32(b, h.duration_s);
    detail::f32(b, h.frequency_hz);
    detail::f32(b, h.amplitude);
    return detail::finish(std::move(b));
}

inline std::vector<uint8_t> encode_bye() { return detail::finish(detail::start(Type::Bye, 0)); }

// Server-side encoders, used by tests to prove decode/encode symmetry and by nothing else.
inline std::vector<uint8_t> encode_welcome(const WelcomeMsg& w) {
    auto b = detail::start(Type::Welcome, 12);
    detail::u16(b, w.version);
    detail::u16(b, 0);
    detail::u64(b, w.session);
    return detail::finish(std::move(b));
}
inline std::vector<uint8_t> encode_status(LinkState s) {
    auto b = detail::start(Type::Status, 4);
    detail::u16(b, uint16_t(s));
    detail::u16(b, 0);
    return detail::finish(std::move(b));
}
inline std::vector<uint8_t> encode_latency(const LatencyMsg& l) {
    auto b = detail::start(Type::Latency, 28);
    for (uint32_t v : {l.samples, l.total_p50_us, l.total_p95_us, l.encode_p50_us, l.encode_p95_us,
                       l.server_p50_us, l.server_p95_us})
        detail::u32(b, v);
    return detail::finish(std::move(b));
}
inline std::vector<uint8_t> encode_keyframe_request() {
    return detail::finish(detail::start(Type::KeyframeRequest, 0));
}

// ---- decoding --------------------------------------------------------------------------

// What the driver can receive.
enum class Kind { Welcome, Reject, Tracking, Status, KeyframeRequest, Floor, Latency, Bye };

struct Message {
    Kind kind = Kind::Bye;
    WelcomeMsg welcome;
    RejectReason reject = RejectReason::Busy;
    TrackingMsg tracking;
    LinkState status = LinkState::Idle;
    float floor_y = 0;  // Kind::Floor: floor height in the headset's tracking space, metres
    LatencyMsg latency;  // Kind::Latency
};

// Incremental decoder. `push` bytes, then call `next` until it returns false. After `failed()`
// the stream cannot be trusted and the connection must be closed.
class Decoder {
public:
    void push(const uint8_t* data, size_t n) { buf_.insert(buf_.end(), data, data + n); }
    bool failed() const { return failed_; }

    bool next(Message& out) {
        if (failed_ || buf_.size() < 4) return false;
        const uint32_t len = rd32(buf_.data());
        if (len < 4 || len > kMaxBody + 4) return fail();
        if (buf_.size() < size_t(4) + len) return false;
        const uint8_t* p = buf_.data() + 4;
        const uint16_t type = rd16(p);
        const uint16_t reserved = rd16(p + 2);
        const uint8_t* body = p + 4;
        const size_t n = len - 4;
        bool ok = reserved == 0 && parse(type, body, n, out);
        buf_.erase(buf_.begin(), buf_.begin() + std::ptrdiff_t(4 + len));
        return ok ? true : fail();
    }

private:
    std::vector<uint8_t> buf_;
    bool failed_ = false;

    bool fail() {
        failed_ = true;
        buf_.clear();
        return false;
    }
    static uint16_t rd16(const uint8_t* p) { return uint16_t(p[0] | (p[1] << 8)); }
    static uint32_t rd32(const uint8_t* p) {
        return uint32_t(p[0]) | (uint32_t(p[1]) << 8) | (uint32_t(p[2]) << 16) | (uint32_t(p[3]) << 24);
    }
    static uint64_t rd64(const uint8_t* p) { return uint64_t(rd32(p)) | (uint64_t(rd32(p + 4)) << 32); }
    static bool rdf(const uint8_t* p, float& v) {
        const uint32_t bits = rd32(p);
        std::memcpy(&v, &bits, 4);
        return std::isfinite(v);
    }
    static bool rd_pose(const uint8_t* p, Pose& out) {
        for (int i = 0; i < 4; ++i)
            if (!rdf(p + 4 * i, out.orientation[i])) return false;
        for (int i = 0; i < 3; ++i)
            if (!rdf(p + 16 + 4 * i, out.position[i])) return false;
        out.time_ns = int64_t(rd64(p + 28));
        return true;
    }
    static bool rd_head(const uint8_t* p, HeadEntry& h) {
        const uint32_t flags = rd32(p);
        if (flags & ~1u) return false;
        h.valid = (flags & 1u) != 0;
        return rd_pose(p + 4, h.pose);
    }
    static bool rd_controller(const uint8_t* p, ControllerEntry& c) {
        const uint32_t flags = rd32(p);
        if (flags & ~3u) return false;
        c.pose_valid = (flags & 1u) != 0;
        c.input_valid = (flags & 2u) != 0;
        if (!rd_pose(p + 4, c.pose)) return false;
        c.pressed = rd32(p + 40);
        c.touched = rd32(p + 44);
        return rdf(p + 48, c.trigger) && rdf(p + 52, c.grip) && rdf(p + 56, c.stick_x) &&
               rdf(p + 60, c.stick_y);
    }

    static bool rd_velocity(const uint8_t* p, ControllerEntry& c) {
        const uint32_t flags = rd32(p);
        if (flags & ~1u) return false;
        c.velocity_valid = (flags & 1u) != 0;
        for (int i = 0; i < 3; ++i)
            if (!rdf(p + 4 + 4 * i, c.angular[i]) || !rdf(p + 16 + 4 * i, c.linear[i])) return false;
        return true;
    }

    static bool parse(uint16_t type, const uint8_t* b, size_t n, Message& out) {
        switch (Type(type)) {
        case Type::Welcome:
            if (n != 12 || rd16(b + 2) != 0) return false;
            out.kind = Kind::Welcome;
            out.welcome.version = rd16(b);
            out.welcome.session = rd64(b + 4);
            return true;
        case Type::Reject: {
            if (n != 4 || rd16(b + 2) != 0) return false;
            const uint16_t r = rd16(b);
            if (r < 1 || r > 3) return false;
            out.kind = Kind::Reject;
            out.reject = RejectReason(r);
            return true;
        }
        case Type::Status: {
            if (n != 4 || rd16(b + 2) != 0) return false;
            const uint16_t s = rd16(b);
            if (s > 3) return false;
            out.kind = Kind::Status;
            out.status = LinkState(s);
            return true;
        }
        case Type::KeyframeRequest:
            if (n != 0) return false;
            out.kind = Kind::KeyframeRequest;
            return true;
        case Type::Floor: {
            if (n != 4) return false;
            uint32_t bits = rd32(b);
            float y;
            std::memcpy(&y, &bits, 4);
            if (!std::isfinite(y) || std::fabs(y) > 20.f) return false;
            out.kind = Kind::Floor;
            out.floor_y = y;
            return true;
        }
        case Type::Latency: {
            if (n != 28) return false;
            LatencyMsg& l = out.latency;
            l.samples = rd32(b);
            l.total_p50_us = rd32(b + 4);
            l.total_p95_us = rd32(b + 8);
            l.encode_p50_us = rd32(b + 12);
            l.encode_p95_us = rd32(b + 16);
            l.server_p50_us = rd32(b + 20);
            l.server_p95_us = rd32(b + 24);
            out.kind = Kind::Latency;
            return true;
        }
        case Type::Bye:
            if (n != 0) return false;
            out.kind = Kind::Bye;
            return true;
        case Type::Tracking: {
            if ((n != 184 && n != 240) || rd32(b + 4) != 0) return false;
            out.kind = Kind::Tracking;
            out.tracking = TrackingMsg{};
            TrackingMsg& t = out.tracking;
            if (n == 240 && !(rd_velocity(b + 184, t.left) && rd_velocity(b + 212, t.right))) return false;
            t.sequence = rd32(b);
            t.age_ns = int64_t(rd64(b + 8));
            return rd_head(b + 16, t.head) && rd_controller(b + 56, t.left) &&
                   rd_controller(b + 120, t.right);
        }
        default:
            return false;  // unknown or driver-to-server type
        }
    }
};

}  // namespace ulnk::link
