// The dashboard page's buttons: hit-testing and what each press does to the tuning values.
#include <cmath>
#include <cstdio>

#include "settings_model.h"

namespace {
int failures = 0;
void check(bool ok, const char* what) {
    if (!ok) {
        std::fprintf(stderr, "FAILED: %s\n", what);
        ++failures;
    }
}
bool near(float a, float b) { return std::fabs(a - b) < 1e-4f; }
}  // namespace

int main() {
    using namespace ulnk;
    using overlay::Action;
    stats::Tuning t = overlay::defaults();
    uint32_t show = 0;

    check(overlay::apply(Action::PoseAgeUp, t, show) && near(t.render_pose_age_ms, 9.f), "pose age +1 ms");
    for (int i = 0; i < 200; ++i) overlay::apply(Action::PoseAgeUp, t, show);
    check(near(t.render_pose_age_ms, 100.f), "pose age stops at 100");
    check(!overlay::apply(Action::PoseAgeUp, t, show), "no change at the limit reports false");
    for (int i = 0; i < 300; ++i) overlay::apply(Action::PoseAgeDown, t, show);
    check(near(t.render_pose_age_ms, 0.f), "pose age stops at 0");

    t = overlay::defaults();
    for (int i = 0; i < 20; ++i) overlay::apply(Action::HeadGainUp, t, show);
    check(near(t.head_prediction_gain, 1.7f), "ten presses of 0.05 do not drift: 0.7 + 20 x 0.05 = 1.7");
    for (int i = 0; i < 100; ++i) overlay::apply(Action::HeadGainUp, t, show);
    check(near(t.head_prediction_gain, 2.f), "head gain stops at 2");
    overlay::apply(Action::ControllerGainDown, t, show);
    check(near(t.controller_prediction_gain, 0.45f), "controller gain -0.05");
    overlay::apply(Action::FloorDown, t, show);
    check(near(t.floor_offset_m, 1.55f), "floor -0.05 m");

    check(overlay::apply(Action::TogglePanel, t, show) && show == 1, "panel toggle on");
    check(overlay::apply(Action::TogglePanel, t, show) && show == 0, "panel toggle off");
    overlay::apply(Action::ResetDefaults, t, show);
    check(near(t.head_prediction_gain, 0.7f) && near(t.floor_offset_m, 1.6f), "reset to defaults");
    check(!overlay::apply(Action::None, t, show), "None changes nothing");

    // Every real button is hit at its centre and nowhere outside the page.
    const overlay::Button* b = overlay::buttons();
    int real = 0;
    for (int i = 0; i < overlay::kButtonCount; ++i) {
        if (b[i].action == Action::None) continue;
        ++real;
        check(overlay::hit_test(float(b[i].x + b[i].w / 2), float(b[i].y + b[i].h / 2)) == b[i].action, "button centre");
        check(b[i].x + b[i].w <= overlay::kSettingsWidth && b[i].y + b[i].h <= overlay::kSettingsHeight, "button inside the page");
    }
    check(real == 10, "ten buttons");
    check(overlay::hit_test(1.f, 1.f) == Action::None, "empty corner");
    return failures ? 1 : 0;
}
