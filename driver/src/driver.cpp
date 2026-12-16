// Unlink SteamVR driver: the OpenVR device model. It owns no network protocol of its own; the
// Unlink server (Rust) talks to the headset and this driver talks to the server over the
// loopback driver link (docs/driver-link.md). Capture and GPU encoding live in video/.
//
// Verification status: builds; the pure codec and pose math are unit tested. NOT yet loaded by
// SteamVR with this code, and never run against the server or a headset.
#include <Windows.h>

#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <memory>
#include <mutex>
#include <thread>

#include "device/pose_math.h"
#include "link/link_client.h"
#include "openvr_driver.h"
#include "stats/stats_writer.h"
#include "video/virtual_display.h"

namespace {

using ulnk::link::ControllerEntry;
using ulnk::link::LinkClient;
using ulnk::link::LinkSnapshot;
namespace dev = ulnk::device;

constexpr uint64_t kStaleNs = 500'000'000ULL;  // tracking older than this is "lost"

uint64_t steady_ns() {
    return uint64_t(std::chrono::duration_cast<std::chrono::nanoseconds>(
                        std::chrono::steady_clock::now().time_since_epoch())
                        .count());
}

void log(const char* message) { vr::VRDriverLog()->Log(message); }

// ---- HMD display geometry --------------------------------------------------------------

// Size of one eye's picture; the stream is both eyes side by side. Set from the driver settings
// before SteamVR asks (eye_width, eye_height).
uint32_t g_fps = 72;
// Time from SteamVR's idea of the display moment to light reaching the eyes: our encode, the
// network, the headset's decode. SteamVR extrapolates the controllers that far ahead (milliseconds).
float g_photon_ms = 25.f;
uint32_t g_eye_w = 960;
uint32_t g_eye_h = 1088;

// Placeholder geometry: not calibrated for any headset (see docs/steamvr/01-registration.md).
class Display final : public vr::IVRDisplayComponent {
public:
    void GetWindowBounds(int32_t* x, int32_t* y, uint32_t* w, uint32_t* h) override {
        *x = 0;
        *y = 0;
        *w = 2 * g_eye_w;
        *h = g_eye_h;
    }
    bool IsDisplayOnDesktop() override { return false; }
    bool IsDisplayRealDisplay() override { return false; }
    void GetRecommendedRenderTargetSize(uint32_t* w, uint32_t* h) override {
        *w = g_eye_w;
        *h = g_eye_h;
    }
    void GetEyeOutputViewport(vr::EVREye eye, uint32_t* x, uint32_t* y, uint32_t* w, uint32_t* h) override {
        *x = eye == vr::Eye_Left ? 0 : g_eye_w;
        *y = 0;
        *w = g_eye_w;
        *h = g_eye_h;
    }
    void GetProjectionRaw(vr::EVREye, float* l, float* r, float* t, float* b) override {
        // Quest 3 is about 110 by 96 degrees per eye (tangents 1.428 and 1.111). SteamVR renders a
        // little more than that (kOverscan) so the headset has picture to reproject into when the
        // head moves between render and display; otherwise the edges show. The server names the
        // same field of view to the headset (FrameInfo::STEAMVR_FOV): keep them equal.
        constexpr float kOverscan = 1.15f;
        *l = -1.428148f * kOverscan;
        *r = 1.428148f * kOverscan;
        *t = -1.110613f * kOverscan;
        *b = 1.110613f * kOverscan;
    }
    vr::DistortionCoordinates_t ComputeDistortion(vr::EVREye, float u, float v) override {
        vr::DistortionCoordinates_t out{};
        for (auto* channel : {out.rfRed, out.rfGreen, out.rfBlue}) {
            channel[0] = u;
            channel[1] = v;
        }
        return out;
    }
    bool ComputeInverseDistortion(vr::HmdVector2_t* out, vr::EVREye, uint32_t, float u, float v) override {
        out->v[0] = u;
        out->v[1] = v;
        return true;
    }
};

// ---- Devices -------------------------------------------------------------------------

class Device : public vr::ITrackedDeviceServerDriver {
public:
    uint32_t index() const { return index_.load(); }
    bool active() const { return index_.load() != vr::k_unTrackedDeviceIndexInvalid; }
    void EnterStandby() override {}
    void DebugRequest(const char*, char* response, uint32_t length) override {
        if (response && length) response[0] = '\0';
    }
    vr::DriverPose_t GetPose() override {
        std::lock_guard<std::mutex> lock(pose_mutex_);
        return pose_;
    }
    void Publish(const vr::DriverPose_t& pose) {
        if (!active()) return;
        {
            std::lock_guard<std::mutex> lock(pose_mutex_);
            pose_ = pose;
        }
        vr::VRServerDriverHost()->TrackedDevicePoseUpdated(index(), pose, sizeof(pose));
    }

protected:
    std::atomic<uint32_t> index_{vr::k_unTrackedDeviceIndexInvalid};
    std::mutex pose_mutex_;
    vr::DriverPose_t pose_ = dev::invalid_pose();
};

class Headset final : public Device {
public:
    vr::EVRInitError Activate(uint32_t index) override {
        index_ = index;
        auto c = vr::VRProperties()->TrackedDeviceToPropertyContainer(index);
        auto* p = vr::VRProperties();
        p->SetStringProperty(c, vr::Prop_TrackingSystemName_String, "Unlink");
        p->SetStringProperty(c, vr::Prop_ModelNumber_String, "Unlink Headset");
        p->SetStringProperty(c, vr::Prop_ManufacturerName_String, "Unlink");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceReady_String, "{oculus}/icons/quest_headset_ready.png");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceOff_String, "{oculus}/icons/quest_headset_off.png");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceSearching_String,
                             "{oculus}/icons/quest_headset_searching.gif");
        p->SetFloatProperty(c, vr::Prop_UserIpdMeters_Float, 0.064f);
        p->SetFloatProperty(c, vr::Prop_DisplayFrequency_Float, float(g_fps));
        p->SetFloatProperty(c, vr::Prop_SecondsFromVsyncToPhotons_Float, g_photon_ms / 1000.f);
        p->SetBoolProperty(c, vr::Prop_IsOnDesktop_Bool, false);
        log("Unlink headset activated.");
        return vr::VRInitError_None;
    }
    void Deactivate() override { index_ = vr::k_unTrackedDeviceIndexInvalid; }
    void* GetComponent(const char* name) override {
        return name && std::strcmp(name, vr::IVRDisplayComponent_Version) == 0 ? &display_ : nullptr;
    }

private:
    Display display_;
};

class Controller final : public Device {
public:
    explicit Controller(unsigned hand) : hand_(hand), mask_(hand == 0 ? dev::kLeftMask : dev::kRightMask) {}

    vr::EVRInitError Activate(uint32_t index) override {
        index_ = index;
        vr::EVRSettingsError err = vr::VRSettingsError_None;
        const char* key = hand_ == 0 ? "controller_pitch_left_degrees" : "controller_pitch_right_degrees";
        const float pitch = vr::VRSettings()->GetFloat("driver_unlink", key, &err);
        pitch_ = err == vr::VRSettingsError_None && std::isfinite(pitch) && std::fabs(pitch) <= 180 ? pitch : 0.0;

        auto* p = vr::VRProperties();
        auto c = p->TrackedDeviceToPropertyContainer(index);
        const bool left = hand_ == 0;
        p->SetStringProperty(c, vr::Prop_TrackingSystemName_String, "Unlink");
        // Present as a Touch controller so games find their default bindings (an unknown
        // controller type has none, which left Beat Saber without controllers). The input profile
        // comes from SteamVR's own Oculus driver.
        p->SetStringProperty(c, vr::Prop_ModelNumber_String,
                             left ? "Oculus Quest2 (Left Controller)" : "Oculus Quest2 (Right Controller)");
        p->SetStringProperty(c, vr::Prop_ManufacturerName_String, "Oculus");
        p->SetStringProperty(c, vr::Prop_ControllerType_String, "oculus_touch");
        p->SetStringProperty(c, vr::Prop_RenderModelName_String,
                             left ? "oculus_quest_plus_controller_left" : "oculus_quest_plus_controller_right");
        p->SetStringProperty(c, vr::Prop_InputProfilePath_String, "{oculus}/input/touch_profile.json");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceReady_String,
                             left ? "{oculus}/icons/rifts_left_controller_ready.png"
                                  : "{oculus}/icons/rifts_right_controller_ready.png");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceOff_String,
                             left ? "{oculus}/icons/rifts_left_controller_off.png"
                                  : "{oculus}/icons/rifts_right_controller_off.png");
        p->SetStringProperty(c, vr::Prop_NamedIconPathDeviceSearching_String,
                             left ? "{oculus}/icons/rifts_left_controller_searching.gif"
                                  : "{oculus}/icons/rifts_right_controller_searching.gif");
        p->SetInt32Property(c, vr::Prop_ControllerRoleHint_Int32,
                            left ? vr::TrackedControllerRole_LeftHand : vr::TrackedControllerRole_RightHand);

        auto* in = vr::VRDriverInput();
        in->CreateHapticComponent(c, "/output/haptic", &haptic_);
        in->CreateBooleanComponent(c, left ? "/input/x/click" : "/input/a/click", &first_);
        in->CreateBooleanComponent(c, left ? "/input/y/click" : "/input/b/click", &second_);
        in->CreateBooleanComponent(c, "/input/joystick/click", &stick_click_);
        if (left) in->CreateBooleanComponent(c, "/input/application_menu/click", &menu_);
        // The Meta button (and the left menu button) open the SteamVR dashboard.
        in->CreateBooleanComponent(c, "/input/system/click", &system_);
        in->CreateBooleanComponent(c, "/input/grip/click", &grip_click_);
        in->CreateScalarComponent(c, "/input/joystick/x", &stick_x_, vr::VRScalarType_Absolute,
                                  vr::VRScalarUnits_NormalizedTwoSided);
        in->CreateScalarComponent(c, "/input/joystick/y", &stick_y_, vr::VRScalarType_Absolute,
                                  vr::VRScalarUnits_NormalizedTwoSided);
        in->CreateScalarComponent(c, "/input/grip/value", &grip_, vr::VRScalarType_Absolute,
                                  vr::VRScalarUnits_NormalizedOneSided);
        in->CreateScalarComponent(c, "/input/trigger/value", &trigger_value_, vr::VRScalarType_Absolute,
                                  vr::VRScalarUnits_NormalizedOneSided);
        in->CreateBooleanComponent(c, "/input/trigger/click", &trigger_click_);
        in->CreateBooleanComponent(c, "/input/trigger/touch", &trigger_touch_);
        log(left ? "Unlink left controller activated." : "Unlink right controller activated.");
        return vr::VRInitError_None;
    }
    void Deactivate() override {
        index_ = vr::k_unTrackedDeviceIndexInvalid;
        haptic_ = first_ = second_ = stick_click_ = menu_ = stick_x_ = stick_y_ = grip_ = trigger_value_ =
            trigger_click_ = trigger_touch_ = system_ = grip_click_ = vr::k_ulInvalidInputComponentHandle;
    }
    void* GetComponent(const char*) override { return nullptr; }

    bool matches_haptic(vr::VRInputComponentHandle_t h) const {
        return haptic_ != vr::k_ulInvalidInputComponentHandle && haptic_ == h;
    }
    double pitch() const { return pitch_; }

    // Writes input only when a value changed, so SteamVR is not flooded at the tracking rate.
    void update_input(const ControllerEntry& e) {
        if (!active()) return;
        auto* in = vr::VRDriverInput();
        auto set_bool = [&](vr::VRInputComponentHandle_t h, bool& last, bool now) {
            if (h == vr::k_ulInvalidInputComponentHandle || last == now) return;
            in->UpdateBooleanComponent(h, now, 0);
            last = now;
        };
        auto set_scalar = [&](vr::VRInputComponentHandle_t h, float& last, float now) {
            if (h == vr::k_ulInvalidInputComponentHandle || last == now) return;
            in->UpdateScalarComponent(h, now, 0);
            last = now;
        };
        if (e.pressed != last_pressed_) {
            last_pressed_ = e.pressed;
            char line[96];
            std::snprintf(line, sizeof(line), "Unlink input %s pressed=0x%08x", hand_ == 0 ? "left" : "right", e.pressed);
            log(line);
        }
        set_bool(first_, v_first_, (e.pressed & mask_.first) != 0);
        set_bool(second_, v_second_, (e.pressed & mask_.second) != 0);
        set_bool(stick_click_, v_stick_click_, (e.pressed & mask_.stick) != 0);
        if (mask_.menu) set_bool(menu_, v_menu_, (e.pressed & mask_.menu) != 0);
        if (mask_.system) set_bool(system_, v_system_, (e.pressed & mask_.system) != 0);
        set_bool(grip_click_, v_grip_click_, e.grip >= (v_grip_click_ ? 0.7f : 0.85f));
        set_scalar(stick_x_, v_stick_x_, e.stick_x);
        set_scalar(stick_y_, v_stick_y_, e.stick_y);
        set_scalar(grip_, v_grip_, e.grip);
        set_scalar(trigger_value_, v_trigger_, e.trigger);
        set_bool(trigger_click_, v_trigger_click_, dev::trigger_click(v_trigger_click_, e.trigger));
        set_bool(trigger_touch_, v_trigger_touch_, e.trigger > 0.02f);
    }
    void release_input() { update_input(ControllerEntry{}); }
    bool meta_down() const { return mask_.meta && (last_pressed_ & mask_.meta) != 0; }

private:
    unsigned hand_;
    dev::HandMask mask_;
    double pitch_ = 0.0;
    uint32_t last_pressed_ = 0;
    vr::VRInputComponentHandle_t haptic_ = vr::k_ulInvalidInputComponentHandle, first_ = haptic_,
                                 second_ = haptic_, stick_click_ = haptic_, menu_ = haptic_,
                                 stick_x_ = haptic_, stick_y_ = haptic_, grip_ = haptic_,
                                 trigger_value_ = haptic_, trigger_click_ = haptic_,
                                 trigger_touch_ = haptic_, system_ = haptic_, grip_click_ = haptic_;
    bool v_first_ = false, v_second_ = false, v_stick_click_ = false, v_menu_ = false,
         v_trigger_click_ = false, v_trigger_touch_ = false, v_system_ = false, v_grip_click_ = false;
    float v_stick_x_ = 0, v_stick_y_ = 0, v_grip_ = 0, v_trigger_ = 0;
};

// The display redirect device only carries the virtual display component.
class Redirect final : public vr::ITrackedDeviceServerDriver {
public:
    explicit Redirect(ulnk::video::VirtualDisplay& display, uint64_t luid) : display_(display), luid_(luid) {}
    vr::EVRInitError Activate(uint32_t index) override {
        auto c = vr::VRProperties()->TrackedDeviceToPropertyContainer(index);
        vr::VRProperties()->SetStringProperty(c, vr::Prop_ModelNumber_String, "Unlink display redirect");
        vr::VRProperties()->SetUint64Property(c, vr::Prop_GraphicsAdapterLuid_Uint64, luid_);
        log("Unlink display redirect activated.");
        return vr::VRInitError_None;
    }
    void Deactivate() override {}
    void EnterStandby() override {}
    void* GetComponent(const char* name) override {
        return name && std::strcmp(name, vr::IVRVirtualDisplay_Version) == 0 ? &display_ : nullptr;
    }
    void DebugRequest(const char*, char* response, uint32_t length) override {
        if (response && length) response[0] = '\0';
    }
    vr::DriverPose_t GetPose() override {
        vr::DriverPose_t p = dev::invalid_pose();
        p.deviceIsConnected = p.poseIsValid = true;
        p.result = vr::TrackingResult_Running_OK;
        return p;
    }

private:
    ulnk::video::VirtualDisplay& display_;
    uint64_t luid_;
};

// ---- Provider ------------------------------------------------------------------------

class Provider final : public vr::IServerTrackedDeviceProvider {
public:
    vr::EVRInitError Init(vr::IVRDriverContext* context) override {
        VR_INIT_SERVER_DRIVER_CONTEXT(context);
        // Stay out of the way when no Unlink server is running (and when a real headset is up).
        if (!ulnk::link::server_advertised()) {
            log("Unlink idle: no Unlink server is running.");
            return vr::VRInitError_None;
        }
        vr::TrackedDevicePose_t hmd{};
        vr::VRServerDriverHost()->GetRawTrackedDevicePoses(0, &hmd, 1);
        if (hmd.bDeviceIsConnected) {
            log("Unlink idle: another headset is active.");
            return vr::VRInitError_None;
        }

        uint32_t fps = uint32_t(vr::VRSettings()->GetInt32("driver_unlink", "fps"));
        if (fps < 30 || fps > 144) fps = 72;
        uint32_t mbps = uint32_t(vr::VRSettings()->GetInt32("driver_unlink", "bitrate_mbps"));
        if (mbps < 5 || mbps > 500) mbps = 100;
        fps_ = fps;
        g_fps = fps;
        mbps_ = mbps;

        {
            // Picture size per eye, rounded to the encoder's 16-pixel blocks. The headset's panel is
            // 2064x2208 per eye; larger pictures cost GPU time and need predicted frames to fit the
            // 262,140-byte frame limit.
            int ew = vr::VRSettings()->GetInt32("driver_unlink", "eye_width");
            int eh = vr::VRSettings()->GetInt32("driver_unlink", "eye_height");
            if (ew < 640 || ew > 4096) ew = 960;
            if (eh < 640 || eh > 4096) eh = 1088;
            g_eye_w = uint32_t(ew + 8) / 16 * 16;
            g_eye_h = uint32_t(eh + 8) / 16 * 16;
        }
        // Negative means automatic: the app renders for about one frame after it asks for its pose,
        // and the compositor takes a few milliseconds more before Present.
        {
            const float age = setting_float("render_pose_age_ms", -1.f, -1.f, 100.f);
            render_pose_age_ms_.store(age >= 0.f ? age : 1000.f / float(fps) + 4.f);
        }
        exact_pose_ = setting_float("exact_pose", 1.f, 0.f, 1.f) > 0.5f;
        g_photon_ms = setting_float("photon_latency_ms", 25.f, 0.f, 100.f);
        render_lead_ms_ = setting_float("render_lead_ms", 0.f, 0.f, 60.f);
        floor_offset_ = setting_float("floor_offset_m", 1.6f, -3.f, 3.f);
        floor_from_headset_ = setting_float("floor_from_headset", 1.f, 0.f, 1.f) > 0.5f;
        // Prediction. SteamVR extrapolates each pose from its timestamp to the moment of display
        // using the velocities given here, so noisy or too-large velocities overshoot. All of these
        // can be tuned in the driver settings; 0 gain turns prediction off.
        controller_gain_ = setting_float("controller_prediction_gain", 0.8f, 0.f, 2.f);
        // Deliberately not the old "head_prediction_gain" key: an earlier tuning panel saved that
        // one into people's SteamVR settings, where it overrode the default and shook the head.
        head_gain_ = setting_float("head_prediction", 0.f, 0.f, 2.f);
        age_compensation_ = setting_float("pose_age_compensation", 1.0f, 0.f, 1.f);
        const double alpha = setting_float("velocity_smoothing", 0.4f, 0.05f, 1.f);
        head_motion_.set_alpha(alpha);
        left_motion_.set_alpha(alpha);
        right_motion_.set_alpha(alpha);
        link_.start();
        display_ = std::make_unique<ulnk::video::VirtualDisplay>(
            link_, [this](uint64_t extra_age_ns) { return head_for_frame(extra_age_ns); }, fps, mbps * 1000, [](const char* m) { log(m); });
        {
            // 1 keeps every picture a keyframe (verified); 0 allows predicted pictures, far more
            // efficient but unverified against the headset. min_qp is the quality floor that keeps
            // single pictures inside the frame limit.
            const int intra = vr::VRSettings()->GetInt32("driver_unlink", "intra_only");
            int qp = vr::VRSettings()->GetInt32("driver_unlink", "min_qp");
            if (qp < 0 || qp > 51) qp = 36;
            display_->set_encoder_options(intra != 0, uint32_t(qp));
        }
        uint64_t luid = 0;
        if (!display_->Prepare(luid)) {
            log("Unlink display preparation failed.");
            display_.reset();
            link_.stop();
            return vr::VRInitError_Driver_Failed;
        }
        if (stats_.start()) {
            HMODULE self = nullptr;
            GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                               reinterpret_cast<LPCWSTR>(&steady_ns), &self);
            stats_.launch_overlay(self);
        }
        redirect_ = std::make_unique<Redirect>(*display_, luid);
        // The redirect is registered before the headset, as the prototype required.
        if (!vr::VRServerDriverHost()->TrackedDeviceAdded("unlink-display-redirect",
                                                         vr::TrackedDeviceClass_DisplayRedirect, redirect_.get()))
            log("Unlink display redirect registration failed.");
        if (!vr::VRServerDriverHost()->TrackedDeviceAdded("unlink-hmd", vr::TrackedDeviceClass_HMD, &headset_)) {
            log("Unlink headset registration failed.");
            return vr::VRInitError_Driver_Failed;
        }
        vr::VRServerDriverHost()->TrackedDeviceAdded("unlink-controller-left", vr::TrackedDeviceClass_Controller, &left_);
        vr::VRServerDriverHost()->TrackedDeviceAdded("unlink-controller-right", vr::TrackedDeviceClass_Controller, &right_);
        running_ = true;
        pose_thread_ = std::thread(&Provider::pose_loop, this);
        log("Unlink provider loaded.");
        return vr::VRInitError_None;
    }

    void Cleanup() override {
        running_ = false;
        if (pose_thread_.joinable()) pose_thread_.join();
        redirect_.reset();
        display_.reset();
        stats_.stop();
        link_.stop();
        VR_CLEANUP_SERVER_DRIVER_CONTEXT();
    }
    const char* const* GetInterfaceVersions() override { return vr::k_InterfaceVersions; }

    void RunFrame() override {
        vr::VREvent_t event{};
        while (vr::VRServerDriverHost()->PollNextEvent(&event, sizeof(event))) {
            if (event.eventType != vr::VREvent_Input_HapticVibration) continue;
            const auto& h = event.data.hapticVibration;
            ulnk::link::HapticMsg msg;
            msg.duration_s = h.fDurationSeconds;
            msg.frequency_hz = h.fFrequency;
            msg.amplitude = h.fAmplitude;
            if (left_.matches_haptic(h.componentHandle)) msg.device = 0;
            else if (right_.matches_haptic(h.componentHandle)) msg.device = 1;
            else continue;
            link_.send_haptic(msg);
        }
        report();
        publish_stats();
    }
    bool ShouldBlockStandbyMode() override { return false; }
    void EnterStandby() override {}
    void LeaveStandby() override {}

private:
    // The head pose of the picture being presented, echoed with it so the headset can reproject.
    // SteamVR's newest frame timing entry belongs to that picture and holds the pose the app
    // rendered with (checked against a test app that encodes its frame number in the picture);
    // RenderMatch turns that back into the headset sample it came from.
    // The estimate from `render_pose_age_ms` is only the fallback.
    ulnk::link::HeadEntry head_for_frame(uint64_t extra_age_ns) {
        vr::Compositor_FrameTiming timing{};
        timing.m_nSize = sizeof(timing);
        const bool have_timing = exact_pose_ && vr::VRServerDriverHost()->GetFrameTimings(&timing, 1) >= 1 &&
                                 timing.m_HmdPose.bPoseIsValid;
        std::lock_guard<std::mutex> lock(head_mutex_);
        if (have_timing && head_.valid) {
            const int64_t now = int64_t(steady_ns());
            const int64_t expected = now - int64_t(1e9 / double(g_fps)) - 4'000'000;
            ulnk::link::HeadEntry rendered;
            switch (match_.match(history_, timing.m_HmdPose.mDeviceToAbsoluteTracking, now, expected, rendered)) {
                case dev::RenderMatch::Result::kExact: ++exact_frames_; return rendered;
                case dev::RenderMatch::Result::kClose: ++close_frames_; return rendered;
                case dev::RenderMatch::Result::kNone: break;
            }
        }
        ++estimated_frames_;
        // The pose from `render_pose_age_ms` ago: SteamVR picked the pose it rendered with before
        // the picture reached Present. Tunable (driver settings) because it is measured by eye.
        const int64_t age = int64_t(double(render_pose_age_ms_.load()) * 1e6) + int64_t(extra_age_ns);
        const int64_t lead = int64_t(double(render_lead_ms_) * 1e6);
        const auto entry = history_.predicted(int64_t(steady_ns()) - age, lead, head_gain_);
        return entry.valid ? entry : head_;
    }

    // Raises the tracking origin from eye level to the floor and adds velocities for prediction.
    vr::DriverPose_t shape_controller(const ControllerEntry& c, const ulnk::link::TrackingMsg& t, int64_t held,
                                      double pitch, dev::Motion& motion) {
        auto pose = shape(dev::to_driver_pose(c.pose, c.pose_valid, dev::controller_age_ns(t.age_ns, t.head, c), held, pitch),
                          motion, c.pose.time_ns, c.pose_valid, controller_gain_);
        if (c.pose_valid && c.velocity_valid) {
            // The headset's own velocities. Differencing positions is far noisier, the left
            // controller's especially.
            for (int i = 0; i < 3; ++i) {
                pose.vecVelocity[i] = double(c.linear[i]) * controller_gain_;
                pose.vecAngularVelocity[i] = double(c.angular[i]) * controller_gain_;
            }
        }
        return pose;
    }

    vr::DriverPose_t shape(vr::DriverPose_t pose, dev::Motion& motion, int64_t time_ns, bool valid, float gain) {
        if (!valid) {
            motion.reset();
            return pose;
        }
        pose.vecPosition[1] += floor_offset_;
        motion.apply(pose, time_ns);
        for (int i = 0; i < 3; ++i) {
            pose.vecVelocity[i] *= gain;
            pose.vecAngularVelocity[i] *= gain;
        }
        pose.poseTimeOffset *= age_compensation_;
        return pose;
    }

    static float setting_float(const char* key, float fallback, float lo, float hi) {
        vr::EVRSettingsError err = vr::VRSettingsError_None;
        const float v = vr::VRSettings()->GetFloat("driver_unlink", key, &err);
        return err == vr::VRSettingsError_None && std::isfinite(v) && v >= lo && v <= hi ? v : fallback;
    }

    bool floor_from_headset_ = true;
    bool exact_pose_ = true;
    dev::RenderMatch match_;  // guarded by head_mutex_
    std::atomic<uint64_t> exact_frames_{0}, close_frames_{0}, estimated_frames_{0};
    uint32_t floor_seen_ = 0;
    float floor_offset_ = 0.f, controller_gain_ = 0.5f, head_gain_ = 0.f, age_compensation_ = 1.f;
    dev::Motion head_motion_, left_motion_, right_motion_;

    void pose_loop() {
        // Sleep(2) can last 15 ms when nothing raised the timer resolution, which would delay every
        // pose by that much; a high-resolution timer waits about a millisecond.
        HANDLE tick = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
        uint32_t last_sequence = 0;
        bool have = false, lost = true;
        uint64_t lost_at = 0;
        while (running_.load()) {
            const LinkSnapshot snap = link_.snapshot();
            if (floor_from_headset_ && snap.floor_revision != floor_seen_) {
                // The headset reported where the floor is in its tracking space; that origin moves
                // between sessions, so a fixed offset cannot be right.
                floor_seen_ = snap.floor_revision;
                floor_offset_ = -snap.floor_y;
                char line[96];
                std::snprintf(line, sizeof(line), "Unlink floor from the headset: %.3f m below the tracking origin.", double(snap.floor_y));
                log(line);
            }
            const uint64_t now = steady_ns();
            const bool fresh = snap.have_tracking && now - snap.received_ns <= kStaleNs;
            if (fresh && (!have || snap.tracking.sequence != last_sequence)) {
                if (lost && lost_at) {
                    char line[96];
                    std::snprintf(line, sizeof(line), "Unlink tracking restored after %.1f s.", double(now - lost_at) / 1e9 + double(kStaleNs) / 1e9);
                    log(line);
                    lost_at = 0;
                }
                have = true;
                last_sequence = snap.tracking.sequence;
                lost = false;
                const auto& t = snap.tracking;
                const int64_t held = int64_t(now - snap.received_ns);
                // The way ALVR does it: SteamVR gets the sample itself with no velocity, so the pose it
                // renders with is exactly a pose we published and can echo back. With a head gain above
                // 0 SteamVR extrapolates and the echoed pose can only be approximate.
                auto head_pose = shape(dev::to_driver_pose(t.head.pose, t.head.valid, t.age_ns, held, 0.0), head_motion_, t.head.pose.time_ns, t.head.valid, head_gain_);
                if (head_gain_ == 0.f) head_pose.poseTimeOffset = 0.0;
                headset_.Publish(head_pose);
                {
                    std::lock_guard<std::mutex> lock(head_mutex_);
                    head_ = t.head;
                    history_.push(int64_t(steady_ns()), t.head);
                    pose_age_ms_.store(float(double(t.age_ns + held) / 1e6));
                }
                left_.Publish(shape_controller(t.left, t, held, left_.pitch(), left_motion_));
                right_.Publish(shape_controller(t.right, t, held, right_.pitch(), right_motion_));
                if (t.left.input_valid) left_.update_input(t.left); else left_.release_input();
                if (t.right.input_valid) right_.update_input(t.right); else right_.release_input();
                // The Meta button shows or hides the performance panel (on its press, not release).
                const bool meta = right_.meta_down();
                if (meta && !meta_was_down_ && stats_.data()) stats_.data()->show ^= 1u;
                meta_was_down_ = meta;
            } else if (!fresh && !lost) {
                lost = true;
                lost_at = now;
                have = false;
                head_motion_.reset();
                left_motion_.reset();
                right_motion_.reset();
                headset_.Publish(dev::invalid_pose());
                left_.Publish(dev::invalid_pose());
                right_.Publish(dev::invalid_pose());
                left_.release_input();
                right_.release_input();
                std::lock_guard<std::mutex> lock(head_mutex_);
                head_ = {};
                history_.clear();
                log("Unlink tracking lost.");
            }
            LARGE_INTEGER due;
            due.QuadPart = -10000;  // 1 ms
            if (tick && SetWaitableTimer(tick, &due, 0, nullptr, nullptr, FALSE)) WaitForSingleObject(tick, 5);
            else Sleep(1);
        }
        if (tick) CloseHandle(tick);
    }

    // Once a second: rates from counter differences, for the performance panel.
    void publish_stats() {
        auto* out = stats_.data();
        if (!out || !display_) return;
        const uint64_t now = steady_ns();
        if (now - last_publish_ < 1'000'000'000ULL) return;
        const double dt = double(now - last_publish_) / 1e9;
        const bool first = last_publish_ == 0;
        last_publish_ = now;
        const auto s = display_->stats();
        if (!first) {
            const double sent = double(s.sent - prev_.sent), encoded = double(s.encoded - prev_.encoded);
            out->present_fps = float(double(s.presents - prev_.presents) / dt);
            out->sent_fps = float(sent / dt);
            out->mbps = float(double(s.bytes - prev_.bytes) * 8.0 / dt / 1e6);
            out->frame_kb = sent > 0 ? float(double(s.bytes - prev_.bytes) / sent / 1000.0) : 0.f;
            out->encode_ms = encoded > 0 ? float(double(s.encode_ns - prev_.encode_ns) / encoded / 1e6) : 0.f;
            for (int i = 0; i + 1 < ulnk::stats::kHistory; ++i) {
                out->mbps_history[i] = out->mbps_history[i + 1];
                out->fps_history[i] = out->fps_history[i + 1];
            }
            out->mbps_history[ulnk::stats::kHistory - 1] = out->mbps;
            out->fps_history[ulnk::stats::kHistory - 1] = out->present_fps;
        }
        prev_ = s;
        out->pose_age_ms = pose_age_ms_.load();
        out->dropped = s.dropped;
        out->failed = s.failed;
        {
            const LinkSnapshot snap = link_.snapshot();
            const auto& l = snap.latency;
            const bool have = snap.latency_revision != 0 && link_.connected();
            out->latency_samples = have ? l.samples : 0u;
            out->latency_total_p50_ms = float(l.total_p50_us) / 1000.f;
            out->latency_total_p95_ms = float(l.total_p95_us) / 1000.f;
            out->latency_encode_p50_ms = float(l.encode_p50_us) / 1000.f;
            out->latency_encode_p95_ms = float(l.encode_p95_us) / 1000.f;
            out->latency_server_p50_ms = float(l.server_p50_us) / 1000.f;
            out->latency_server_p95_ms = float(l.server_p95_us) / 1000.f;
        }
        out->connected = link_.connected() ? 1u : 0u;
        out->eye_w = s.width / 2;
        out->eye_h = s.height;
        out->fps_target = fps_;
        out->bitrate_target_kbps = mbps_ * 1000u;
        std::snprintf(out->encoder, sizeof(out->encoder), "%s", display_->encoder_name().c_str());
        out->sequence += 1;
    }

    void report() {
        const uint64_t now = steady_ns();
        if (now - last_report_ < 5'000'000'000ULL) return;
        last_report_ = now;
        if (!display_) return;
        const auto s = display_->stats();
        char line[384];
        std::snprintf(line, sizeof(line),
                      "Unlink link=%s state=%u present=%llu copied=%llu encoded=%llu sent=%llu dropped=%llu "
                      "failed=%llu bytes=%llu size=%ux%u format=%u pose_exact=%llu pose_close=%llu pose_estimated=%llu",
                      link_.connected() ? "up" : "down", unsigned(link_.state()),
                      (unsigned long long)s.presents, (unsigned long long)s.copied,
                      (unsigned long long)s.encoded, (unsigned long long)s.sent,
                      (unsigned long long)s.dropped, (unsigned long long)s.failed, (unsigned long long)s.bytes, s.width, s.height, s.format,
                      (unsigned long long)exact_frames_.load(), (unsigned long long)close_frames_.load(),
                      (unsigned long long)estimated_frames_.load());
        log(line);
    }

    LinkClient link_;
    std::unique_ptr<ulnk::video::VirtualDisplay> display_;
    std::unique_ptr<Redirect> redirect_;
    Headset headset_;
    Controller left_{0};
    Controller right_{1};
    std::thread pose_thread_;
    std::atomic<bool> running_{false};
    std::mutex head_mutex_;
    ulnk::stats::Publisher stats_;
    ulnk::video::VirtualDisplay::Stats prev_{};
    uint64_t last_publish_ = 0;
    uint32_t fps_ = 72, mbps_ = 100;
    std::atomic<float> pose_age_ms_{0.f};
    bool meta_was_down_ = false;
    dev::HeadHistory history_;
    std::atomic<float> render_pose_age_ms_{10.f};
    float render_lead_ms_ = 0.f;
    ulnk::link::HeadEntry head_;
    uint64_t last_report_ = 0;
};

Provider provider;

}  // namespace

extern "C" __declspec(dllexport) void* HmdDriverFactory(const char* name, int* error) {
    if (name && std::strcmp(name, vr::IServerTrackedDeviceProvider_Version) == 0) return &provider;
    if (error) *error = vr::VRInitError_Init_InterfaceNotFound;
    return nullptr;
}
