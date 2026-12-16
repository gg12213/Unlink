// Pure checks of the link-to-OpenVR conversions (no SteamVR runtime needed).
#include <cmath>
#include <cstdio>
#include <cstring>
#include <random>
#include <vector>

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

    // The pose echoed with each picture, against a simulated headset that is realistic where it
    // matters: tracking noise on every sample (a worn headset is never still), jittery arrival,
    // and a render delay that varies from picture to picture. SteamVR is modelled as handing back
    // one published sample, turned and shifted into a standing universe.
    {
        using ulnk::link::Pose;
        struct Case {
            const char* name;
            double motion;     // 1 is ordinary looking around
            bool recenter;     // the standing universe changes halfway through
            double min_exact;  // share of pictures that must carry the very sample
        };
        const Case cases[] = {{"moving from the start", 1.0, false, 0.99},
                              {"worn, small sway", 0.06, false, 0.99},
                              {"worn, looking straight ahead", 0.0, false, 0.99},
                              {"recenter halfway", 1.0, true, 0.98}};
        for (const Case& test : cases) {
            std::mt19937 rng(7);
            std::normal_distribution<double> noise(0, 1);
            HeadHistory history;
            RenderMatch match;
            struct Sent {
                int64_t at;
                Pose pose;
            };
            std::vector<Sent> sent;
            int frames = 0, exact = 0, wrong = 0;
            int64_t next_frame = 1'000'000'000;
            for (int64_t now = 700'000'000; now < 40'000'000'000LL; now += 4'000'000 + int64_t(rng() % 2'000'000)) {
                const double s = double(now) / 1e9, amp = test.motion;
                const double yaw = amp * (0.7 * std::sin(1.9 * s) + 0.2 * std::sin(5.3 * s)) + 0.0006 * noise(rng);
                const double pitch = amp * 0.3 * std::sin(2.7 * s + 1) + 0.0006 * noise(rng);
                const double cy = std::cos(yaw / 2), sy = std::sin(yaw / 2), cp = std::cos(pitch / 2), sp = std::sin(pitch / 2);
                ulnk::link::HeadEntry head;
                head.valid = true;
                Pose& p = head.pose;
                p.orientation[0] = float(cy * sp), p.orientation[1] = float(sy * cp);
                p.orientation[2] = float(-sy * sp), p.orientation[3] = float(cy * cp);
                p.position[0] = float(amp * 0.08 * std::sin(1.3 * s) + 0.0004 * noise(rng));
                p.position[1] = float(amp * 0.03 * std::sin(2.2 * s) + 0.0004 * noise(rng));
                p.position[2] = float(amp * 0.06 * std::sin(1.7 * s + 2) + 0.0004 * noise(rng));
                p.time_ns = now + 5'000'000'000LL;
                history.push(now, head);
                sent.push_back({now, p});
                if (now < next_frame) continue;
                next_frame += 13'888'889;
                const int64_t picked = now - 10'000'000 - int64_t(rng() % 22'000'000);
                size_t k = sent.size() - 1;
                while (k > 0 && sent[k].at > picked) --k;
                const Pose& t = sent[k].pose;
                const bool after = test.recenter && s > 20;
                const double turn = after ? -1.9 : 0.7;
                const double shift[3] = {after ? -0.8 : 0.3, 1.6, after ? 0.4 : -0.5};
                const double x = t.orientation[0], y = t.orientation[1], z = t.orientation[2], w = t.orientation[3];
                const double r[3][3] = {{1 - 2 * (y * y + z * z), 2 * (x * y - w * z), 2 * (x * z + w * y)},
                                        {2 * (x * y + w * z), 1 - 2 * (x * x + z * z), 2 * (y * z - w * x)},
                                        {2 * (x * z - w * y), 2 * (y * z + w * x), 1 - 2 * (x * x + y * y)}};
                const double c = std::cos(turn), sn = std::sin(turn);
                vr::HmdMatrix34_t m{};
                for (int j = 0; j < 3; ++j) {
                    m.m[0][j] = float(c * r[0][j] + sn * r[2][j]);
                    m.m[1][j] = float(r[1][j]);
                    m.m[2][j] = float(-sn * r[0][j] + c * r[2][j]);
                }
                m.m[0][3] = float(c * t.position[0] + sn * t.position[2] + shift[0]);
                m.m[1][3] = float(t.position[1] + shift[1]);
                m.m[2][3] = float(-sn * t.position[0] + c * t.position[2] + shift[2]);
                ulnk::link::HeadEntry out;
                const auto result = match.match(history, m, now, now - 17'888'000, out);
                ++frames;
                if (result == RenderMatch::Result::kExact) {
                    if (out.pose.time_ns == t.time_ns && std::memcmp(out.pose.orientation, t.orientation, sizeof(t.orientation)) == 0 &&
                        std::memcmp(out.pose.position, t.position, sizeof(t.position)) == 0)
                        ++exact;
                    else
                        ++wrong;
                }
            }
            std::printf("  %-30s %6.2f%% exact, %d of %d wrong\n", test.name, 100.0 * exact / frames, wrong, frames);
            CHECK(exact >= test.min_exact * frames);
            CHECK(wrong <= frames / 200);
        }
    }
    {
        // Nothing recent to match against: no answer rather than a stale one.
        HeadHistory empty;
        RenderMatch match;
        vr::HmdMatrix34_t m{};
        m.m[0][0] = m.m[1][1] = m.m[2][2] = 1;
        ulnk::link::HeadEntry out;
        CHECK(match.match(empty, m, 1'000'000'000, 990'000'000, out) == RenderMatch::Result::kNone);
        CHECK(!match.known());
    }

    {
        ulnk::link::HeadEntry head;
        head.valid = true;
        head.pose.time_ns = 100'000'000;
        ulnk::link::ControllerEntry c;
        c.pose_valid = true;
        c.pose.time_ns = 96'000'000;
        CHECK(ulnk::device::controller_age_ns(5'000'000, head, c) == 9'000'000);
        c.pose_valid = false;
        CHECK(ulnk::device::controller_age_ns(5'000'000, head, c) == 5'000'000);
        c.pose_valid = true;
        c.pose.time_ns = -900'000'000;
        CHECK(ulnk::device::controller_age_ns(0, head, c) == 100'000'000);
    }

    return failures == 0 ? 0 : 1;
}
