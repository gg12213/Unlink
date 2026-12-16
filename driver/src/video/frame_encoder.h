#pragma once
// The boundary between capture and encoding. An encoder takes a GPU texture the driver owns
// and returns one HEVC access unit in Annex B form (keyframes carry VPS, SPS and PPS, see
// docs/driver-link.md). Encoders run on the display worker thread, never inside Present().
#include <d3d11.h>

#include <cstdint>
#include <memory>
#include <string>
#include <vector>

namespace ulnk::video {

struct EncoderParams {
    uint32_t width = 0, height = 0;
    uint32_t fps = 72;
    uint32_t bitrate_kbps = 100000;
    // Lowest quantiser the encoder may use, fixed for the life of the encoder: the NVIDIA transform
    // accepts a new value mid-stream and ignores it. Picture size is steered with set_bitrate().
    uint32_t min_qp = 36;
    // Every picture a keyframe. The headset-side handling of predicted pictures (frame-type flags in
    // the metadata) is unverified; intra-only streams are what has been seen working, and a lost
    // picture cannot corrupt the next one.
    bool intra_only = true;
    // Rate-control (VBV) buffer in bytes; 0 picks one from the bit rate and frame rate.
    uint32_t buffer_bytes = 0;
};

struct EncodedFrame {
    std::vector<uint8_t> data;
    bool keyframe = false;
};

class FrameEncoder {
public:
    virtual ~FrameEncoder() = default;
    virtual const char* name() const = 0;
    // Changes the average bit rate from the next picture on, without rebuilding the encoder.
    virtual bool set_bitrate(uint32_t kbps) = 0;
    // Encodes one picture. Returns false when no output was produced (error or encoder
    // latency); `error` is set only for errors.
    virtual bool encode(ID3D11Texture2D* texture, bool force_keyframe, EncodedFrame& out,
                        std::string& error) = 0;
};

// Picks the best available encoder for `device`. Returns nullptr and sets `reason` when none
// is implemented. Hardware only (NVENC, AMF or QuickSync via
// Media Foundation); there is no software fallback.
std::unique_ptr<FrameEncoder> make_encoder(ID3D11Device* device, const EncoderParams& params,
                                           std::string& reason);

}  // namespace ulnk::video
