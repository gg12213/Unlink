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

    // Calls `f(received_ns, pose)` for every valid sample received in the `max_age_ns` before
    // `now_ns`, newest first.
    template <class F>
    void recent(int64_t now_ns, int64_t max_age_ns, F&& f) const {
        for (size_t i = 0; i < count_; ++i) {
            const Item& e = entries_[(next_ + kSize - 1 - i) % kSize];
            if (now_ns - e.time_ns > max_age_ns) break;
            if (e.head.valid) f(e.time_ns, e.head.pose);
        }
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

// Finds the published head sample a picture was rendered with.
//
// SteamVR is given each headset sample unchanged (no velocity, no time offset), so the pose it
// renders a picture with is one of those samples, moved into its standing universe by a fixed yaw
// and translation (room setup plus our floor offset). The headset reprojects from the pose echoed
// with the picture, so that must be the very same sample with its own timestamp: a neighbouring
// sample, or the right one seen through a slightly wrong yaw, shows up as the world shaking.
//
// Neither the yaw and translation nor the sample are known in advance. Every recent sample with
// the picture's pitch and roll implies one yaw and translation; only the true sample implies the
// same one picture after picture, so agreement across a few pictures locks it. This needs no
// moment of stillness (a worn headset is never still) and re-locks by itself after a recenter.
class RenderMatch {
public:
    enum class Result {
        kExact,  // `out` is the sample itself
        kClose,  // locked, but no sample fits: `out` is the rendered pose moved back by the lock
        kNone,   // not locked yet
    };

    bool known() const { return known_; }

    // `expected_ns` is when the sample was probably received; it only breaks ties between samples
    // that fit equally well (a head at rest).
    Result match(const HeadHistory& history, const vr::HmdMatrix34_t& rendered, int64_t now_ns,
                 int64_t expected_ns, link::HeadEntry& out) {
        double rr[3][3], pr[3];
        for (int i = 0; i < 3; ++i) {
            for (int j = 0; j < 3; ++j) rr[i][j] = rendered.m[i][j];
            pr[i] = rendered.m[i][3];
        }
        Frame frame;
        const link::Pose* best = nullptr;
        double best_err = 0;
        int64_t best_gap = 0;
        const link::Pose* nearest = nullptr;
        double nearest_err = 1e9;
        history.recent(now_ns, kWindowNs, [&](int64_t received, const link::Pose& p) {
            double rs[3][3];
            rotation(p.orientation, rs);
            double d[3][3];  // rendered * sample^T: a pure yaw if this is the sample
            for (int i = 0; i < 3; ++i)
                for (int j = 0; j < 3; ++j)
                    d[i][j] = rr[i][0] * rs[j][0] + rr[i][1] * rs[j][1] + rr[i][2] * rs[j][2];
            const double tilt = std::sqrt(d[0][1] * d[0][1] + d[2][1] * d[2][1]);
            Fit fit;
            fit.tilt = tilt;
            fit.yaw = std::atan2(d[0][2] - d[2][0], d[0][0] + d[2][2]);
            const double c = std::cos(fit.yaw), s = std::sin(fit.yaw);
            fit.t[0] = pr[0] - (c * p.position[0] + s * p.position[2]);
            fit.t[1] = pr[1] - double(p.position[1]);
            fit.t[2] = pr[2] - (-s * p.position[0] + c * p.position[2]);
            if (known_) {
                const double dyaw = std::fabs(std::remainder(fit.yaw - lock_.yaw, kTau));
                // Pitch and roll do not depend on the lock, so the sample itself fits them best.
                const double err = tilt;
                if (dyaw + tilt < nearest_err) nearest_err = dyaw + tilt, nearest = &p;
                if (tilt < kTilt && agree(fit, lock_)) {
                    const int64_t gap = received > expected_ns ? received - expected_ns : expected_ns - received;
                    if (!best || err < best_err - kTie || (err < best_err + kTie && gap < best_gap)) {
                        best_err = !best || err < best_err ? err : best_err;
                        best = &p, best_gap = gap;
                        frame.matched = fit;
                    }
                }
            }
            if (tilt < kTilt && frame.count < kFits) frame.fits[frame.count++] = fit;
        });
        if (best) {
            // Only a fit at rounding precision may move the lock, or a lookalike neighbour
            // would pull it away from the true one.
            if (frame.matched.tilt < kCertain) lock_ = frame.matched;
            misses_ = 0;
            out.valid = true;
            out.pose = *best;
            return Result::kExact;
        }
        ++misses_;
        if ((!known_ || misses_ >= 3) && vote(frame)) misses_ = 0;
        frames_[next_] = frame;
        next_ = (next_ + 1) % kFrames;
        if (!known_ || !nearest) return Result::kNone;
        out.valid = true;
        out.pose = to_raw(rendered);
        out.pose.time_ns = nearest->time_ns;
        return Result::kClose;
    }

private:
    static constexpr double kTau = 6.283185307179586;
    static constexpr double kTilt = 6e-5;  // radians; float rounding is about 1e-6
    static constexpr double kCertain = 4e-6;
    static constexpr double kYaw = 2e-4;
    static constexpr double kMetres = 1.5e-3;
    static constexpr double kTie = 2e-6;
    static constexpr int64_t kWindowNs = 150'000'000;
    static constexpr int kFits = 48, kFrames = 8, kVotes = 3;

    struct Fit {
        double yaw = 0, t[3]{}, tilt = 0;
    };
    struct Frame {
        int count = 0;
        Fit fits[kFits];
        Fit matched;
    };

    static bool agree(const Fit& a, const Fit& b) {
        return std::fabs(std::remainder(a.yaw - b.yaw, kTau)) < kYaw && std::fabs(a.t[0] - b.t[0]) < kMetres &&
               std::fabs(a.t[1] - b.t[1]) < kMetres && std::fabs(a.t[2] - b.t[2]) < kMetres;
    }
    static void rotation(const float q[4], double r[3][3]) {
        const double x = q[0], y = q[1], z = q[2], w = q[3];
        const double n = 2 / (x * x + y * y + z * z + w * w);
        r[0][0] = 1 - n * (y * y + z * z), r[0][1] = n * (x * y - w * z), r[0][2] = n * (x * z + w * y);
        r[1][0] = n * (x * y + w * z), r[1][1] = 1 - n * (x * x + z * z), r[1][2] = n * (y * z - w * x);
        r[2][0] = n * (x * z - w * y), r[2][1] = n * (y * z + w * x), r[2][2] = 1 - n * (x * x + y * y);
    }
    // Locks onto the fit of this picture that the most earlier pictures also contain.
    bool vote(const Frame& now) {
        int best_votes = 0;
        double best_tilt = 1;
        const Fit* best = nullptr;
        for (int i = 0; i < now.count; ++i) {
            int votes = 0;
            for (const Frame& old : frames_)
                for (int k = 0; k < old.count; ++k)
                    if (agree(now.fits[i], old.fits[k])) {
                        ++votes;
                        break;
                    }
            if (votes > best_votes || (votes == best_votes && now.fits[i].tilt < best_tilt))
                best_votes = votes, best_tilt = now.fits[i].tilt, best = &now.fits[i];
        }
        if (best_votes < kVotes) return false;
        lock_ = *best;
        known_ = true;
        return true;
    }
    // The rendered pose in the headset's tracking space (time_ns is left at 0).
    link::Pose to_raw(const vr::HmdMatrix34_t& rendered) const {
        const double c = std::cos(lock_.yaw), s = std::sin(lock_.yaw);
        double r[3][3];
        for (int j = 0; j < 3; ++j) {  // Ry(yaw)^T * R
            r[0][j] = c * rendered.m[0][j] - s * rendered.m[2][j];
            r[1][j] = rendered.m[1][j];
            r[2][j] = s * rendered.m[0][j] + c * rendered.m[2][j];
        }
        double x, y, z, w;
        const double tr = r[0][0] + r[1][1] + r[2][2];
        if (tr > 0) {
            const double k = std::sqrt(tr + 1) * 2;
            w = k / 4, x = (r[2][1] - r[1][2]) / k, y = (r[0][2] - r[2][0]) / k, z = (r[1][0] - r[0][1]) / k;
        } else if (r[0][0] > r[1][1] && r[0][0] > r[2][2]) {
            const double k = std::sqrt(1 + r[0][0] - r[1][1] - r[2][2]) * 2;
            w = (r[2][1] - r[1][2]) / k, x = k / 4, y = (r[0][1] + r[1][0]) / k, z = (r[0][2] + r[2][0]) / k;
        } else if (r[1][1] > r[2][2]) {
            const double k = std::sqrt(1 + r[1][1] - r[0][0] - r[2][2]) * 2;
            w = (r[0][2] - r[2][0]) / k, x = (r[0][1] + r[1][0]) / k, y = k / 4, z = (r[1][2] + r[2][1]) / k;
        } else {
            const double k = std::sqrt(1 + r[2][2] - r[0][0] - r[1][1]) * 2;
            w = (r[1][0] - r[0][1]) / k, x = (r[0][2] + r[2][0]) / k, y = (r[1][2] + r[2][1]) / k, z = k / 4;
        }
        link::Pose out;
        const double n = std::sqrt(x * x + y * y + z * z + w * w);
        out.orientation[0] = float(x / n), out.orientation[1] = float(y / n);
        out.orientation[2] = float(z / n), out.orientation[3] = float(w / n);
        const double px = rendered.m[0][3] - lock_.t[0], pz = rendered.m[2][3] - lock_.t[2];
        out.position[0] = float(c * px - s * pz);
        out.position[1] = float(rendered.m[1][3] - lock_.t[1]);
        out.position[2] = float(s * px + c * pz);
        return out;
    }

    Fit lock_;
    bool known_ = false;
    int misses_ = 0;
    Frame frames_[kFrames];
    int next_ = 0;
};

// How old a controller sample is, given the age of the head sample in the same message: the
// headset samples its controllers a few milliseconds before the head.
inline int64_t controller_age_ns(int64_t head_age_ns, const link::HeadEntry& head,
                                 const link::ControllerEntry& c) {
    if (!head.valid || !c.pose_valid) return head_age_ns;
    int64_t behind = head.pose.time_ns - c.pose.time_ns;
    if (behind < -50'000'000) behind = -50'000'000;
    if (behind > 100'000'000) behind = 100'000'000;
    return head_age_ns + behind;
}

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
