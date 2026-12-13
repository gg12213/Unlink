#pragma once
// Performance numbers the driver publishes in a named memory mapping for the overlay process
// (driver/overlay) to draw. Plain data, no pointers; both sides are built from this header.
#include <cstdint>

namespace ulnk::stats {

constexpr wchar_t kMappingName[] = L"Local\\UnlinkDriverStats";
constexpr uint32_t kMagic = 0x4b4e4c55;  // "ULNK"
constexpr uint32_t kVersion = 1;
constexpr int kHistory = 90;  // one sample per second, newest last

// Values the dashboard page edits while SteamVR runs. The driver loads them when `revision` changes.
struct Tuning {
    uint32_t revision;  // 0 until the driver publishes its starting values; the page bumps it on edits
    float render_pose_age_ms, head_prediction_gain, controller_prediction_gain, floor_offset_m;
};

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
    uint64_t dropped, failed;
    char encoder[64];
    float mbps_history[kHistory];
    float fps_history[kHistory];
    Tuning tuning;
};

}  // namespace ulnk::stats
