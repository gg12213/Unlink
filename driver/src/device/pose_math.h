#pragma once
// Pure conversions from link types to OpenVR pose types. No OpenVR runtime calls, so the
// tests can run without SteamVR.
#include <cmath>
#include <cstddef>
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

// Button mapping (docs/driver-link.md). Bits not listed are ignored. `meta` is not given to
// SteamVR: the driver uses it to show or hide the performance panel.
struct HandMask {
    uint32_t first, second, stick, menu, system, meta;
};
// Left: X, Y, stick, and the menu (three-lines) button 0x40000000, read from a hardware run; it is
// also the system button so SteamVR opens its dashboard. Right: A, B, stick, and the Meta button
// 0x01000000 (seen toggling on hardware), which toggles the performance panel.
constexpr HandMask kLeftMask{0x100, 0x200, 0x400, 0x4000'0000, 0x4000'0000, 0};
constexpr HandMask kRightMask{0x1, 0x2, 0x4, 0, 0, 0x0100'0000};

// Recent head poses with the time the driver received each. SteamVR renders a picture with a pose
// from before the picture is presented, so the pose echoed to the headset (which reprojects from
// it) must be an older one, or the picture wobbles when the head moves.
class HeadHistory {
public:
    void clear() { count_ = 0; }
    void push(int64_t time_ns, const link::HeadEntry& head) {
        entries_[next_] = {time_ns, head};
        next_ = (next_ + 1) % kSize;
        if (count_ < kSize) ++count_;
    }
    // The newest entry received at or before `time_ns`; the oldest one if all are newer; an
    // invalid entry if there are none.
    link::HeadEntry at(int64_t time_ns) const {
        const Item* best = nullptr;
        for (size_t i = 0; i < count_; ++i) {
            const Item& e = entries_[(next_ + kSize - 1 - i) % kSize];  // newest first
            best = &e;
            if (e.time_ns <= time_ns) break;
        }
        return best ? best->head : link::HeadEntry{};
    }

    // The pose SteamVR rendered with is not a published one: SteamVR extrapolates the published
    // pose forward to the moment of display using the velocities we give it. This estimates that
    // pose: the entry at or before `time_ns`, moved `lead_ns` ahead along the motion seen between
    // it and an entry 10 to 60 ms older, scaled by `gain` (the same gain the published velocities
    // use). Returns the entry unchanged when there is no usable older one.
    link::HeadEntry predicted(int64_t time_ns, int64_t lead_ns, double gain) const {
        link::HeadEntry a = at(time_ns);
        if (!a.valid || lead_ns <= 0 || gain <= 0) return a;
        const Item* older = nullptr;
        for (size_t i = 0; i < count_; ++i) {
            const Item& e = entries_[(next_ + kSize - 1 - i) % kSize];
            if (!e.head.valid) continue;
            const int64_t dt = a.pose.time_ns - e.head.pose.time_ns;
            if (dt >= 10'000'000 && dt <= 60'000'000) {
                older = &e;
                break;
            }
        }
        if (!older) return a;
        const double dt = double(a.pose.time_ns - older->head.pose.time_ns) / 1e9;
        const double k = gain * (double(lead_ns) / 1e9) / dt;  // how many sample-intervals ahead
        link::HeadEntry out = a;
        for (int i = 0; i < 3; ++i)
            out.pose.position[i] = float(a.pose.position[i] + (a.pose.position[i] - older->head.pose.position[i]) * k);
        // dq = qa * conj(qb) is the rotation between the samples (x y z w order); apply k times.
        const double ax = a.pose.orientation[0], ay = a.pose.orientation[1], az = a.pose.orientation[2], aw = a.pose.orientation[3];
        const double bx = -older->head.pose.orientation[0], by = -older->head.pose.orientation[1],
                     bz = -older->head.pose.orientation[2], bw = older->head.pose.orientation[3];
        double dx = aw * bx + ax * bw + ay * bz - az * by, dy = aw * by - ax * bz + ay * bw + az * bx,
               dz = aw * bz + ax * by - ay * bx + az * bw, dw = aw * bw - ax * bx - ay * by - az * bz;
        if (dw < 0) {
            dx = -dx;
            dy = -dy;
            dz = -dz;
            dw = -dw;
        }
        const double s_ = std::sqrt(dx * dx + dy * dy + dz * dz);
        if (s_ > 1e-9) {
            const double angle = 2.0 * std::atan2(s_, dw) * k;
            const double sn = std::sin(angle / 2) / s_, cs = std::cos(angle / 2);
            const double rx = dx * sn, ry = dy * sn, rz = dz * sn, rw = cs;
            double ox = rw * ax + rx * aw + ry * az - rz * ay, oy = rw * ay - rx * az + ry * aw + rz * ax,
                   oz = rw * az + rx * ay - ry * ax + rz * aw, ow = rw * aw - rx * ax - ry * ay - rz * az;
            const double n = std::sqrt(ox * ox + oy * oy + oz * oz + ow * ow);
            if (n > 1e-9) {
                out.pose.orientation[0] = float(ox / n);
                out.pose.orientation[1] = float(oy / n);
                out.pose.orientation[2] = float(oz / n);
                out.pose.orientation[3] = float(ow / n);
            }
        }
        return out;
    }

private:
    static constexpr size_t kSize = 512;
    struct Item {
        int64_t time_ns = 0;
        link::HeadEntry head;
    };
    Item entries_[kSize];
    size_t next_ = 0, count_ = 0;
};

// Velocity estimates from consecutive samples, so SteamVR can predict forward to the moment a
// frame is shown instead of drawing the last sample (which feels smoothed and late). Light
// exponential smoothing keeps tracking jitter from turning into velocity noise.
class Motion {
public:
    void reset() { have_ = false; }
    void set_alpha(double alpha) { alpha_ = alpha; }
    // `time_ns` is the sample's own timestamp (headset clock).
    void apply(vr::DriverPose_t& out, int64_t time_ns) {
        const double q[4] = {out.qRotation.w, out.qRotation.x, out.qRotation.y, out.qRotation.z};
        if (have_) {
            const double dt = double(time_ns - last_time_) / 1e9;
            if (dt >= 0.002 && dt <= 0.1) {
                for (int i = 0; i < 3; ++i) {
                    const double v = (out.vecPosition[i] - last_pos_[i]) / dt;
                    vel_[i] = alpha_ * v + (1 - alpha_) * vel_[i];
                }
                // Rotation taking the old orientation to the new one, in the driver frame.
                const double c[4] = {last_q_[0], -last_q_[1], -last_q_[2], -last_q_[3]};
                const double d[4] = {q[0] * c[0] - q[1] * c[1] - q[2] * c[2] - q[3] * c[3],
                                     q[0] * c[1] + q[1] * c[0] + q[2] * c[3] - q[3] * c[2],
                                     q[0] * c[2] - q[1] * c[3] + q[2] * c[0] + q[3] * c[1],
                                     q[0] * c[3] + q[1] * c[2] - q[2] * c[1] + q[3] * c[0]};
                const double s = std::sqrt(d[1] * d[1] + d[2] * d[2] + d[3] * d[3]);
                if (s > 1e-9) {
                    double angle = 2.0 * std::atan2(s, d[0]);
                    if (angle > 3.14159265358979) angle -= 6.28318530717959;  // shortest way round
                    for (int i = 0; i < 3; ++i)
                        ang_[i] = alpha_ * (d[i + 1] / s * angle / dt) + (1 - alpha_) * ang_[i];
                } else {
                    for (double& a : ang_) a *= (1 - alpha_);
                }
            }
        } else {
            for (int i = 0; i < 3; ++i) vel_[i] = ang_[i] = 0;
        }
        have_ = true;
        last_time_ = time_ns;
        for (int i = 0; i < 3; ++i) last_pos_[i] = out.vecPosition[i];
        for (int i = 0; i < 4; ++i) last_q_[i] = q[i];
        for (int i = 0; i < 3; ++i) {
            out.vecVelocity[i] = vel_[i];
            out.vecAngularVelocity[i] = ang_[i];
        }
    }

private:
    double alpha_ = 0.6;
    bool have_ = false;
    int64_t last_time_ = 0;
    double last_pos_[3]{}, last_q_[4]{1, 0, 0, 0}, vel_[3]{}, ang_[3]{};
};

// Trigger click derived from the analogue value, with hysteresis so it does not chatter.
inline bool trigger_click(bool was_down, float value) { return was_down ? value > 0.8f : value >= 0.9f; }

}  // namespace ulnk::device
