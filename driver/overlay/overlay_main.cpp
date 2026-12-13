// unlink_overlay: draws the performance panel in VR while the driver's shared stats say to.
// Started and stopped by the driver. A SteamVR overlay application (openvr.h, client API).
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

#include <cstdio>
#include <cstring>
#include <fstream>
#include <sstream>
#include <string>
#include <vector>

#include "openvr.h"
#include "overlay_render.h"
#include "stats/shared_stats.h"

namespace {

// openvr_api.dll lives in SteamVR's runtime folder, named by the user's openvrpaths.vrpath.
// The import is delay-loaded so this can be added to the DLL search path first.
std::wstring find_runtime_bin() {
    wchar_t local[MAX_PATH];
    if (!GetEnvironmentVariableW(L"LOCALAPPDATA", local, MAX_PATH)) return L"";
    std::wstring path = std::wstring(local) + L"\\openvr\\openvrpaths.vrpath";
    std::ifstream in(path.c_str(), std::ios::binary);
    std::stringstream buf;
    buf << in.rdbuf();
    const std::string json = buf.str();
    const size_t key = json.find("\"runtime\"");
    if (key == std::string::npos) return L"";
    const size_t open = json.find('"', json.find('[', key));
    const size_t close = json.find('"', open + 1);
    if (open == std::string::npos || close == std::string::npos) return L"";
    std::string dir;
    for (size_t i = open + 1; i < close; ++i) {
        if (json[i] == '\\' && i + 1 < close) ++i;  // JSON escape
        dir += json[i];
    }
    const int n = MultiByteToWideChar(CP_UTF8, 0, dir.c_str(), -1, nullptr, 0);
    if (n <= 1) return L"";
    std::wstring wide(size_t(n - 1), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, dir.c_str(), -1, wide.data(), n);
    return wide + L"\\bin\\win64";
}

// Opened for writing: the dashboard page edits `tuning` and `show`.
ulnk::stats::Shared* open_stats(HANDLE& map) {
    map = OpenFileMappingW(FILE_MAP_ALL_ACCESS, FALSE, ulnk::stats::kMappingName);
    if (!map) return nullptr;
    return static_cast<ulnk::stats::Shared*>(MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(ulnk::stats::Shared)));
}

// Keeps the edited values for the next SteamVR start (the driver reads these keys at startup).
void save_tuning(const ulnk::stats::Tuning& t) {
    auto* settings = vr::VRSettings();
    if (!settings) return;
    settings->SetFloat("driver_unlink", "render_pose_age_ms", t.render_pose_age_ms);
    settings->SetFloat("driver_unlink", "head_prediction_gain", t.head_prediction_gain);
    settings->SetFloat("driver_unlink", "controller_prediction_gain", t.controller_prediction_gain);
    settings->SetFloat("driver_unlink", "floor_offset_m", t.floor_offset_m);
}

}  // namespace

int WINAPI wWinMain(HINSTANCE, HINSTANCE, PWSTR, int) {
    const std::wstring bin = find_runtime_bin();
    if (!bin.empty()) SetDllDirectoryW(bin.c_str());

    HANDLE map = nullptr;
    ulnk::stats::Shared* stats = nullptr;
    vr::IVRSystem* system = nullptr;
    // The driver starts this while SteamVR is still loading: keep trying until it is ready. The
    // driver's job object ends this process when SteamVR exits.
    for (;;) {
        if (!stats) stats = open_stats(map);
        if (stats && stats->magic == ulnk::stats::kMagic && !system) {
            vr::EVRInitError err = vr::VRInitError_None;
            system = vr::VR_Init(&err, vr::VRApplication_Overlay);
            if (err != vr::VRInitError_None) system = nullptr;
        }
        if (system) break;
        Sleep(2000);
    }

    vr::VROverlayHandle_t handle = vr::k_ulOverlayHandleInvalid;
    if (vr::VROverlay()->CreateOverlay("unlink.performance", "Unlink performance", &handle) != vr::VROverlayError_None) {
        vr::VR_Shutdown();
        return 1;
    }
    vr::VROverlay()->SetOverlayWidthInMeters(handle, 0.62f);
    vr::VROverlay()->SetOverlayAlpha(handle, 0.97f);
    vr::HmdMatrix34_t pose = {{{1, 0, 0, 0.f}, {0, 1, 0, -0.05f}, {0, 0, 1, -0.85f}}};  // in front, a little low
    vr::VROverlay()->SetOverlayTransformTrackedDeviceRelative(handle, vr::k_unTrackedDeviceIndex_Hmd, &pose);

    // The Unlink page in the SteamVR dashboard: buttons that edit the live tuning values.
    vr::VROverlayHandle_t dash = vr::k_ulOverlayHandleInvalid, dash_thumb = vr::k_ulOverlayHandleInvalid;
    if (vr::VROverlay()->CreateDashboardOverlay("unlink.settings", "Unlink", &dash, &dash_thumb) == vr::VROverlayError_None) {
        vr::VROverlay()->SetOverlayWidthInMeters(dash, 1.8f);
        vr::VROverlay()->SetOverlayInputMethod(dash, vr::VROverlayInputMethod_Mouse);
        const vr::HmdVector2_t scale = {{float(ulnk::overlay::kSettingsWidth), float(ulnk::overlay::kSettingsHeight)}};
        vr::VROverlay()->SetOverlayMouseScale(dash, &scale);
        std::vector<uint8_t> icon(size_t(64) * 64 * 4);
        for (size_t i = 0; i < icon.size(); i += 4) {
            icon[i] = 64;
            icon[i + 1] = 201;
            icon[i + 2] = 177;
            icon[i + 3] = 255;
        }
        vr::VROverlay()->SetOverlayRaw(dash_thumb, icon.data(), 64, 64, 4);
    } else {
        dash = vr::k_ulOverlayHandleInvalid;
    }
    std::vector<uint8_t> settings_pixels(size_t(ulnk::overlay::kSettingsWidth) * ulnk::overlay::kSettingsHeight * 4);
    uint32_t drawn_revision = ~0u;
    bool drawn_connected = false;

    std::vector<uint8_t> pixels(size_t(ulnk::overlay::kPanelWidth) * ulnk::overlay::kPanelHeight * 4);
    bool visible = false;
    uint32_t last_sequence = ~0u;
    for (;;) {
        vr::VREvent_t event;
        bool quit = false;
        while (vr::VRSystem()->PollNextEvent(&event, sizeof(event)))
            if (event.eventType == vr::VREvent_Quit) quit = true;
        if (quit) {
            vr::VRSystem()->AcknowledgeQuit_Exiting();
            break;
        }
        if (dash != vr::k_ulOverlayHandleInvalid) {
            bool changed = false;
            vr::VREvent_t ev;
            while (vr::VROverlay()->PollNextOverlayEvent(dash, &ev, sizeof(ev))) {
                if (ev.eventType != vr::VREvent_MouseButtonDown || ev.data.mouse.button != vr::VRMouseButton_Left) continue;
                if (stats->tuning.revision == 0) continue;  // the driver has not published its values yet
                const auto action = ulnk::overlay::hit_test(ev.data.mouse.x, float(ulnk::overlay::kSettingsHeight) - ev.data.mouse.y);
                ulnk::stats::Tuning t = stats->tuning;
                uint32_t show = stats->show;
                if (ulnk::overlay::apply(action, t, show)) {
                    stats->show = show;
                    if (std::memcmp(&t.render_pose_age_ms, &stats->tuning.render_pose_age_ms, sizeof(float) * 4) != 0) {
                        std::memcpy(&stats->tuning.render_pose_age_ms, &t.render_pose_age_ms, sizeof(float) * 4);
                        stats->tuning.revision += 1;
                        save_tuning(t);
                    }
                    changed = true;
                }
            }
            if (vr::VROverlay()->IsOverlayVisible(dash) &&
                (changed || drawn_revision != stats->tuning.revision || drawn_connected != (stats->connected != 0))) {
                ulnk::stats::Shared snapshot = *stats;
                ulnk::overlay::render_settings(snapshot, settings_pixels.data());
                vr::VROverlay()->SetOverlayRaw(dash, settings_pixels.data(), ulnk::overlay::kSettingsWidth,
                                               ulnk::overlay::kSettingsHeight, 4);
                drawn_revision = snapshot.tuning.revision;
                drawn_connected = snapshot.connected != 0;
            }
        }
        const bool want = stats->show != 0;
        if (want && (!visible || stats->sequence != last_sequence)) {
            ulnk::stats::Shared snapshot = *stats;
            ulnk::overlay::render_panel(snapshot, pixels.data());
            vr::VROverlay()->SetOverlayRaw(handle, pixels.data(), ulnk::overlay::kPanelWidth, ulnk::overlay::kPanelHeight, 4);
            last_sequence = snapshot.sequence;
        }
        if (want != visible) {
            if (want) vr::VROverlay()->ShowOverlay(handle);
            else vr::VROverlay()->HideOverlay(handle);
            visible = want;
        }
        Sleep(100);
    }
    vr::VR_Shutdown();
    if (map) CloseHandle(map);
    return 0;
}
