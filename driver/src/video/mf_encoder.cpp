// Hardware HEVC encoding through Windows Media Foundation. On NVIDIA the hardware transform is
// NVENC, on AMD it is AMF and on Intel it is QuickSync, so one implementation covers all three
// without vendor SDK headers. Pictures stay on the GPU: a D3D11 video processor converts the
// compositor's RGB texture to NV12, and the transform reads that surface directly.
//
// Verification status: exercised only by tests/encoder_probe.cpp on one NVIDIA GPU (the probe
// checks parameter sets, keyframe forcing and ffmpeg-decodable output). Not run inside SteamVR.
#include <cstdlib>
#include <Windows.h>
#include <codecapi.h>
#include <d3d11.h>
#include <mferror.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <strmif.h>
#include <wrl/client.h>

#include <chrono>
#include <cstdio>
#include <deque>
#include <string>
#include <vector>

#include "video/frame_encoder.h"

namespace ulnk::video {
namespace {

template <class T>
using Com = Microsoft::WRL::ComPtr<T>;

std::string hr_text(const char* what, HRESULT hr) {
    char buf[96];
    std::snprintf(buf, sizeof(buf), "%s failed (0x%08lx)", what, static_cast<unsigned long>(hr));
    return buf;
}

// Annex B scan: which NAL unit types does this access unit contain?
struct NalSummary {
    bool vps = false, sps = false, pps = false, idr = false;
};
NalSummary scan_nals(const uint8_t* d, size_t n) {
    NalSummary s;
    for (size_t i = 0; i + 4 < n; ++i) {
        if (d[i] == 0 && d[i + 1] == 0 && (d[i + 2] == 1 || (d[i + 2] == 0 && d[i + 3] == 1))) {
            const size_t h = d[i + 2] == 1 ? i + 3 : i + 4;
            if (h >= n) break;
            const unsigned type = (d[h] >> 1) & 0x3f;
            if (type == 32) s.vps = true;
            else if (type == 33) s.sps = true;
            else if (type == 34) s.pps = true;
            else if (type >= 16 && type <= 21) s.idr = true;  // IRAP pictures
            i = h;
        }
    }
    return s;
}

class MfEncoder final : public FrameEncoder {
public:
    ~MfEncoder() override {
        if (transform_) {
            transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            transform_->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        events_.Reset();
        codec_.Reset();
        transform_.Reset();
        for (auto& t : nv12_) t.Reset();
        if (timer_) CloseHandle(timer_);
        if (started_) MFShutdown();
        if (com_) CoUninitialize();
    }

    const char* name() const override { return name_.c_str(); }

    bool init(ID3D11Device* device, const EncoderParams& params, std::string& reason) {
        params_ = params;
        const HRESULT co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        com_ = SUCCEEDED(co);  // S_FALSE still needs a matching uninitialize
        if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_FULL))) {
            reason = "MFStartup failed";
            return false;
        }
        started_ = true;
        if (!create_transform(reason)) return false;
        if (!setup_device(device, reason)) return false;
        if (!setup_types(reason)) return false;
        if (!unapplied_.empty()) name_ += " [not applied: " + unapplied_ + "]";
        if (!setup_converter(device, reason)) return false;
        transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        return true;
    }

    bool encode(ID3D11Texture2D* texture, bool force_keyframe, EncodedFrame& out, std::string& error) override {
        pump_events(error);
        if (!error.empty()) return false;
        if (!pending_.empty()) {  // output that arrived late for an earlier picture
            out = std::move(pending_.front());
            pending_.pop_front();
            return true;
        }
        // Wait briefly for the transform to ask for input; a stalled transform drops the frame.
        if (!wait_for([&] { return need_input_ > 0; }, 30, error)) return false;

        Com<ID3D11Texture2D>& target = nv12_[next_++ % kRing];
        if (!convert(texture, target.Get(), error)) return false;

        Com<IMFMediaBuffer> buffer;
        HRESULT hr = MFCreateDXGISurfaceBuffer(__uuidof(ID3D11Texture2D), target.Get(), 0, FALSE, &buffer);
        if (FAILED(hr)) return fail(error, hr_text("MFCreateDXGISurfaceBuffer", hr));
        buffer->SetCurrentLength(params_.width * params_.height * 3 / 2);  // NV12
        Com<IMFSample> sample;
        MFCreateSample(&sample);
        sample->AddBuffer(buffer.Get());
        const LONGLONG step = 10'000'000LL / (params_.fps ? params_.fps : 72);
        sample->SetSampleTime(LONGLONG(index_++) * step);
        sample->SetSampleDuration(step);

        if (force_keyframe && codec_) {
            VARIANT v;
            VariantInit(&v);
            v.vt = VT_UI4;
            v.ulVal = 1;
            codec_->SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
        }
        // With predicted pictures the floor can be low (spend the bit rate), but a keyframe at a
        // low floor would exceed one frame: use the higher floor for keyframes only.
        if (codec_ && !params_.intra_only) {
            const bool key = force_keyframe || index_ == 1;  // index_ was incremented above
            const uint32_t want = key ? (params_.key_min_qp > params_.min_qp ? params_.key_min_qp : params_.min_qp) : params_.min_qp;
            if (want != current_qp_) {
                VARIANT q;
                VariantInit(&q);
                q.vt = VT_UI4;
                q.ulVal = want;
                if (SUCCEEDED(codec_->SetValue(&CODECAPI_AVEncVideoMinQP, &q))) current_qp_ = want;
            }
        }
        hr = transform_->ProcessInput(0, sample.Get(), 0);
        if (FAILED(hr)) return fail(error, hr_text("ProcessInput", hr));
        --need_input_;

        if (!wait_for([&] { return !pending_.empty() || have_output_ > 0; }, 60, error)) return false;
        if (have_output_ > 0) collect_output(error);
        if (!error.empty() || pending_.empty()) return false;
        out = std::move(pending_.front());
        pending_.pop_front();
        return true;
    }

private:
    static constexpr unsigned kRing = 4;

    bool fail(std::string& error, std::string text) {
        error = std::move(text);
        return false;
    }

    bool create_transform(std::string& reason) {
        MFT_REGISTER_TYPE_INFO out_info{MFMediaType_Video, MFVideoFormat_HEVC};
        IMFActivate** activates = nullptr;
        UINT32 count = 0;
        HRESULT hr = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                               nullptr, &out_info, &activates, &count);
        if (FAILED(hr) || count == 0) {
            reason = "no hardware HEVC encoder is installed";
            return false;
        }
        for (UINT32 i = 0; i < count && !transform_; ++i) {
            Com<IMFTransform> t;
            if (SUCCEEDED(activates[i]->ActivateObject(IID_PPV_ARGS(&t)))) {
                transform_ = t;
                WCHAR* friendly = nullptr;
                UINT32 len = 0;
                if (SUCCEEDED(activates[i]->GetAllocatedString(MFT_FRIENDLY_NAME_Attribute, &friendly, &len)) &&
                    friendly) {
                    char narrow[128]{};
                    WideCharToMultiByte(CP_UTF8, 0, friendly, -1, narrow, int(sizeof(narrow)) - 1, nullptr, nullptr);
                    name_ = std::string("Media Foundation HEVC (") + narrow + ")";
                    CoTaskMemFree(friendly);
                }
            }
        }
        for (UINT32 i = 0; i < count; ++i) activates[i]->Release();
        CoTaskMemFree(activates);
        if (!transform_) {
            reason = "could not activate the hardware HEVC encoder";
            return false;
        }
        Com<IMFAttributes> attrs;
        if (SUCCEEDED(transform_->GetAttributes(&attrs)) && attrs) {
            UINT32 async = 0;
            if (SUCCEEDED(attrs->GetUINT32(MF_TRANSFORM_ASYNC, &async)) && async) {
                attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
                async_ = true;
            }
            attrs->SetUINT32(MF_LOW_LATENCY, TRUE);
        }
        if (!async_) {
            reason = "the hardware encoder is not an asynchronous transform";
            return false;
        }
        transform_.As(&events_);
        transform_.As(&codec_);
        return events_ != nullptr;
    }

    bool setup_device(ID3D11Device* device, std::string& reason) {
        UINT token = 0;
        HRESULT hr = MFCreateDXGIDeviceManager(&token, &manager_);
        if (FAILED(hr)) {
            reason = hr_text("MFCreateDXGIDeviceManager", hr);
            return false;
        }
        hr = manager_->ResetDevice(device, token);
        if (FAILED(hr)) {
            reason = hr_text("ResetDevice", hr);
            return false;
        }
        hr = transform_->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(manager_.Get()));
        if (FAILED(hr)) {
            reason = hr_text("SET_D3D_MANAGER", hr);
            return false;
        }
        return true;
    }

    void set_codec(const char* label, const GUID& key, VARTYPE type, ULONG value) {
        if (!codec_) return;
        VARIANT v;
        VariantInit(&v);
        v.vt = type;
        if (type == VT_BOOL) v.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
        else v.ulVal = value;
        // Best effort: not every encoder supports every key. Remember what was refused.
        if (FAILED(codec_->SetValue(&key, &v))) unapplied_ += std::string(unapplied_.empty() ? "" : ",") + (label + 9);
    }

    bool setup_types(std::string& reason) {
        Com<IMFMediaType> out;
        MFCreateMediaType(&out);
        out->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        out->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_HEVC);
        out->SetUINT32(MF_MT_AVG_BITRATE, params_.bitrate_kbps * 1000u);
        MFSetAttributeSize(out.Get(), MF_MT_FRAME_SIZE, params_.width, params_.height);
        MFSetAttributeRatio(out.Get(), MF_MT_FRAME_RATE, params_.fps, 1);
        MFSetAttributeRatio(out.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        out->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        out->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8);
        // Codec properties go in before the media types: the hardware encoder ignores them after.
        set_codec("CODECAPI_AVLowLatencyMode", CODECAPI_AVLowLatencyMode, VT_BOOL, 1);
        set_codec("CODECAPI_AVEncCommonRateControlMode", CODECAPI_AVEncCommonRateControlMode, VT_UI4, eAVEncCommonRateControlMode_CBR);
        set_codec("CODECAPI_AVEncCommonMeanBitRate", CODECAPI_AVEncCommonMeanBitRate, VT_UI4, params_.bitrate_kbps * 1000u);
        // Bound the rate-control buffer so one frame cannot exceed what a single slice frame can
        // carry (262,140 bytes = 2.09 Mbit). Best effort: the encoder may ignore it.
        {
            const unsigned fps = params_.fps ? params_.fps : 72;
            const unsigned long long per_frame = params_.bitrate_kbps * 1000ull / fps;
            const unsigned long long cap = 1900000ull;
            set_codec("CODECAPI_AVEncCommonBufferSize", CODECAPI_AVEncCommonBufferSize, VT_UI4,
                      static_cast<unsigned>(per_frame * 14 / 10 < cap ? per_frame * 14 / 10 : cap));
        }
        // Lowest quantiser the encoder may use. Without a floor the first keyframe came out at
        // 0.5 to 0.9 MB, far over the 262,140-byte frame limit; QP 36 kept a worst-case noise
        // picture under the limit (238 KB) and real content well under it. Costs sharpness; revisit once a
        // picture can span several frames.
        set_codec("CODECAPI_AVEncVideoMinQP", CODECAPI_AVEncVideoMinQP, VT_UI4, params_.min_qp);
        set_codec("CODECAPI_AVEncMPVGOPSize", CODECAPI_AVEncMPVGOPSize, VT_UI4,
                  params_.intra_only ? 1u : (params_.fps ? params_.fps : 72) * 3600u);
        set_codec("CODECAPI_AVEncMPVDefaultBPictureCount", CODECAPI_AVEncMPVDefaultBPictureCount, VT_UI4, 0);
        HRESULT hr = transform_->SetOutputType(0, out.Get(), 0);
        if (FAILED(hr)) {
            reason = hr_text("SetOutputType", hr);
            return false;
        }

        for (DWORD i = 0;; ++i) {
            Com<IMFMediaType> in;
            if (FAILED(transform_->GetInputAvailableType(0, i, &in))) {
                reason = "the encoder does not accept NV12 input";
                return false;
            }
            GUID sub{};
            if (SUCCEEDED(in->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                MFSetAttributeSize(in.Get(), MF_MT_FRAME_SIZE, params_.width, params_.height);
                MFSetAttributeRatio(in.Get(), MF_MT_FRAME_RATE, params_.fps, 1);
                MFSetAttributeRatio(in.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
                in->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
                hr = transform_->SetInputType(0, in.Get(), 0);
                if (FAILED(hr)) {
                    reason = hr_text("SetInputType", hr);
                    return false;
                }
                break;
            }
        }
        MFT_OUTPUT_STREAM_INFO info{};
        if (SUCCEEDED(transform_->GetOutputStreamInfo(0, &info))) {
            provides_samples_ = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                                 MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;
            out_size_ = info.cbSize ? info.cbSize : 1u << 20;
        }
        Com<IMFMediaType> current;
        if (SUCCEEDED(transform_->GetOutputCurrentType(0, &current))) {
            UINT32 blob = 0;
            if (SUCCEEDED(current->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &blob)) && blob) {
                header_.resize(blob);
                current->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header_.data(), blob, nullptr);
            }
        }
        return true;
    }

    bool setup_converter(ID3D11Device* device, std::string& reason) {
        device_ = device;
        device_->GetImmediateContext(&context_);
        if (FAILED(device_.As(&video_device_)) || FAILED(context_.As(&video_context_))) {
            reason = "the GPU has no D3D11 video processor";
            return false;
        }
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = desc.OutputWidth = params_.width;
        desc.InputHeight = desc.OutputHeight = params_.height;
        desc.InputFrameRate = {params_.fps, 1};
        desc.OutputFrameRate = {params_.fps, 1};
        desc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED;
        HRESULT hr = video_device_->CreateVideoProcessorEnumerator(&desc, &enumerator_);
        if (FAILED(hr)) {
            reason = hr_text("CreateVideoProcessorEnumerator", hr);
            return false;
        }
        hr = video_device_->CreateVideoProcessor(enumerator_.Get(), 0, &processor_);
        if (FAILED(hr)) {
            reason = hr_text("CreateVideoProcessor", hr);
            return false;
        }
        D3D11_TEXTURE2D_DESC td{};
        td.Width = params_.width;
        td.Height = params_.height;
        td.MipLevels = td.ArraySize = 1;
        td.Format = DXGI_FORMAT_NV12;
        td.SampleDesc.Count = 1;
        td.Usage = D3D11_USAGE_DEFAULT;
        td.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        for (auto& t : nv12_) {
            hr = device_->CreateTexture2D(&td, nullptr, &t);
            if (FAILED(hr)) {
                reason = hr_text("create NV12 texture", hr);
                return false;
            }
        }
        // RGB (full range) in; BT.709 limited-range YCbCr out. The headset must decode with the
        // same assumption; unverified on hardware.
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE in_cs{};
        in_cs.RGB_Range = 0;
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE out_cs{};
        out_cs.YCbCr_Matrix = 1;
        out_cs.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
        video_context_->VideoProcessorSetStreamColorSpace(processor_.Get(), 0, &in_cs);
        video_context_->VideoProcessorSetOutputColorSpace(processor_.Get(), &out_cs);
        return true;
    }

    bool convert(ID3D11Texture2D* source, ID3D11Texture2D* target, std::string& error) {
        D3D11_TEXTURE2D_DESC sd{};
        source->GetDesc(&sd);
        if (sd.Width != params_.width || sd.Height != params_.height)
            return fail(error, "picture size changed under the encoder");
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv{};
        iv.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        Com<ID3D11VideoProcessorInputView> in_view;
        HRESULT hr = video_device_->CreateVideoProcessorInputView(source, enumerator_.Get(), &iv, &in_view);
        if (FAILED(hr)) {
            UINT in_flags = 0, out_flags = 0;
            enumerator_->CheckVideoProcessorFormat(sd.Format, &in_flags);
            enumerator_->CheckVideoProcessorFormat(DXGI_FORMAT_NV12, &out_flags);
            char extra[160];
            std::snprintf(extra, sizeof(extra), "CreateVideoProcessorInputView (format %u bind 0x%x in-support 0x%x, NV12 out-support 0x%x)",
                          unsigned(sd.Format), unsigned(sd.BindFlags), in_flags, out_flags);
            return fail(error, hr_text(extra, hr));
        }
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov{};
        ov.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        Com<ID3D11VideoProcessorOutputView> out_view;
        hr = video_device_->CreateVideoProcessorOutputView(target, enumerator_.Get(), &ov, &out_view);
        if (FAILED(hr)) return fail(error, hr_text("CreateVideoProcessorOutputView", hr));
        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = in_view.Get();
        hr = video_context_->VideoProcessorBlt(processor_.Get(), out_view.Get(), 0, 1, &stream);
        if (FAILED(hr)) return fail(error, hr_text("VideoProcessorBlt", hr));
        return true;
    }

    // Reads every queued event without blocking.
    void pump_events(std::string& error) {
        for (;;) {
            Com<IMFMediaEvent> ev;
            const HRESULT hr = events_->GetEvent(MF_EVENT_FLAG_NO_WAIT, &ev);
            if (hr == MF_E_NO_EVENTS_AVAILABLE) {
                collect_output(error);
                return;
            }
            if (FAILED(hr)) {
                error = hr_text("GetEvent", hr);
                return;
            }
            MediaEventType type = MEUnknown;
            ev->GetType(&type);
            if (type == METransformNeedInput) ++need_input_;
            else if (type == METransformHaveOutput) ++have_output_;
            else if (type == MEError) {
                HRESULT status = S_OK;
                ev->GetStatus(&status);
                error = hr_text("encoder event", status);
                return;
            }
        }
    }

    void collect_output(std::string& error) {
        while (have_output_ > 0) {
            --have_output_;
            MFT_OUTPUT_DATA_BUFFER buf{};
            Com<IMFSample> own;
            if (!provides_samples_) {
                MFCreateSample(&own);
                Com<IMFMediaBuffer> mb;
                MFCreateMemoryBuffer(out_size_, &mb);
                own->AddBuffer(mb.Get());
                buf.pSample = own.Get();
            }
            DWORD status = 0;
            const HRESULT hr = transform_->ProcessOutput(0, 1, &buf, &status);
            if (FAILED(hr)) {
                error = hr_text("ProcessOutput", hr);
                return;
            }
            Com<IMFSample> sample;
            sample.Attach(provides_samples_ ? buf.pSample : nullptr);
            IMFSample* use = provides_samples_ ? sample.Get() : own.Get();
            if (buf.pEvents) buf.pEvents->Release();
            if (!use) continue;
            Com<IMFMediaBuffer> contiguous;
            if (FAILED(use->ConvertToContiguousBuffer(&contiguous))) continue;
            BYTE* data = nullptr;
            DWORD len = 0;
            if (FAILED(contiguous->Lock(&data, nullptr, &len))) continue;
            EncodedFrame frame;
            frame.data.assign(data, data + len);
            contiguous->Unlock();
            const NalSummary nals = scan_nals(frame.data.data(), frame.data.size());
            frame.keyframe = nals.idr;
            if (frame.keyframe && !(nals.vps && nals.sps && nals.pps) && !header_.empty()) {
                frame.data.insert(frame.data.begin(), header_.begin(), header_.end());
            }
            pending_.push_back(std::move(frame));
        }
    }

    // Sleep(1) lasts up to 15.6 ms unless the process raised the timer resolution, and the encoder
    // answers within a few milliseconds: polling with it turned every encode into a multiple of
    // 15 ms (a constant 13 ms in the performance panel). A high-resolution timer waits ~0.2 ms.
    void short_sleep() {
        if (!timer_) timer_ = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
        LARGE_INTEGER due;
        due.QuadPart = -2000;  // 200 microseconds, in 100 ns units (negative = relative)
        if (timer_ && SetWaitableTimer(timer_, &due, 0, nullptr, nullptr, FALSE)) {
            WaitForSingleObject(timer_, 5);
            return;
        }
        SwitchToThread();
    }

    template <class Pred>
    bool wait_for(Pred pred, int ms, std::string& error) {
        const auto end = std::chrono::steady_clock::now() + std::chrono::milliseconds(ms);
        for (;;) {
            pump_events(error);
            if (!error.empty()) return false;
            if (pred()) return true;
            if (std::chrono::steady_clock::now() >= end) return false;
            short_sleep();
        }
    }

    EncoderParams params_;
    std::string name_ = "Media Foundation HEVC";
    std::string unapplied_;
    bool com_ = false, started_ = false, async_ = false, provides_samples_ = false;
    Com<IMFTransform> transform_;
    Com<IMFMediaEventGenerator> events_;
    Com<ICodecAPI> codec_;
    Com<IMFDXGIDeviceManager> manager_;
    Com<ID3D11Device> device_;
    Com<ID3D11DeviceContext> context_;
    Com<ID3D11VideoDevice> video_device_;
    Com<ID3D11VideoContext> video_context_;
    Com<ID3D11VideoProcessorEnumerator> enumerator_;
    Com<ID3D11VideoProcessor> processor_;
    Com<ID3D11Texture2D> nv12_[kRing];
    unsigned next_ = 0;
    uint64_t index_ = 0;
    DWORD out_size_ = 1u << 20;
    int need_input_ = 0, have_output_ = 0;
    std::vector<uint8_t> header_;
    uint32_t current_qp_ = 0;
    std::deque<EncodedFrame> pending_;
    HANDLE timer_ = nullptr;
};

}  // namespace

std::unique_ptr<FrameEncoder> make_mf_encoder(ID3D11Device* device, const EncoderParams& params,
                                              std::string& reason) {
    auto encoder = std::make_unique<MfEncoder>();
    if (!encoder->init(device, params, reason)) return nullptr;
    return encoder;
}

}  // namespace ulnk::video
