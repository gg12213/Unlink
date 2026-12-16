// Checks the C++ link codec against the golden vectors in docs/driver-link.md.
#include <cstdio>
#include <cstdlib>
#include <string>

#include "link/link_codec.h"

using namespace ulnk::link;

static int failures = 0;
#define CHECK(cond)                                                          \
    do {                                                                     \
        if (!(cond)) {                                                       \
            std::fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                      \
        }                                                                    \
    } while (0)

static std::string hex(const std::vector<uint8_t>& v) {
    static const char* d = "0123456789abcdef";
    std::string s;
    for (uint8_t b : v) {
        s += d[b >> 4];
        s += d[b & 15];
    }
    return s;
}

static std::vector<uint8_t> unhex(const std::string& s) {
    std::vector<uint8_t> v;
    for (size_t i = 0; i + 1 < s.size(); i += 2) v.push_back(uint8_t(std::stoi(s.substr(i, 2), nullptr, 16)));
    return v;
}

// A Tracking body is only ever produced by the server; the test builds one by hand.
static std::vector<uint8_t> tracking_bytes() {
    auto b = detail::start(Type::Tracking, 184);
    detail::u32(b, 7);
    detail::u32(b, 0);
    detail::u64(b, uint64_t(7'000'000));
    HeadEntry head;
    head.valid = true;
    head.pose.orientation[3] = 1;
    head.pose.position[1] = 1.5f;
    head.pose.time_ns = 123456789;
    detail::head(b, head);
    for (int hand = 0; hand < 2; ++hand) {
        detail::u32(b, 3);
        Pose p;
        p.position[0] = hand ? 0.25f : -0.25f;
        p.time_ns = 99;
        detail::pose(b, p);
        detail::u32(b, hand ? 0x1u : 0x100u);
        detail::u32(b, 0);
        detail::f32(b, 0.5f);
        detail::f32(b, 1.0f);
        detail::f32(b, -0.25f);
        detail::f32(b, 0.75f);
    }
    return detail::finish(std::move(b));
}

int main() {
    {
        // A Tracking message with the optional velocity tail: left present, right absent.
        std::vector<uint8_t> b = detail::start(Type::Tracking, 240);
        detail::u32(b, 7);
        detail::u32(b, 0);
        detail::u64(b, 0);
        detail::head(b, HeadEntry{});
        b.resize(8 + 184, 0);
        detail::u32(b, 1);
        for (float v : {1.f, 2.f, 3.f, 4.f, 5.f, 6.f}) detail::f32(b, v);
        b.resize(8 + 240, 0);
        b = detail::finish(std::move(b));
        Decoder d;
        d.push(b.data(), b.size());
        Message m;
        if (!d.next(m) || m.kind != Kind::Tracking || !m.tracking.left.velocity_valid ||
            m.tracking.right.velocity_valid || m.tracking.left.angular[2] != 3.f || m.tracking.left.linear[0] != 4.f) {
            std::puts("velocity tail failed");
            return 1;
        }
    }
    const uint8_t token[kTokenLen] = {'0', '1', '2', '3', '4', '5', '6', '7',
                                      '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'};
    CHECK(hex(encode_hello(token, 0x0A0B0C0D)) ==
          "2000000001000000554c4e4b01000000303132333435363738396162636465660d0c0b0a");

    {
        FrameMsg f;
        f.id = 1;
        f.keyframe = true;
        const uint8_t data[2] = {0xaa, 0xbb};
        f.data = data;
        f.size = 2;
        CHECK(hex(encode_frame(f)) ==
              "3e000000110000000100000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000002000000aabb");
    }
    {
        // Timing is announced by flag bit 1 and adds four words after the head entry.
        FrameMsg f;
        f.id = 1;
        f.keyframe = true;
        const uint8_t data[2] = {0xaa, 0xbb};
        f.data = data;
        f.size = 2;
        const auto plain = encode_frame(f);
        f.has_timing = true;
        f.timing = {1, 2, 3, 4};
        const auto timed = encode_frame(f);
        CHECK(timed.size() == plain.size() + 16);
        CHECK(timed[16] == 3 && plain[16] == 1);
        CHECK(hex(std::vector<uint8_t>(timed.begin() + 60, timed.begin() + 76)) ==
              "01000000020000000300000004000000");
    }
    CHECK(hex(encode_bye()) == "040000003000" "0000");

    Decoder d;
    Message m;
    d.push(unhex("1000000002000000010000000807060504030201").data(), 20);
    CHECK(d.next(m) && m.kind == Kind::Welcome);
    CHECK(m.welcome.version == 1 && m.welcome.session == 0x0102030405060708ull);

    d.push(unhex("080000002100000002000000").data(), 12);
    CHECK(d.next(m) && m.kind == Kind::Status && m.status == LinkState::Streaming);

    d.push(unhex("0400000022000000").data(), 8);
    CHECK(d.next(m) && m.kind == Kind::KeyframeRequest);
    CHECK(!d.next(m));

    d.push(unhex("08000000230000000000c03f").data(), 12);
    CHECK(d.next(m) && m.kind == Kind::Floor && m.floor_y == 1.5f);
    d.push(unhex("200000002400000001000000020000000300000004000000050000000600000007000000").data(), 36);
    CHECK(d.next(m) && m.kind == Kind::Latency && m.latency.samples == 1 && m.latency.total_p50_us == 2 &&
          m.latency.total_p95_us == 3 && m.latency.encode_p50_us == 4 && m.latency.encode_p95_us == 5 &&
          m.latency.server_p50_us == 6 && m.latency.server_p95_us == 7);
    CHECK(hex(encode_latency(m.latency)) ==
          "200000002400000001000000020000000300000004000000050000000600000007000000");
    {
        Decoder bad;
        bad.push(unhex("08000000230000000000c07f").data(), 12);  // NaN
        CHECK(!bad.next(m) && bad.failed());
    }

    // Byte-at-a-time delivery decodes the same message.
    {
        Decoder slow;
        const auto bytes = tracking_bytes();
        CHECK(bytes.size() == 192);
        for (size_t i = 0; i + 1 < bytes.size(); ++i) {
            slow.push(&bytes[i], 1);
            CHECK(!slow.next(m));
        }
        slow.push(&bytes.back(), 1);
        CHECK(slow.next(m) && m.kind == Kind::Tracking);
        CHECK(m.tracking.sequence == 7 && m.tracking.age_ns == 7'000'000);
        CHECK(m.tracking.head.valid && m.tracking.head.pose.position[1] == 1.5f);
        CHECK(m.tracking.head.pose.time_ns == 123456789);
        CHECK(m.tracking.left.pose_valid && m.tracking.left.input_valid);
        CHECK(m.tracking.left.pressed == 0x100u && m.tracking.right.pressed == 0x1u);
        CHECK(m.tracking.left.trigger == 0.5f && m.tracking.left.stick_y == 0.75f);
    }

    // Malformed input fails the stream and stays failed.
    {
        Decoder bad;
        auto b = tracking_bytes();
        // Head orientation x lives after length, type, sequence, reserved, age and flags.
        const size_t at = 4 + 4 + 4 + 4 + 8 + 4;
        b[at] = 0x00;
        b[at + 1] = 0x00;
        b[at + 2] = 0x80;
        b[at + 3] = 0x7f;  // +infinity
        bad.push(b.data(), b.size());
        const bool ok = bad.next(m);
        CHECK(!ok && bad.failed());
        const uint8_t more[8] = {4, 0, 0, 0, 0x30, 0, 0, 0};
        bad.push(more, 8);
        CHECK(!bad.next(m));
    }
    {
        Decoder bad;
        const uint8_t huge[4] = {0xff, 0xff, 0xff, 0xff};
        bad.push(huge, 4);
        CHECK(!bad.next(m) && bad.failed());
    }
    {
        Decoder bad;  // nonzero reserved field
        const uint8_t b[8] = {4, 0, 0, 0, 0x30, 0, 1, 0};
        bad.push(b, 8);
        CHECK(!bad.next(m) && bad.failed());
    }
    {
        Decoder bad;  // a driver-to-server type is not valid in this direction
        const uint8_t zero[kTokenLen] = {};
        const auto hello = encode_hello(zero, 0);
        bad.push(hello.data(), hello.size());
        CHECK(!bad.next(m) && bad.failed());
    }

    if (failures == 0) std::puts("codec_test: ok");
    return failures == 0 ? 0 : 1;
}
