#include "overlay_render.h"

#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstring>

namespace ulnk::overlay {
namespace {

// The logo's colours: a near-black tile and a blue that runs from vivid to soft.
constexpr COLORREF kPanel = RGB(24, 24, 27), kTile = RGB(34, 34, 38), kText = RGB(245, 246, 250), kDim = RGB(128, 132, 146),
                   kBlue = RGB(10, 132, 255), kBlueSoft = RGB(91, 155, 232), kWarn = RGB(255, 159, 10), kBad = RGB(255, 99, 88);

HFONT make_font(int height, int weight) {
    return CreateFontW(-height, 0, 0, 0, weight, FALSE, FALSE, FALSE, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                       CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, DEFAULT_PITCH | FF_DONTCARE, L"Segoe UI");
}

void text(HDC dc, int x, int y, const wchar_t* s, COLORREF color, UINT align = TA_LEFT) {
    SetTextColor(dc, color);
    SetTextAlign(dc, align | TA_TOP);
    TextOutW(dc, x, y, s, int(wcslen(s)));
}

void fill(HDC dc, int x, int y, int w, int h, COLORREF c) {
    HBRUSH b = CreateSolidBrush(c);
    RECT r{x, y, x + w, y + h};
    FillRect(dc, &r, b);
    DeleteObject(b);
}

void round_fill(HDC dc, int x, int y, int w, int h, int radius, COLORREF c) {
    HBRUSH b = CreateSolidBrush(c);
    HPEN p = CreatePen(PS_SOLID, 1, c);
    HGDIOBJ ob = SelectObject(dc, b), op = SelectObject(dc, p);
    RoundRect(dc, x, y, x + w, y + h, radius, radius);
    SelectObject(dc, ob);
    SelectObject(dc, op);
    DeleteObject(b);
    DeleteObject(p);
}

COLORREF mix(COLORREF a, COLORREF b, float t) {
    t = std::clamp(t, 0.f, 1.f);
    return RGB(int(GetRValue(a) + (GetRValue(b) - GetRValue(a)) * t), int(GetGValue(a) + (GetGValue(b) - GetGValue(a)) * t),
               int(GetBValue(a) + (GetBValue(b) - GetBValue(a)) * t));
}

// One big number with its unit underneath, on a soft tile.
void tile(HDC dc, int x, int y, int w, int h, const wchar_t* number, const wchar_t* unit, COLORREF color, HFONT big, HFONT body) {
    round_fill(dc, x, y, w, h, 22, kTile);
    SelectObject(dc, big);
    text(dc, x + 18, y + 12, number, color);
    SelectObject(dc, body);
    text(dc, x + 18, y + h - 30, unit, kDim);
}

// Bit rate over time: a blue line over a fading fill, with the target as a faint dotted line.
void area_chart(HDC dc, int x, int y, int w, int h, const float* values, int count, float target) {
    round_fill(dc, x, y, w, h, 22, kTile);
    const int px0 = x + 18, py0 = y + 38, pw = w - 36, ph = h - 52;
    float top = target > 0 ? target : 1.f;
    for (int i = 0; i < count; ++i) top = std::max(top, values[i]);
    top *= 1.12f;
    auto sx = [&](int i) { return px0 + i * (pw - 1) / std::max(1, count - 1); };
    auto sy = [&](float v) { return py0 + ph - int(float(ph) * std::min(v, top) / top); };
    for (int i = 0; i + 1 < count; ++i) {  // fill under the line, column by column
        for (int cx = sx(i); cx < sx(i + 1) + 1; ++cx) {
            const float f = float(cx - sx(i)) / float(std::max(1, sx(i + 1) - sx(i)));
            const int top_y = sy(values[i] + (values[i + 1] - values[i]) * f);
            for (int cy = top_y; cy < py0 + ph; cy += 1) {
                const float depth = float(cy - top_y) / float(std::max(1, py0 + ph - top_y));
                SetPixelV(dc, cx, cy, mix(mix(kTile, kBlue, 0.30f), kTile, depth));
            }
        }
    }
    if (target > 0) {
        HPEN dot = CreatePen(PS_DOT, 1, RGB(70, 72, 82));
        HGDIOBJ old = SelectObject(dc, dot);
        MoveToEx(dc, px0, sy(target), nullptr);
        LineTo(dc, px0 + pw, sy(target));
        SelectObject(dc, old);
        DeleteObject(dot);
    }
    HPEN line = CreatePen(PS_SOLID, 3, kBlue);
    HGDIOBJ old = SelectObject(dc, line);
    for (int i = 0; i < count; ++i) {
        if (i == 0) MoveToEx(dc, sx(i), sy(values[i]), nullptr);
        else LineTo(dc, sx(i), sy(values[i]));
    }
    SelectObject(dc, old);
    DeleteObject(line);
}

}  // namespace

void render_panel(const stats::Shared& s, uint8_t* rgba) {
    const int W = kPanelWidth, H = kPanelHeight;
    BITMAPINFO bi{};
    bi.bmiHeader.biSize = sizeof(bi.bmiHeader);
    bi.bmiHeader.biWidth = W;
    bi.bmiHeader.biHeight = -H;  // top-down
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;
    void* bits = nullptr;
    HDC screen = GetDC(nullptr);
    HDC dc = CreateCompatibleDC(screen);
    HBITMAP dib = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &bits, nullptr, 0);
    ReleaseDC(nullptr, screen);
    HGDIOBJ old_bitmap = SelectObject(dc, dib);
    SetBkMode(dc, TRANSPARENT);

    fill(dc, 0, 0, W, H, kPanel);
    HFONT title = make_font(24, FW_SEMIBOLD), big = make_font(42, FW_SEMIBOLD), body = make_font(16, FW_NORMAL),
          label = make_font(15, FW_NORMAL);
    HGDIOBJ old_font = SelectObject(dc, title);

    // Header: the name, and whether the server is connected.
    text(dc, 32, 24, L"Unlink", kText);
    SelectObject(dc, body);
    text(dc, W - 32, 30, s.connected ? L"connected" : L"waiting for the server", s.connected ? kBlueSoft : kBad, TA_RIGHT);

    // Four numbers.
    const int gap = 14, tw = (W - 64 - 3 * gap) / 4, ty = 76, th = 104;
    wchar_t n[32];
    const bool slow = s.present_fps + 3 < float(s.fps_target);
    std::swprintf(n, 32, L"%.0f", s.present_fps);
    tile(dc, 32, ty, tw, th, n, L"frames per second", slow ? kWarn : kText, big, body);
    std::swprintf(n, 32, L"%.0f", s.mbps);
    tile(dc, 32 + (tw + gap), ty, tw, th, n, L"Mb/s", kText, big, body);
    std::swprintf(n, 32, L"%.1f", s.encode_ms);
    tile(dc, 32 + 2 * (tw + gap), ty, tw, th, n, L"ms to encode", s.encode_ms > 8 ? kBad : kText, big, body);
    std::swprintf(n, 32, L"%.0f", s.pose_age_ms);
    tile(dc, 32 + 3 * (tw + gap), ty, tw, th, n, L"ms pose age", kText, big, body);

    // Bit rate, last 90 seconds.
    area_chart(dc, 32, ty + th + gap, W - 64, 128, s.mbps_history, stats::kHistory, s.bitrate_target_kbps / 1000.f);
    SelectObject(dc, label);
    text(dc, 52, ty + th + gap + 10, L"Bit rate, last 90 seconds", kDim);

    // Where the time goes (medians and the slow 5%), once the server has measured some pictures.
    wchar_t lat[200];
    if (s.latency_samples == 0) {
        std::swprintf(lat, 200, L"Latency: measuring...");
    } else {
        std::swprintf(lat, 200, L"Latency (median / slow 5%%):  %.1f / %.1f ms to the wire   |   encode %.1f / %.1f   |   server %.1f / %.1f",
                      double(s.latency_total_p50_ms), double(s.latency_total_p95_ms), double(s.latency_encode_p50_ms),
                      double(s.latency_encode_p95_ms), double(s.latency_server_p50_ms), double(s.latency_server_p95_ms));
    }
    text(dc, 32, H - 68, lat, s.latency_samples && s.latency_total_p95_ms > 30.f ? kWarn : kDim);

    // One quiet line of facts.
    wchar_t foot[200];
    std::swprintf(foot, 200, L"%.0f x %.0f per eye   |   %.0f fps, %.0f Mb/s target   |   %hs   |   %.0f dropped",
                  double(s.eye_w), double(s.eye_h), double(s.fps_target), s.bitrate_target_kbps / 1000.0,
                  s.encoder[0] ? s.encoder : "no encoder", double(s.dropped));
    text(dc, 32, H - 38, foot, kDim);

    GdiFlush();
    const uint8_t* src = static_cast<const uint8_t*>(bits);
    const int radius = 30;  // rounded outer corners, like the logo's tile
    for (int y = 0; y < H; ++y) {
        for (int x = 0; x < W; ++x) {
            const int i = y * W + x;
            rgba[i * 4 + 0] = src[i * 4 + 2];
            rgba[i * 4 + 1] = src[i * 4 + 1];
            rgba[i * 4 + 2] = src[i * 4 + 0];
            float a = 1.f;
            const int cx = x < radius ? radius - x : (x >= W - radius ? x - (W - radius - 1) : 0);
            const int cy = y < radius ? radius - y : (y >= H - radius ? y - (H - radius - 1) : 0);
            if (cx > 0 && cy > 0) {
                const float d = std::sqrt(float(cx * cx + cy * cy));
                a = std::clamp(float(radius) + 0.5f - d, 0.f, 1.f);
            }
            rgba[i * 4 + 3] = uint8_t(a * 255.f);
        }
    }
    SelectObject(dc, old_font);
    SelectObject(dc, old_bitmap);
    DeleteObject(title);
    DeleteObject(big);
    DeleteObject(body);
    DeleteObject(label);
    DeleteObject(dib);
    DeleteDC(dc);
}

}  // namespace ulnk::overlay
