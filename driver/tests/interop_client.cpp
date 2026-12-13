// Interop client for crates/unlink-server/tests/cpp_interop.rs: the real C++ LinkClient talks
// to the real Rust listener. UNLINK_LINK_DIR (set by the Rust test) points at the token file.
#include <windows.h>

#include <chrono>
#include <cstdio>

#include "link/link_client.h"

using namespace ulnk::link;

template <class F>
static bool wait_for(F&& pred, int ms) {
    for (int waited = 0; waited < ms; waited += 5) {
        if (pred()) return true;
        Sleep(5);
    }
    return pred();
}

int main() {
    LinkClient client;
    client.start();
    if (!wait_for([&] { return client.connected(); }, 8000)) {
        std::fputs("interop client: never connected\n", stderr);
        return 2;
    }

    StreamConfigMsg config;
    config.width = 64;
    config.height = 32;
    config.fps_milli = 72000;
    config.bitrate_kbps = 1000;
    client.send_config(config);

    const uint8_t data[3] = {1, 2, 3};
    FrameMsg frame;
    frame.id = 3;
    frame.keyframe = true;
    frame.render_pose.valid = true;
    frame.render_pose.pose.position[1] = 1.0f;
    frame.render_pose.pose.time_ns = 5;
    frame.data = data;
    frame.size = 3;
    client.send_frame(frame);

    HapticMsg haptic;
    haptic.device = 1;
    haptic.duration_s = 0.25f;
    haptic.frequency_hz = 160.0f;
    haptic.amplitude = 0.5f;
    client.send_haptic(haptic);

    if (!wait_for([&] { return client.snapshot().have_tracking; }, 8000)) {
        std::fputs("interop client: no tracking\n", stderr);
        return 3;
    }
    const auto snap = client.snapshot();
    if (snap.tracking.sequence != 1 || snap.tracking.age_ns != 1 || !snap.tracking.head.valid ||
        snap.tracking.head.pose.position[1] != 1.0f || snap.tracking.head.pose.time_ns != 5) {
        std::fputs("interop client: tracking content differs\n", stderr);
        return 4;
    }
    if (!wait_for([&] { return client.state() == LinkState::Streaming; }, 8000)) {
        std::fputs("interop client: no streaming status\n", stderr);
        return 5;
    }
    if (!wait_for([&] { return client.take_keyframe_request(); }, 8000)) {
        std::fputs("interop client: no keyframe request\n", stderr);
        return 6;
    }
    std::puts("interop client: ok");
    return 0;
}
