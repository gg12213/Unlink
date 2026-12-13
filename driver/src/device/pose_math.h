#pragma once
// Pure conversions from link types to OpenVR pose types. No OpenVR runtime calls, so the
// tests can run without SteamVR.
#include <cmath>
#include <cstdint>

#include "link/link_codec.h"
#include "openvr_driver.h"

namespace ulnk::device {

// Rotate in the controller's local frame about X; never apply this to the HMD. The headset's
// controller grip frame differs from OpenVR's, and the prototype found 45 degrees right.
inline vr::HmdQuaternion_t pitch_local(vr::HmdQuaternion_t q, double degrees) {
    const double half = degrees * 0.0087266462599716478846;
    const double s = std::sin(half), c = std::cos(half);
    return {q.w * c - q.x * s, q.w * s + q.x * c, q.y * c + q.z * s, q.z * c - q.y * s};
}

// `age_ns` is how old the sample was when it reached the driver, `held_ns` how long the driver
// has held it since. OpenVR wants a non-positive offset in seconds from "now".
inline double pose_time_offset(int64_t age_ns, int64_t held_ns) {
    return -static_cast<double>(age_ns + held_ns) / 1e9;
}

inline vr::DriverPose_t to_driver_pose(const link::Pose& p, bool valid, int64_t age_ns,
                                       int64_t held_ns, double pitch_degrees) {
    vr::DriverPose_t out{};
    out.qWorldFromDriverRotation.w = 1;
    out.qDriverFromHeadRotation.w = 1;
    vr::HmdQuaternion_t q{p.orientation[3], p.orientation[0], p.orientation[1], p.orientation[2]};
    out.qRotation = pitch_degrees != 0.0 ? pitch_local(q, pitch_degrees) : q;
    for (int i = 0; i < 3; ++i) out.vecPosition[i] = p.position[i];
    out.poseTimeOffset = pose_time_offset(age_ns, held_ns);
    out.result = valid ? vr::TrackingResult_Running_OK : vr::TrackingResult_Uninitialized;
    out.poseIsValid = valid;
    out.deviceIsConnected = valid;
    return out;
}

inline vr::DriverPose_t invalid_pose() {
    vr::DriverPose_t out{};
    out.qWorldFromDriverRotation.w = out.qDriverFromHeadRotation.w = out.qRotation.w = 1;
    out.result = vr::TrackingResult_Uninitialized;
    return out;
}

// Button mapping (docs/driver-link.md). Bits not listed are ignored: the Meta button is
// deliberately not exposed to SteamVR.
struct HandMask {
    uint32_t first, second, stick, menu;
};
constexpr HandMask kLeftMask{0x100, 0x200, 0x400, 0x0010'0000};  // X, Y, stick, menu (candidate)
constexpr HandMask kRightMask{0x1, 0x2, 0x4, 0};                 // A, B, stick

// Trigger click derived from the analogue value, with hysteresis so it does not chatter.
inline bool trigger_click(bool was_down, float value) { return was_down ? value > 0.8f : value >= 0.9f; }

}  // namespace ulnk::device
