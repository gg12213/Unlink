#include "settings_model.h"

#include <algorithm>
#include <cmath>

namespace ulnk::overlay {
namespace {

constexpr int kMinusX = 440, kPlusX = 640, kBtnW = 76, kBtnH = 40;

constexpr Button kButtons[kButtonCount] = {
    {kMinusX, kRowTop + 0 * kRowStep, kBtnW, kBtnH, Action::PoseAgeDown, L"-"},
    {kPlusX, kRowTop + 0 * kRowStep, kBtnW, kBtnH, Action::PoseAgeUp, L"+"},
    {kMinusX, kRowTop + 1 * kRowStep, kBtnW, kBtnH, Action::HeadGainDown, L"-"},
    {kPlusX, kRowTop + 1 * kRowStep, kBtnW, kBtnH, Action::HeadGainUp, L"+"},
    {kMinusX, kRowTop + 2 * kRowStep, kBtnW, kBtnH, Action::ControllerGainDown, L"-"},
    {kPlusX, kRowTop + 2 * kRowStep, kBtnW, kBtnH, Action::ControllerGainUp, L"+"},
    {kMinusX, kRowTop + 3 * kRowStep, kBtnW, kBtnH, Action::FloorDown, L"-"},
    {kPlusX, kRowTop + 3 * kRowStep, kBtnW, kBtnH, Action::FloorUp, L"+"},
    {kMinusX, kRowTop + 4 * kRowStep, kPlusX + kBtnW - kMinusX, kBtnH, Action::TogglePanel, L"Performance panel on or off"},
    {24, kSettingsHeight - 64, 220, kBtnH, Action::ResetDefaults, L"Reset to defaults"},
    {0, 0, 0, 0, Action::None, L""},
};

float clamp_step(float v, Range r, int dir) {
    // Work in integer steps so repeated presses do not drift.
    const float n = std::round((v - r.lo) / r.step) + float(dir);
    return std::clamp(r.lo + n * r.step, r.lo, r.hi);
}

}  // namespace

const Button* buttons() { return kButtons; }

Range range_for_row(int row) {
    switch (row) {
        case 0: return {0.f, 100.f, 1.f};
        case 1: return {0.f, 2.f, 0.05f};
        case 2: return {0.f, 2.f, 0.05f};
        default: return {-3.f, 3.f, 0.05f};
    }
}

stats::Tuning defaults() {
    stats::Tuning t{};
    t.render_pose_age_ms = 8.f;
    t.head_prediction_gain = 0.7f;
    t.controller_prediction_gain = 0.5f;
    t.floor_offset_m = 1.6f;
    return t;
}

Action hit_test(float x, float y) {
    for (int i = 0; i < kButtonCount; ++i) {
        const Button& b = kButtons[i];
        if (b.action == Action::None) continue;
        if (x >= float(b.x) && x < float(b.x + b.w) && y >= float(b.y) && y < float(b.y + b.h)) return b.action;
    }
    return Action::None;
}

bool apply(Action a, stats::Tuning& t, uint32_t& show) {
    const stats::Tuning before = t;
    switch (a) {
        case Action::PoseAgeDown: t.render_pose_age_ms = clamp_step(t.render_pose_age_ms, range_for_row(0), -1); break;
        case Action::PoseAgeUp: t.render_pose_age_ms = clamp_step(t.render_pose_age_ms, range_for_row(0), +1); break;
        case Action::HeadGainDown: t.head_prediction_gain = clamp_step(t.head_prediction_gain, range_for_row(1), -1); break;
        case Action::HeadGainUp: t.head_prediction_gain = clamp_step(t.head_prediction_gain, range_for_row(1), +1); break;
        case Action::ControllerGainDown:
            t.controller_prediction_gain = clamp_step(t.controller_prediction_gain, range_for_row(2), -1);
            break;
        case Action::ControllerGainUp:
            t.controller_prediction_gain = clamp_step(t.controller_prediction_gain, range_for_row(2), +1);
            break;
        case Action::FloorDown: t.floor_offset_m = clamp_step(t.floor_offset_m, range_for_row(3), -1); break;
        case Action::FloorUp: t.floor_offset_m = clamp_step(t.floor_offset_m, range_for_row(3), +1); break;
        case Action::TogglePanel: show ^= 1u; return true;
        case Action::ResetDefaults: t = defaults(); break;
        case Action::None: return false;
    }
    return t.render_pose_age_ms != before.render_pose_age_ms || t.head_prediction_gain != before.head_prediction_gain ||
           t.controller_prediction_gain != before.controller_prediction_gain || t.floor_offset_m != before.floor_offset_m;
}

}  // namespace ulnk::overlay
