#include "video/virtual_display.h"

#include <chrono>
#include <cstdio>
#include <cstring>

namespace ulnk::video {

VirtualDisplay::VirtualDisplay(link::LinkClient& link, std::function<link::HeadEntry(uint64_t)> head_for_frame,
                               uint32_t fps, uint32_t bitrate_kbps, LogFn log)
    : link_(link),
      head_for_frame_(std::move(head_for_frame)),
      fps_(fps ? fps : 72),
      bitrate_kbps_(bitrate_kbps),
      log_(std::move(log)),
      rate_(bitrate_kbps, fps ? fps : 72),
      interval_ns_(1000000000ULL / (fps ? fps : 72)) {
    QueryPerformanceFrequency(&frequency_);
    if (frequency_.QuadPart) epoch_ = now_ns();
    pace_timer_ = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                         TIMER_ALL_ACCESS);
}

VirtualDisplay::~VirtualDisplay() {
    stop_ = true;
    if (worker_.joinable()) worker_.join();
    if (pace_timer_) CloseHandle(pace_timer_);
}

uint64_t VirtualDisplay::now_ns() const {
    LARGE_INTEGER counter;
    QueryPerformanceCounter(&counter);
    return uint64_t(counter.QuadPart / frequency_.QuadPart) * 1000000000ULL +
           uint64_t(counter.QuadPart % frequency_.QuadPart) * 1000000000ULL / uint64_t(frequency_.QuadPart);
}

bool VirtualDisplay::Prepare(uint64_t& luid) {
    if (!frequency_.QuadPart) return false;
    if (!device_) {
        D3D_FEATURE_LEVEL level;
        if (FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                                     D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                     nullptr, 0, D3D11_SDK_VERSION, &device_, &level, &context_)))
            return false;
        // Present() copies and the worker encodes on the same device.
        Com<ID3D10Multithread> multithread;
        if (SUCCEEDED(device_.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
    }
    Com<IDXGIDevice> dxgi;
    Com<IDXGIAdapter> adapter;
    DXGI_ADAPTER_DESC desc{};
    if (FAILED(device_.As(&dxgi)) || FAILED(dxgi->GetAdapter(&adapter)) || FAILED(adapter->GetDesc(&desc)))
        return false;
    static_assert(sizeof(luid) == sizeof(desc.AdapterLuid), "LUID size");
    std::memcpy(&luid, &desc.AdapterLuid, sizeof(luid));
    if (!worker_.joinable()) worker_ = std::thread(&VirtualDisplay::worker, this);
    return true;
}

void VirtualDisplay::Present(const vr::PresentInfo_t* info, uint32_t info_size) {
    const uint64_t entered = now_ns();
    ++presents_;
    if (!info || info_size < sizeof(vr::PresentInfo_t) || !device_) {
        ++failed_;
        return;
    }
    // A busy worker costs a frame, never a stall.
    std::unique_lock<std::mutex> lock(mutex_, std::try_to_lock);
    if (!lock.owns_lock()) {
        ++dropped_;
        return;
    }
    Slot* slot = nullptr;
    for (auto& candidate : slots_)
        if (candidate.state == State::Free) {
            slot = &candidate;
            break;
        }
    if (!slot) {
        ++dropped_;
        return;
    }
    const uint64_t key = static_cast<uint64_t>(info->backbufferTextureHandle);
    auto it = shared_.find(key);
    if (it == shared_.end()) {
        Com<ID3D11Texture2D> texture;
        if (FAILED(device_->OpenSharedResource(reinterpret_cast<HANDLE>(uintptr_t(key)),
                                               IID_PPV_ARGS(&texture)))) {
            ++failed_;
            return;
        }
        it = shared_.emplace(key, texture).first;
    }
    D3D11_TEXTURE2D_DESC desc{};
    it->second->GetDesc(&desc);
    if (!desc.Width || !desc.Height || desc.SampleDesc.Count != 1 || desc.ArraySize != 1 ||
        desc.MipLevels != 1) {
        ++failed_;
        return;
    }
    width_ = desc.Width;
    format_ = uint32_t(desc.Format);
    height_ = desc.Height;
    if (!slot->texture || slot->desc.Width != desc.Width || slot->desc.Height != desc.Height ||
        slot->desc.Format != desc.Format) {
        slot->texture.Reset();
        slot->desc = desc;
        slot->desc.Usage = D3D11_USAGE_DEFAULT;
        slot->desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        slot->desc.CPUAccessFlags = 0;
        slot->desc.MiscFlags = 0;
        if (FAILED(device_->CreateTexture2D(&slot->desc, nullptr, &slot->texture))) {
            ++failed_;
            return;
        }
    }
    Com<IDXGIKeyedMutex> keyed;
    if (FAILED(it->second.As(&keyed)) || keyed->AcquireSync(0, 0) != S_OK) {
        ++dropped_;
        return;
    }
    context_->CopyResource(slot->texture.Get(), it->second.Get());
    keyed->ReleaseSync(0);
    slot->frame_id = info->nFrameId;
    slot->entered_ns = entered;
    slot->ready_ns = now_ns();
    // The pose as of the moment the compositor handed the picture over, not as of now.
    slot->pose = head_for_frame_ ? head_for_frame_(slot->ready_ns - entered) : link::HeadEntry{};
    slot->order = ++order_;
    slot->state = State::Pending;
    ++copied_;
    work_ready_.notify_one();
}

// Diagnostic, every few seconds: how flat is the picture SteamVR hands over? A blank backbuffer
// and a bad colour conversion look the same on the headset, this tells them apart.
void VirtualDisplay::probe_picture(const Slot& slot) {
    D3D11_TEXTURE2D_DESC desc = slot.desc;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    desc.MiscFlags = 0;
    Com<ID3D11Texture2D> staging;
    if (FAILED(device_->CreateTexture2D(&desc, nullptr, &staging))) return;
    context_->CopyResource(staging.Get(), slot.texture.Get());
    D3D11_MAPPED_SUBRESOURCE map{};
    if (FAILED(context_->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map))) return;
    unsigned long long sum[3] = {0, 0, 0};
    unsigned lo = 255, hi = 0, n = 0;
    for (uint32_t y = 0; y < desc.Height; y += 16) {
        const uint8_t* row = static_cast<const uint8_t*>(map.pData) + size_t(y) * map.RowPitch;
        for (uint32_t x = 0; x < desc.Width; x += 16) {
            const uint8_t* p = row + size_t(x) * 4;
            for (int c = 0; c < 3; ++c) sum[c] += p[c];
            const unsigned v = (p[0] + p[1] + p[2]) / 3;
            if (v < lo) lo = v;
            if (v > hi) hi = v;
            ++n;
        }
    }
    context_->Unmap(staging.Get(), 0);
    if (!n || !log_) return;
    char line[160];
    std::snprintf(line, sizeof(line), "Unlink picture probe: mean bytes %llu,%llu,%llu min=%u max=%u (format %u)",
                  sum[0] / n, sum[1] / n, sum[2] / n, lo, hi, unsigned(desc.Format));
    log_(line);
}

bool VirtualDisplay::ensure_encoder(const D3D11_TEXTURE2D_DESC& desc) {
    if (encoder_ && encoder_w_ == desc.Width && encoder_h_ == desc.Height) return true;
    if (encoder_tried_ && encoder_w_ == desc.Width && encoder_h_ == desc.Height) return false;
    encoder_.reset();
    encoder_tried_ = true;
    encoder_w_ = desc.Width;
    encoder_h_ = desc.Height;
    config_sent_ = false;
    need_keyframe_ = true;
    EncoderParams params;
    params.width = desc.Width;
    params.height = desc.Height;
    params.fps = fps_;
    rate_.reset();
    applied_kbps_ = logged_kbps_ = rate_.cap();
    params.bitrate_kbps = applied_kbps_;
    params.intra_only = intra_only_;
    params.min_qp = min_qp_;
    std::string reason;
    encoder_ = make_encoder(device_.Get(), params, reason);
    {
        std::lock_guard<std::mutex> lock(name_mutex_);
        name_ = encoder_ ? encoder_->name() : "";
    }
    char line[160];
    if (encoder_) {
        std::snprintf(line, sizeof(line), "Unlink encoder %s ready at %ux%u.", encoder_->name(),
                      desc.Width, desc.Height);
    } else {
        std::snprintf(line, sizeof(line), "Unlink has no encoder: %s. Frames are dropped.", reason.c_str());
    }
    if (log_) log_(line);
    return encoder_ != nullptr;
}

namespace {
uint32_t micros(uint64_t ns) {
    const uint64_t us = ns / 1000;
    return us > 0xffffffffULL ? 0xffffffffu : uint32_t(us);
}
}

void VirtualDisplay::worker() {
    while (!stop_.load()) {
        Slot* slot = nullptr;
        {
            // Woken by Present() the moment a picture is ready (a 1 ms Sleep polled at 15 ms
            // granularity); the timeout only covers shutdown.
            std::unique_lock<std::mutex> lock(mutex_);
            auto pending = [&] {
                for (auto& candidate : slots_)
                    if (candidate.state == State::Pending) return true;
                return false;
            };
            work_ready_.wait_for(lock, std::chrono::milliseconds(20), [&] { return stop_.load() || pending(); });
            for (auto& candidate : slots_)
                if (candidate.state == State::Pending && (!slot || candidate.order > slot->order))
                    slot = &candidate;
            if (slot) {
                slot->state = State::Encoding;
                // Anything older than the newest ready frame is obsolete.
                for (auto& older : slots_)
                    if (older.state == State::Pending && older.order < slot->order) {
                        older.state = State::Free;
                        ++dropped_;
                    }
            }
        }
        if (!slot) continue;
        if (link_.take_keyframe_request()) need_keyframe_ = true;
        if (now_ns() - last_probe_ns_ > 5000000000ULL) {
            last_probe_ns_ = now_ns();
            probe_picture(*slot);
        }
        if (link_.connected() && ensure_encoder(slot->desc)) {
            if (!config_sent_) {
                link::StreamConfigMsg config;
                config.width = slot->desc.Width;
                config.height = slot->desc.Height;
                config.fps_milli = fps_ * 1000;
                config.bitrate_kbps = bitrate_kbps_;
                config_sent_ = link_.send_config(config);
            }
            // Keyframes are much larger than the pictures between them and get their own rate.
            const uint32_t want_kbps = intra_only_ ? rate_.cap() : rate_.rate(need_keyframe_);
            if (want_kbps != applied_kbps_ && encoder_->set_bitrate(want_kbps)) applied_kbps_ = want_kbps;
            EncodedFrame out;
            std::string error;
            const uint64_t encode_started = now_ns();
            const bool encoded_ok = encoder_->encode(slot->texture.Get(), need_keyframe_, out, error);
            encode_ns_ += now_ns() - encode_started;
            // One picture must fit one frame to the headset (262,140 bytes). Pictures are kept under
            // that by steering the encoder's bit rate, down when they get close and back up when
            // the scene calms. One that is too large anyway is dropped, and since later pictures
            // would predict from it, the next one is a keyframe.
            if (encoded_ok && !intra_only_) {
                const bool fits = rate_.picture(out.data.size(), out.keyframe);
                const uint32_t now_kbps = rate_.rate(false);
                const uint64_t t = now_ns();
                const uint32_t moved = now_kbps > logged_kbps_ ? now_kbps - logged_kbps_ : logged_kbps_ - now_kbps;
                if (log_ && t - rate_logged_ns_ > 2000000000ULL && (!fits || moved * 5 > logged_kbps_)) {
                    rate_logged_ns_ = t;
                    logged_kbps_ = now_kbps;
                    char note[160];
                    if (fits)
                        std::snprintf(note, sizeof(note), "Unlink video bit rate now %u of %u Mb/s.", now_kbps / 1000, rate_.cap() / 1000);
                    else
                        std::snprintf(note, sizeof(note), "Unlink picture of %zu bytes is over the frame limit; video bit rate now %u of %u Mb/s.", out.data.size(), now_kbps / 1000, rate_.cap() / 1000);
                    log_(note);
                }
                if (!fits) {
                    need_keyframe_ = true;
                    ++dropped_;
                    std::lock_guard<std::mutex> lock(mutex_);
                    slot->state = State::Free;
                    continue;
                }
            }
            if (encoded_ok) {
                ++encoded_;
                link::FrameMsg frame;
                frame.id = slot->frame_id;
                frame.keyframe = out.keyframe;
                frame.render_pose = slot->pose;
                // Where the time went, for the server's latency summary (durations only: the two
                // processes do not share a clock).
                const uint64_t sending = now_ns();
                frame.has_timing = true;
                frame.timing.copy_us = micros(slot->ready_ns - slot->entered_ns);
                frame.timing.wait_us = micros(encode_started - slot->ready_ns);
                frame.timing.encode_us = micros(sending - encode_started);
                frame.timing.age_us = micros(sending - slot->entered_ns);
                frame.data = out.data.data();
                frame.size = uint32_t(out.data.size());
                if (link_.send_frame(frame)) {
                    ++sent_;
                    bytes_ += out.data.size();
                    if (out.keyframe) need_keyframe_ = false;
                } else {
                    ++dropped_;
                    need_keyframe_ = true;  // the next picture may reference a dropped one
                }
            } else if (!error.empty()) {
                ++failed_;
                if (log_) log_("Unlink encoder error.");
            }
        } else {
            ++dropped_;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        slot->state = State::Free;
    }
}

VirtualDisplay::Stats VirtualDisplay::stats() const {
    return {presents_.load(), copied_.load(), encoded_.load(), sent_.load(),
            dropped_.load(),  failed_.load(), bytes_.load(),  width_.load(),   height_.load(), format_.load(),
            encode_ns_.load()};
}

void VirtualDisplay::WaitForPresent() {
    if (!epoch_ || !frequency_.QuadPart) return;
    const uint64_t elapsed = now_ns() - epoch_;
    const uint64_t target = epoch_ + elapsed - elapsed % interval_ns_ + interval_ns_;
    while (true) {
        const uint64_t now = now_ns();
        if (now >= target) break;
        LARGE_INTEGER due{};
        due.QuadPart = -static_cast<LONGLONG>((target - now + 99) / 100);
        if (!pace_timer_ || !SetWaitableTimer(pace_timer_, &due, 0, nullptr, nullptr, FALSE))
            Sleep(1);
        else
            WaitForSingleObject(pace_timer_, INFINITE);
    }
}

bool VirtualDisplay::GetTimeSinceLastVsync(float* elapsed, uint64_t* count) {
    if (!epoch_ || !elapsed || !count) return false;
    const uint64_t delta = now_ns() - epoch_;
    *elapsed = float(double(delta % interval_ns_) / 1e9);
    *count = delta / interval_ns_;
    return true;
}

}  // namespace ulnk::video
