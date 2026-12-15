#pragma once
// Performance numbers the driver publishes in a named memory mapping for the overlay process
// (driver/overlay) to draw. Plain data, no pointers; both sides are built from this header.
#include <cstdint>

namespace ulnk::stats {

constexpr wchar_t kMappingName[] = L"Local\\UnlinkDriverStats";
constexpr uint32_t kMagic = 0x4b4e4c55;  // "ULNK"
constexpr uint32_t kVersion = 2;
constexpr int kHistory = 90;  // one sample per second, newest last

struct Shared {
    uint32_t magic;
    uint32_t version;
    uint32_t show;      // 1 while the overlay should be visible; the driver toggles it
    uint32_t sequence;  // increments on every update
    uint32_t eye_w, eye_h, fps_target, bitrate_target_kbps;
    uint32_t connected;  // the link to the server is up
    uint32_t reserved;
    float present_fps;  // pictures SteamVR handed over per second
    float sent_fps;     // pictures sent to the server per second
    float mbps;         // video bit rate sent
    float frame_kb;     // mean encoded picture size
    float encode_ms;    // mean encode time
    float pose_age_ms;  // age of the head pose when it reached SteamVR
    // Picture latency from the compositor handing a picture over to its last byte leaving for the
    // headset, measured by the server over its most recent pictures (milliseconds; 0 samples =
    // nothing measured yet).
    uint32_t latency_samples;
    uint32_t latency_pad;
    float latency_total_p50_ms, latency_total_p95_ms;
    float latency_encode_p50_ms, latency_encode_p95_ms;
    float latency_server_p50_ms, latency_server_p95_ms;
    uint32_t latency_pad2;
    uint64_t dropped, failed;
    char encoder[64];
    float mbps_history[kHistory];
    float fps_history[kHistory];
};

}  // namespace ulnk::stats
