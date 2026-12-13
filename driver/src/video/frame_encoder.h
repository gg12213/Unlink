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
    uint32_t key_min_qp = 34;  // floor used for keyframes when predicted pictures are on
    uint32_t min_qp = 36;  // quality floor that keeps keyframes inside the single-frame limit
    // Every picture a keyframe. The headset-side handling of predicted pictures (frame-type flags in
    // the metadata) is unverified; intra-only streams are what has been seen working, and a lost
    // picture cannot corrupt the next one.
    bool intra_only = true;
};

struct EncodedFrame {
    std::vector<uint8_t> data;
    bool keyframe = false;
};

class FrameEncoder {
public:
    virtual ~FrameEncoder() = default;
    virtual const char* name() const = 0;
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
