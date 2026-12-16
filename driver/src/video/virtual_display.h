#pragma once
// SteamVR virtual display: the compositor hands finished frames to Present(); they are copied
// on the GPU into a small ring, then a worker thread encodes the newest one and sends it over
// the driver link. Present() never blocks on encoding or on the network, so a missing or slow
// server drops frames instead of stalling the compositor.
//
// Verification status: ported in structure from the validated prototype redirect (shared
// texture open, keyed mutex copy, 72 Hz pacing) but nothing here has run yet.
#include <Windows.h>
#include <d3d11.h>
#include <dxgi.h>
#include <wrl/client.h>

#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>

#include "link/link_client.h"
#include "openvr_driver.h"
#include "video/frame_encoder.h"
#include "video/rate_control.h"

namespace ulnk::video {

class VirtualDisplay final : public vr::IVRVirtualDisplay {
public:
    using LogFn = std::function<void(const char*)>;
    // `head_for_frame(extra_age_ns)` returns the head pose the compositor rendered with. The
    // argument is how long ago Present() was entered: the pose is looked up as of that moment, so
    // time spent copying the picture does not shift it. Echoed in each frame so the headset can
    // reproject (docs/driver-link.md).
    VirtualDisplay(link::LinkClient& link, std::function<link::HeadEntry(uint64_t extra_age_ns)> head_for_frame,
                   uint32_t fps, uint32_t bitrate_kbps, LogFn log);
    ~VirtualDisplay();

    // Creates the D3D11 device and returns its adapter LUID (SteamVR renders on this adapter).
    bool Prepare(uint64_t& luid);

    void Present(const vr::PresentInfo_t* info, uint32_t info_size) override;
    void WaitForPresent() override;
    bool GetTimeSinceLastVsync(float* elapsed, uint64_t* count) override;

    struct Stats {
        uint64_t presents = 0, copied = 0, encoded = 0, sent = 0, dropped = 0, failed = 0, bytes = 0;
        uint32_t width = 0, height = 0, format = 0;
        uint64_t encode_ns = 0;  // total time spent in the encoder
    };
    std::string encoder_name() const {
        std::lock_guard<std::mutex> lock(name_mutex_);
        return name_;
    }
    Stats stats() const;
    // Call before Prepare().
    void set_encoder_options(bool intra_only, uint32_t min_qp) {
        intra_only_ = intra_only;
        min_qp_ = min_qp;
    }

private:
    template <class T>
    using Com = Microsoft::WRL::ComPtr<T>;
    enum class State { Free, Pending, Encoding };
    struct Slot {
        Com<ID3D11Texture2D> texture;
        D3D11_TEXTURE2D_DESC desc{};
        State state = State::Free;
        uint64_t frame_id = 0, order = 0;
        link::HeadEntry pose;
        uint64_t entered_ns = 0;  // Present() was entered
        uint64_t ready_ns = 0;    // the copy finished
    };

    uint64_t now_ns() const;
    void worker();
    bool ensure_encoder(const D3D11_TEXTURE2D_DESC& desc);

    link::LinkClient& link_;
    std::function<link::HeadEntry(uint64_t)> head_for_frame_;
    uint32_t fps_, bitrate_kbps_;
    LogFn log_;

    Com<ID3D11Device> device_;
    Com<ID3D11DeviceContext> context_;
    std::unordered_map<uint64_t, Com<ID3D11Texture2D>> shared_;
    Slot slots_[3];
    std::mutex mutex_;  // guards slots_ and shared_
    std::condition_variable work_ready_;  // a slot became Pending
    std::thread worker_;
    std::atomic<bool> stop_{false};

    std::unique_ptr<FrameEncoder> encoder_;
    mutable std::mutex name_mutex_;
    std::string name_;
    std::atomic<uint64_t> encode_ns_{0};
    bool encoder_tried_ = false;
    uint32_t encoder_w_ = 0, encoder_h_ = 0;
    bool config_sent_ = false;
    bool intra_only_ = true;
    uint32_t min_qp_ = 36;
    bool need_keyframe_ = true;
    RateController rate_;
    uint32_t applied_kbps_ = 0, logged_kbps_ = 0;
    uint64_t rate_logged_ns_ = 0;
    uint64_t last_probe_ns_ = 0;
    void probe_picture(const Slot& slot);

    LARGE_INTEGER frequency_{};
    HANDLE pace_timer_ = nullptr;
    uint64_t epoch_ = 0, order_ = 0;
    uint64_t interval_ns_;

    std::atomic<uint64_t> presents_{0}, copied_{0}, encoded_{0}, sent_{0}, dropped_{0}, failed_{0};
    std::atomic<uint64_t> bytes_{0};
    std::atomic<uint32_t> format_{0};
    std::atomic<uint32_t> width_{0}, height_{0};
};

}  // namespace ulnk::video
