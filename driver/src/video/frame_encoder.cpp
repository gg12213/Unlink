#include "video/frame_encoder.h"

namespace ulnk::video {

std::unique_ptr<FrameEncoder> make_encoder(ID3D11Device*, const EncoderParams&, std::string& reason) {
    reason = "no GPU encoder is implemented yet";
    return nullptr;
}

}  // namespace ulnk::video
