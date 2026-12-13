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

// Read only: the driver owns the numbers.
const ulnk::stats::Shared* open_stats(HANDLE& map) {
    map = OpenFileMappingW(FILE_MAP_READ, FALSE, ulnk::stats::kMappingName);
    if (!map) return nullptr;
    return static_cast<const ulnk::stats::Shared*>(MapViewOfFile(map, FILE_MAP_READ, 0, 0, sizeof(ulnk::stats::Shared)));
}

}  // namespace

int WINAPI wWinMain(HINSTANCE, HINSTANCE, PWSTR, int) {
    const std::wstring bin = find_runtime_bin();
    if (!bin.empty()) SetDllDirectoryW(bin.c_str());

    HANDLE map = nullptr;
    const ulnk::stats::Shared* stats = nullptr;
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
