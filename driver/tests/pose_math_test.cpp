// Pure checks of the link-to-OpenVR conversions (no SteamVR runtime needed).
#include <cmath>
#include <cstdio>

#include "device/pose_math.h"

using namespace ulnk::device;

static int failures = 0;
#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            std::fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                          \
        }                                                                        \
    } while (0)

static bool near(double a, double b) { return std::fabs(a - b) < 1e-6; }

int main() {
    // Wire order is x y z w; OpenVR wants w x y z.
    ulnk::link::Pose p;
    p.orientation[0] = 0.1f;
    p.orientation[1] = 0.2f;
    p.orientation[2] = 0.3f;
    p.orientation[3] = 0.9f;
    p.position[0] = 1;
    p.position[1] = 2;
    p.position[2] = 3;
    const auto d = to_driver_pose(p, true, 4'000'000, 3'000'000, 0.0);
    CHECK(near(d.qRotation.w, 0.9) && near(d.qRotation.x, 0.1f));
    CHECK(near(d.qRotation.y, 0.2f) && near(d.qRotation.z, 0.3f));
    CHECK(d.vecPosition[0] == 1 && d.vecPosition[1] == 2 && d.vecPosition[2] == 3);
    CHECK(near(d.poseTimeOffset, -0.007));  // age plus time held, as a past offset
    CHECK(d.poseIsValid && d.deviceIsConnected && d.result == vr::TrackingResult_Running_OK);

    const auto inv = to_driver_pose(p, false, 0, 0, 0.0);
    CHECK(!inv.poseIsValid && inv.result == vr::TrackingResult_Uninitialized);
    CHECK(near(invalid_pose().qRotation.w, 1.0));

    // A zero pitch is the identity; 90 degrees about local X turns identity into (cos45, sin45).
    const vr::HmdQuaternion_t id{1, 0, 0, 0};
    const auto same = pitch_local(id, 0);
    CHECK(near(same.w, 1) && near(same.x, 0));
    const auto q = pitch_local(id, 90);
    CHECK(near(q.w, std::sqrt(0.5)) && near(q.x, std::sqrt(0.5)));

    // Trigger click has hysteresis.
    CHECK(!trigger_click(false, 0.85f));
    CHECK(trigger_click(false, 0.9f));
    CHECK(trigger_click(true, 0.85f));
    CHECK(!trigger_click(true, 0.8f));

    // The Meta button is not mapped for either hand; the menu candidate is left only.
    CHECK(kLeftMask.menu == 0x40000000 && kRightMask.menu == 0);

    if (failures == 0) std::puts("pose_math_test: ok");
    // Motion: 1 m/s along x over 10 ms steps, and a quarter turn per second about y.
    {
        Motion m;
        vr::DriverPose_t a{};
        a.qRotation.w = 1;
        double speed = 0, spin = 0;
        for (int i = 0; i < 40; ++i) {
            const double t = i * 0.01;
            a.vecPosition[0] = t;
            const double half = 0.5 * (1.5707963267948966 * t);
            a.qRotation = {std::cos(half), 0, std::sin(half), 0};
            m.apply(a, int64_t(i) * 10'000'000);
            speed = a.vecVelocity[0];
            spin = a.vecAngularVelocity[1];
        }
        CHECK(std::fabs(speed - 1.0) < 0.01);
        CHECK(std::fabs(spin - 1.5707963267948966) < 0.01);
        // A gap longer than 100 ms keeps the old estimate instead of dividing by a huge dt.
        a.vecPosition[0] = 50;
        m.apply(a, int64_t(40) * 10'000'000 + 500'000'000);
        CHECK(std::fabs(a.vecVelocity[0] - speed) < 1e-9);
    }
    CHECK(kLeftMask.system != 0 && kRightMask.system == 0 && kRightMask.meta == 0x01000000 && kLeftMask.meta == 0);
    {
        ulnk::device::HeadHistory h;
        CHECK(!h.at(100).valid);
        for (int i = 0; i < 10; ++i) {
            ulnk::link::HeadEntry e;
            e.valid = true;
            e.pose.position[0] = float(i);
            h.push(int64_t(i) * 1000, e);
        }
        CHECK(h.at(9000).pose.position[0] == 9.f);   // newest
        CHECK(h.at(5500).pose.position[0] == 5.f);   // newest not after the time
        CHECK(h.at(-10).pose.position[0] == 0.f);    // all newer: the oldest
        for (int i = 10; i < 2000; ++i) h.push(int64_t(i) * 1000, ulnk::link::HeadEntry{});  // wraps
        CHECK(h.at(1999000).pose.position[0] == 0.f);
    }
    {
        // Moving 1 m/s along x and turning 1 rad/s about y, sampled every 5 ms on a 1 kHz clock.
        ulnk::device::HeadHistory h;
        for (int i = 0; i <= 20; ++i) {
            ulnk::link::HeadEntry e;
            e.valid = true;
            const double t = i * 0.005;
            e.pose.time_ns = int64_t(i) * 5'000'000;
            e.pose.position[0] = float(t);
            e.pose.orientation[1] = float(std::sin(t / 2));
            e.pose.orientation[3] = float(std::cos(t / 2));
            h.push(e.pose.time_ns, e);
        }
        const auto p = h.predicted(100'000'000, 20'000'000, 1.0);
        CHECK(std::fabs(p.pose.position[0] - 0.12f) < 1e-3f);                 // 0.1 m + 20 ms at 1 m/s
        CHECK(std::fabs(p.pose.orientation[1] - float(std::sin(0.06))) < 1e-3f);  // 0.1 rad + 0.02 rad, half-angle
        CHECK(std::fabs(p.pose.position[0] - h.predicted(100'000'000, 20'000'000, 0.5).pose.position[0] - 0.01f) < 1e-3f);
        CHECK(h.predicted(100'000'000, 0, 1.0).pose.position[0] == h.at(100'000'000).pose.position[0]);
        ulnk::device::HeadHistory one;
        ulnk::link::HeadEntry e;
        e.valid = true;
        one.push(1, e);
        CHECK(one.predicted(1, 20'000'000, 1.0).valid);  // no older sample: unchanged
    }

    return failures == 0 ? 0 : 1;
}
