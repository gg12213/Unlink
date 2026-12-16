#pragma once
// Steers the encoder's bit rate so each encoded picture fits one frame to the headset
// (262,140 bytes) while staying as sharp as the scene allows. The rate drops at once when
// pictures get close to the limit and climbs back once they have been comfortably small for a
// while, so one busy scene does not cost quality for the rest of the session.
//
// The bit rate is the knob because it can be changed between pictures; the NVIDIA encoder ignores
// a quantiser floor changed mid-stream (measured with tests/encoder_probe.cpp).
// Pure logic, no clock: time is counted in pictures. Tested by tests/rate_control_test.cpp.
#include <algorithm>
#include <cstddef>
#include <cstdint>

namespace ulnk::video {

// Largest picture that is sent: under the 262,140-byte frame payload limit with room to spare.
constexpr size_t kMaxPicture = 255000;

// The average bit rate at which pictures still have headroom for peaks: an average picture of
// 0.6 of the limit. (The official client's largest pictures are 1.4 to 1.9 times its median.)
inline uint32_t fitting_bitrate_kbps(uint32_t requested_kbps, uint32_t fps) {
    const uint64_t cap = uint64_t(kMaxPicture) * 6 / 10 * 8 * (fps ? fps : 72) / 1000;
    return uint32_t((std::min<uint64_t>)(requested_kbps, cap));
}

// Rate-control buffer in bytes (the unit Media Foundation takes): 1.4 average pictures, and
// never more than one picture may be.
inline uint32_t vbv_buffer_bytes(uint32_t bitrate_kbps, uint32_t fps) {
    const uint64_t per_picture = uint64_t(bitrate_kbps) * 1000 / 8 / (fps ? fps : 72);
    return uint32_t((std::min<uint64_t>)(per_picture * 14 / 10, kMaxPicture * 9 / 10));
}

class RateController {
public:
    static constexpr size_t kTarget = 190000;   // where a too-large picture is steered to
    static constexpr size_t kNear = 225000;     // above this the rate drops before anything is lost
    static constexpr size_t kComfort = 165000;  // below this the rate may climb
    static constexpr uint32_t kMinKbps = 5000;

    RateController(uint32_t requested_kbps, uint32_t fps)
        : fps_(fps ? fps : 72), cap_(fitting_bitrate_kbps(requested_kbps, fps)) {
        reset();
    }

    void reset() {
        rate_ = cap_;
        key_rate_ = clamp(cap_ * 7ull / 10);
        calm_ = 0;
        hold_ = fps_;
        since_drop_ = 0;
    }

    uint32_t cap() const { return cap_; }
    // The bit rate to encode the next picture at. Keyframes are far larger and have their own.
    uint32_t rate(bool keyframe) const { return keyframe ? (std::min)(key_rate_, rate_) : rate_; }

    // Reports one encoded picture. Returns false if it is too large to send; the caller drops it
    // and asks the encoder for a keyframe.
    bool picture(size_t bytes, bool keyframe) {
        const bool fits = bytes <= kMaxPicture;
        if (keyframe) {
            const uint32_t used = rate(true);
            if (!fits) key_rate_ = scaled(used, bytes, 30, 80);
            else if (bytes > kNear) key_rate_ = clamp(used * 9ull / 10);
            else if (bytes < kComfort) key_rate_ = clamp(used * 115ull / 100);
            return fits;
        }
        ++since_drop_;
        if (!fits || bytes > kNear) {
            // A rate that had to drop again soon after climbing is retried less eagerly.
            if (since_drop_ < hold_ * 3) hold_ = (std::min)(hold_ * 2, fps_ * 8);
            rate_ = fits ? clamp(rate_ * 85ull / 100) : scaled(rate_, bytes, 40, 80);
            calm_ = 0;
            since_drop_ = 0;
            return fits;
        }
        if (since_drop_ > fps_ * 30) hold_ = fps_;
        if (bytes >= kComfort) {
            calm_ = 0;
            return true;
        }
        if (++calm_ >= hold_ && rate_ < cap_) {
            rate_ = clamp(rate_ * 108ull / 100 + 500);
            // After the first step the rest follow at four a second.
            calm_ = hold_ - (std::min)(hold_, (std::max)(fps_ / 4, 1u));
        }
        return true;
    }

private:
    uint32_t clamp(uint64_t kbps) const {
        return uint32_t((std::min<uint64_t>)((std::max<uint64_t>)(kbps, (std::min)(kMinKbps, cap_)), cap_));
    }
    // `kbps` scaled by how far `bytes` is over the target, kept within [lo, hi] percent.
    uint32_t scaled(uint32_t kbps, size_t bytes, unsigned lo, unsigned hi) const {
        const uint64_t percent = (std::min<uint64_t>)((std::max<uint64_t>)(uint64_t(kTarget) * 100 / bytes, lo), hi);
        return clamp(kbps * percent / 100);
    }

    uint32_t fps_, cap_, rate_ = 0, key_rate_ = 0;
    uint32_t calm_ = 0, hold_ = 72, since_drop_ = 0;
};

}  // namespace ulnk::video
