// Draws the panel with sample numbers; writes a BMP when given a path (to look at it) and checks
// that something was drawn.
#include <cmath>
#include <cstdio>
#include <cstring>
#include <vector>

#include "overlay_render.h"

int main(int argc, char** argv) {
    using namespace ulnk;
    stats::Shared s{};
    s.magic = stats::kMagic;
    s.version = stats::kVersion;
    s.connected = 1;
    s.eye_w = 1920;
    s.eye_h = 2080;
    s.fps_target = 72;
    s.bitrate_target_kbps = 100000;
    s.present_fps = 71.6f;
    s.sent_fps = 71.2f;
    s.mbps = 94.5f;
    s.frame_kb = 164.f;
    s.encode_ms = 4.2f;
    s.pose_age_ms = 3.1f;
    s.dropped = 12;
    std::snprintf(s.encoder, sizeof(s.encoder), "%s", "Sample hardware HEVC encoder");
    for (int i = 0; i < stats::kHistory; ++i) {
        s.mbps_history[i] = 90.f + 12.f * std::sin(i * 0.3f);
        s.fps_history[i] = i == 40 ? 58.f : 71.f + std::sin(i * 0.7f);
    }
    s.tuning = overlay::defaults();
    s.tuning.revision = 1;
    std::vector<uint8_t> px(size_t(overlay::kPanelWidth) * overlay::kPanelHeight * 4);
    overlay::render_panel(s, px.data());
    int distinct = 0;
    for (size_t i = 4; i < px.size() && distinct < 1000; i += 4)
        if (px[i] != px[0] || px[i + 1] != px[1] || px[i + 2] != px[2]) ++distinct;
    if (distinct < 1000) {
        std::fprintf(stderr, "panel looks blank\n");
        return 1;
    }
    std::vector<uint8_t> page(size_t(overlay::kSettingsWidth) * overlay::kSettingsHeight * 4);
    overlay::render_settings(s, page.data());
    distinct = 0;
    for (size_t i = 4; i < page.size() && distinct < 1000; i += 4)
        if (page[i] != page[0] || page[i + 1] != page[1] || page[i + 2] != page[2]) ++distinct;
    if (distinct < 1000) {
        std::fprintf(stderr, "settings page looks blank\n");
        return 1;
    }
    auto write_bmp = [](const char* path, const std::vector<uint8_t>& rgba, int width, int height) {
        std::vector<uint8_t> bgr(rgba.size());
        for (size_t i = 0; i < rgba.size(); i += 4) {
            bgr[i] = rgba[i + 2];
            bgr[i + 1] = rgba[i + 1];
            bgr[i + 2] = rgba[i];
            bgr[i + 3] = 255;
        }
        FILE* f = std::fopen(path, "wb");
        if (!f) return false;
        const uint32_t size = uint32_t(54 + bgr.size());
        const uint8_t bm[14] = {'B', 'M', uint8_t(size), uint8_t(size >> 8), uint8_t(size >> 16), uint8_t(size >> 24), 0, 0, 0, 0, 54, 0, 0, 0};
        const int32_t w = width, h = -height;
        uint8_t dib[40] = {40, 0, 0, 0};
        std::memcpy(dib + 4, &w, 4);
        std::memcpy(dib + 8, &h, 4);
        dib[12] = 1;
        dib[14] = 32;
        std::fwrite(bm, 1, 14, f);
        std::fwrite(dib, 1, 40, f);
        std::fwrite(bgr.data(), 1, bgr.size(), f);
        std::fclose(f);
        return true;
    };
    if (argc > 1 && !write_bmp(argv[1], px, overlay::kPanelWidth, overlay::kPanelHeight)) return 1;
    if (argc > 2 && !write_bmp(argv[2], page, overlay::kSettingsWidth, overlay::kSettingsHeight)) return 1;
    return 0;
}
