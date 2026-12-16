// Hardware probe for the Media Foundation HEVC encoder. Usage: encoder_probe <out.hevc> [width height fps kbps frames]
// Encodes a moving test pattern on the GPU, writes the Annex B stream, and checks the contract in
// docs/driver-link.md: keyframes carry VPS/SPS/PPS, a forced keyframe really is one.
#include <d3d11.h>
#include <wrl/client.h>

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <vector>

#include "video/frame_encoder.h"
#include "video/rate_control.h"

using Microsoft::WRL::ComPtr;
using namespace ulnk::video;

static bool has_nal(const std::vector<uint8_t>& d, unsigned want_lo, unsigned want_hi) {
    for (size_t i = 0; i + 4 < d.size(); ++i)
        if (d[i] == 0 && d[i + 1] == 0 && (d[i + 2] == 1 || (d[i + 2] == 0 && d[i + 3] == 1))) {
            const size_t h = d[i + 2] == 1 ? i + 3 : i + 4;
            if (h >= d.size()) break;
            const unsigned t = (d[h] >> 1) & 0x3f;
            if (t >= want_lo && t <= want_hi) return true;
            i = h;
        }
    return false;
}

int main(int argc, char** argv) {
    if (argc < 2) {
        std::fputs("usage: encoder_probe <out.hevc> [width height fps kbps frames]\n", stderr);
        return 64;
    }
    EncoderParams params;
    params.width = argc > 2 ? unsigned(std::atoi(argv[2])) : 1920;
    params.height = argc > 3 ? unsigned(std::atoi(argv[3])) : 1088;
    params.fps = argc > 4 ? unsigned(std::atoi(argv[4])) : 72;
    params.bitrate_kbps = argc > 5 ? unsigned(std::atoi(argv[5])) : 100000;
    const int frames = argc > 6 ? std::atoi(argv[6]) : 120;
    if (const char* v = std::getenv("PROBE_PREDICTED")) params.intra_only = std::atoi(v) == 0;
    if (const char* v = std::getenv("PROBE_MINQP")) params.min_qp = unsigned(std::atoi(v));
    // PROBE_CONTROL runs the driver's rate controller and counts what would have been sent.
    const bool control = std::getenv("PROBE_CONTROL") != nullptr;
    RateController rate(params.bitrate_kbps, params.fps);
    if (control) params.bitrate_kbps = rate.cap();
    uint32_t applied = params.bitrate_kbps;
    bool want_key = false;
    size_t sent = 0, too_large = 0, sent_bytes = 0;
    if (const char* v = std::getenv("PROBE_BUFFER")) params.buffer_bytes = unsigned(std::atoi(v));
    // Every N frames the picture switches between the clean pattern and heavy noise (scene cuts).
    const int cuts = std::getenv("PROBE_CUTS") ? std::atoi(std::getenv("PROBE_CUTS")) : 0;
    // From frame PROBE_RATE_FRAME on, the bit rate is PROBE_RATE_TO kb/s (tests changing it mid-stream).
    const int rate_frame = std::getenv("PROBE_RATE_FRAME") ? std::atoi(std::getenv("PROBE_RATE_FRAME")) : -1;
    const int amplitude = std::getenv("PROBE_AMPLITUDE") ? std::atoi(std::getenv("PROBE_AMPLITUDE")) : 3;
    const int rate_to = std::getenv("PROBE_RATE_TO") ? std::atoi(std::getenv("PROBE_RATE_TO")) : 0;
    std::vector<size_t> sizes;

    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    D3D_FEATURE_LEVEL level;
    if (FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                                 D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
                                 D3D11_SDK_VERSION, &device, &level, &context))) {
        std::fputs("no D3D11 device\n", stderr);
        return 2;
    }
    ComPtr<ID3D10Multithread> mt;
    if (SUCCEEDED(device.As(&mt))) mt->SetMultithreadProtected(TRUE);

    std::string reason;
    auto encoder = make_encoder(device.Get(), params, reason);
    if (!encoder) {
        std::fprintf(stderr, "no encoder: %s\n", reason.c_str());
        return 3;
    }
    std::printf("encoder: %s\n", encoder->name());

    D3D11_TEXTURE2D_DESC td{};
    td.Width = params.width;
    td.Height = params.height;
    td.MipLevels = td.ArraySize = 1;
    td.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_DEFAULT;
    td.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    ComPtr<ID3D11Texture2D> texture;
    if (FAILED(device->CreateTexture2D(&td, nullptr, &texture))) return 4;

    std::FILE* out = nullptr;
    if (fopen_s(&out, argv[1], "wb") != 0) return 5;
    std::vector<uint8_t> pixels(size_t(params.width) * params.height * 4);
    size_t total = 0, keyframes = 0, produced = 0, largest = 0;
    int bad = 0;
    bool noise = std::getenv("PROBE_NOISE") != nullptr;
    uint32_t seed = 12345;
    double encode_ms = 0;
    for (int f = 0; f < frames; ++f) {
        // A coloured gradient with a moving bar, so the codec has real motion to code.
        if (cuts > 0) noise = (f / cuts) % 2 == 1;
        if (f == rate_frame) std::printf("bitrate change accepted: %d\n", int(encoder->set_bitrate(uint32_t(rate_to))));
        const uint32_t bar = uint32_t(f * 16) % params.width;
        for (uint32_t y = 0; y < params.height; ++y)
            for (uint32_t x = 0; x < params.width; ++x) {
                uint8_t* p = &pixels[(size_t(y) * params.width + x) * 4];
                const bool in_bar = x >= bar && x < bar + 48;
                p[0] = in_bar ? 255 : uint8_t(x * 255 / params.width);
                p[1] = in_bar ? 255 : uint8_t(y * 255 / params.height);
                p[2] = in_bar ? 255 : uint8_t(128 + 100 * ((f / 8) % 2));
                p[3] = 255;
                if (noise) {
                    seed = seed * 1664525u + 1013904223u;
                    const int n = int(seed >> 24) - 128;
                    for (int c = 0; c < 3; ++c) p[c] = uint8_t(std::clamp(int(p[c]) + n / amplitude, 0, 255));
                }
            }
        context->UpdateSubresource(texture.Get(), 0, nullptr, pixels.data(), params.width * 4, 0);
        const bool force = f == 0 || f == frames / 2 || want_key;
        if (control) {
            const uint32_t want = rate.rate(force);
            if (want != applied && encoder->set_bitrate(want)) applied = want;
            if (force) want_key = true;
        }
        EncodedFrame frame;
        std::string error;
        const auto t0 = std::chrono::steady_clock::now();
        const bool got = encoder->encode(texture.Get(), force, frame, error);
        encode_ms += std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
        if (!error.empty()) {
            std::fprintf(stderr, "frame %d error: %s\n", f, error.c_str());
            if (++bad >= 3) break;
            continue;
        }
        if (!got) continue;
        ++produced;
        sizes.push_back(frame.data.size());
        if (control) {
            if (frame.keyframe) want_key = false;
            if (rate.picture(frame.data.size(), frame.keyframe)) ++sent, sent_bytes += frame.data.size();
            else ++too_large, want_key = true;
        }
        total += frame.data.size();
        if (frame.data.size() > largest) largest = frame.data.size();
        std::fwrite(frame.data.data(), 1, frame.data.size(), out);
        if (frame.keyframe) {
            ++keyframes;
            std::printf("keyframe at frame %d: %zu bytes\n", f, frame.data.size());
            if (!(has_nal(frame.data, 32, 32) && has_nal(frame.data, 33, 33) && has_nal(frame.data, 34, 34))) {
                std::fprintf(stderr, "frame %d: keyframe without VPS/SPS/PPS\n", f);
                ++bad;
            }
        }
        if (f == 0 && !frame.keyframe) {
            std::fputs("first frame is not a keyframe\n", stderr);
            ++bad;
        }
    }
    std::fclose(out);
    if (control)
        std::printf("controlled: sent=%zu too_large=%zu mean_sent=%zu\n", sent, too_large, sent ? sent_bytes / sent : 0);
    if (rate_frame > 0 && sizes.size() > size_t(rate_frame) + 8) {
        size_t before = 0, after = 0, nb = 0, na = 0;
        for (size_t i = 8; i < sizes.size(); ++i) {
            if (int(i) == frames / 2) continue;  // the forced keyframe
            if (int(i) < rate_frame) before += sizes[i], ++nb;
            else if (int(i) >= rate_frame + 4) after += sizes[i], ++na;
        }
        std::printf("mean bytes before the change=%zu after=%zu\n", nb ? before / nb : 0, na ? after / na : 0);
    }
    if (!sizes.empty()) {
        std::vector<size_t> sorted = sizes;
        std::sort(sorted.begin(), sorted.end());
        size_t over = 0;
        for (size_t s : sizes) over += s > 255000;
        std::printf("p50=%zu p95=%zu over_limit=%zu\n", sorted[sorted.size() / 2], sorted[sorted.size() * 95 / 100], over);
    }
    std::printf("frames in=%d out=%zu keyframes=%zu bytes=%zu largest=%zu (limit 262140) avg_encode=%.2f ms\n",
                frames, produced, keyframes, total, largest, encode_ms / frames);
    if (produced == 0) return 6;
    if (keyframes < 2) {
        std::fputs("forced keyframe did not produce a second keyframe\n", stderr);
        return 7;
    }
    return bad ? 8 : 0;
}
