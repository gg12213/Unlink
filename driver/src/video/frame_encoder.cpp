#include "video/frame_encoder.h"

namespace ulnk::video {

std::unique_ptr<FrameEncoder> make_mf_encoder(ID3D11Device* device, const EncoderParams& params,
                                              std::string& reason);

std::unique_ptr<FrameEncoder> make_encoder(ID3D11Device* device, const EncoderParams& params,
                                           std::string& reason) {
    // Media Foundation's hardware HEVC encoder is NVENC on NVIDIA, AMF on AMD and QuickSync on
    // Intel. There is deliberately no software fallback: it cannot meet the latency budget.
    return make_mf_encoder(device, params, reason);
}

}  // namespace ulnk::video
