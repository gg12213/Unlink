#pragma once
// The Unlink page in the SteamVR dashboard: which buttons exist, where they are, and what pressing
// one does to the live tuning values. No drawing and no OpenVR here, so it is unit tested.
#include <cstdint>

#include "stats/shared_stats.h"

namespace ulnk::overlay {

constexpr int kSettingsWidth = 760;
constexpr int kSettingsHeight = 480;

enum class Action : uint8_t {
    None,
    PoseAgeDown, PoseAgeUp,
    HeadGainDown, HeadGainUp,
    ControllerGainDown, ControllerGainUp,
    FloorDown, FloorUp,
    TogglePanel,
    ResetDefaults,
};

struct Button {
    int x, y, w, h;
    Action action;
    const wchar_t* label;
};

constexpr int kButtonCount = 11;
// Button table: -/+ pairs at the right of each row, then two wide buttons.
const Button* buttons();

// Row geometry shared with the renderer.
constexpr int kRowTop = 84, kRowStep = 56, kRowCount = 4;

// The action under a point given in top-left pixel coordinates, or None.
Action hit_test(float x, float y);

// Applies `a`: changes `t` (and `show` for the panel toggle), clamped to the allowed ranges.
// Returns true when something changed.
bool apply(Action a, stats::Tuning& t, uint32_t& show);

// Allowed range and step of each tuned value, indexed by row (0 pose age, 1 head, 2 controller, 3 floor).
struct Range {
    float lo, hi, step;
};
Range range_for_row(int row);
stats::Tuning defaults();

}  // namespace ulnk::overlay
