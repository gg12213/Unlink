#include "overlay_render.h"

#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

#include <algorithm>
#include <cstdio>
#include <cstring>

namespace ulnk::overlay {
namespace {

constexpr COLORREF kPanel = RGB(16, 19, 27), kText = RGB(236, 240, 247), kDim = RGB(140, 150, 168),
                   kAccent = RGB(64, 201, 177), kAccent2 = RGB(246, 170, 74), kGrid = RGB(44, 50, 66),
                   kBad = RGB(238, 99, 99);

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

void chart(HDC dc, int x, int y, int w, int h, const float* values, int count, float target, COLORREF color,
           const wchar_t* title, const wchar_t* unit) {
    wchar_t head[96];
    std::swprintf(head, 96, L"%ls  %.0f %ls", title, count ? values[count - 1] : 0.f, unit);
    text(dc, x, y, head, kText);
    y += 26;
    h -= 26;
    fill(dc, x, y, w, h, RGB(22, 26, 37));
    float top = target > 0 ? target : 1.f;
    for (int i = 0; i < count; ++i) top = std::max(top, values[i]);
    top *= 1.15f;
    HPEN grid = CreatePen(PS_SOLID, 1, kGrid);
    HGDIOBJ old = SelectObject(dc, grid);
    for (int g = 1; g < 4; ++g) {
        const int gy = y + h - h * g / 4;
        MoveToEx(dc, x, gy, nullptr);
        LineTo(dc, x + w, gy);
    }
    if (target > 0) {  // the target as a dashed-looking dim line
        HPEN t = CreatePen(PS_DOT, 1, kDim);
        SelectObject(dc, t);
        const int ty = y + h - int(h * target / top);
        MoveToEx(dc, x, ty, nullptr);
        LineTo(dc, x + w, ty);
        SelectObject(dc, grid);
        DeleteObject(t);
    }
    HPEN line = CreatePen(PS_SOLID, 2, color);
    SelectObject(dc, line);
    for (int i = 0; i < count; ++i) {
        const int px = x + i * (w - 1) / std::max(1, count - 1);
        const int py = y + h - 2 - int((h - 4) * std::min(values[i], top) / top);
        if (i == 0) MoveToEx(dc, px, py, nullptr);
        else LineTo(dc, px, py);
    }
    SelectObject(dc, old);
    DeleteObject(line);
    DeleteObject(grid);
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
    fill(dc, 0, 0, W, 4, kAccent);
    HFONT title = make_font(26, FW_SEMIBOLD), label = make_font(18, FW_NORMAL), value = make_font(20, FW_SEMIBOLD);
    HGDIOBJ old_font = SelectObject(dc, title);
    text(dc, 24, 16, L"Unlink - performance", kText);
    SelectObject(dc, label);
    const wchar_t* state = s.connected ? L"connected to the server" : L"server not connected";
    text(dc, W - 24, 22, state, s.connected ? kAccent : kBad, TA_RIGHT);

    struct Row {
        const wchar_t* name;
        wchar_t text[64];
        COLORREF color;
    } rows[9] = {};
    auto set = [&](int i, const wchar_t* name, COLORREF c, const wchar_t* fmt, double a, double b = 0) {
        rows[i].name = name;
        rows[i].color = c;
        std::swprintf(rows[i].text, 64, fmt, a, b);
    };
    set(0, L"Frame rate", s.present_fps + 3 < float(s.fps_target) ? kBad : kText, L"%.0f / %.0f fps", s.present_fps, s.fps_target);
    set(1, L"Sent", kText, L"%.0f fps", s.sent_fps);
    set(2, L"Bit rate", kText, L"%.0f / %.0f Mb/s", s.mbps, s.bitrate_target_kbps / 1000.0);
    set(3, L"Picture size", kText, L"%.0f KB", s.frame_kb);
    set(4, L"Encode time", s.encode_ms > 8 ? kBad : kText, L"%.1f ms", s.encode_ms);
    set(5, L"Head pose age", kText, L"%.1f ms", s.pose_age_ms);
    set(6, L"Eye size", kText, L"%.0f x %.0f", s.eye_w, s.eye_h);
    set(7, L"Dropped", s.dropped ? kAccent2 : kText, L"%.0f pictures", double(s.dropped));
    set(8, L"Failed", s.failed ? kBad : kText, L"%.0f pictures", double(s.failed));
    for (int i = 0; i < 9; ++i) {
        const int y = 70 + i * 30;
        SelectObject(dc, label);
        text(dc, 24, y + 2, rows[i].name, kDim);
        SelectObject(dc, value);
        text(dc, 290, y, rows[i].text, rows[i].color, TA_RIGHT);
    }
    wchar_t enc[80];
    std::swprintf(enc, 80, L"%hs", s.encoder[0] ? s.encoder : "no encoder");
    SelectObject(dc, label);
    text(dc, 24, 70 + 9 * 30 + 4, enc, kDim);

    chart(dc, 330, 66, W - 330 - 24, 156, s.mbps_history, stats::kHistory, s.bitrate_target_kbps / 1000.f, kAccent,
          L"Bit rate", L"Mb/s");
    chart(dc, 330, 230, W - 330 - 24, 156, s.fps_history, stats::kHistory, float(s.fps_target), kAccent2, L"Frame rate",
          L"fps");
    SelectObject(dc, label);
    text(dc, 330, H - 30, L"last 90 seconds; dotted line is the target", kDim);
    text(dc, 24, H - 30, L"Meta button: close", kDim);

    GdiFlush();
    const uint8_t* src = static_cast<const uint8_t*>(bits);
    for (int i = 0; i < W * H; ++i) {  // BGRX -> RGBA, opaque
        rgba[i * 4 + 0] = src[i * 4 + 2];
        rgba[i * 4 + 1] = src[i * 4 + 1];
        rgba[i * 4 + 2] = src[i * 4 + 0];
        rgba[i * 4 + 3] = 255;
    }
    SelectObject(dc, old_font);
    SelectObject(dc, old_bitmap);
    DeleteObject(title);
    DeleteObject(label);
    DeleteObject(value);
    DeleteObject(dib);
    DeleteDC(dc);
}

}  // namespace ulnk::overlay
