#pragma once
#include <cstdint>

#include "stats/shared_stats.h"

namespace ulnk::overlay {

constexpr int kPanelWidth = 760;
constexpr int kPanelHeight = 400;

// Draws the performance panel into `rgba` (kPanelWidth x kPanelHeight x 4 bytes, R G B A).
void render_panel(const stats::Shared& s, uint8_t* rgba);

}  // namespace ulnk::overlay
