// Unit tests for the video bit-rate controller (no GPU).
#include <cstdio>

#include "video/rate_control.h"

using namespace ulnk::video;

static int failures = 0;
#define CHECK(x) \
    do { if (!(x)) { std::fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #x); ++failures; } } while (0)

int main() {
    // The average is capped so pictures have headroom; a lower request is left alone.
    CHECK(fitting_bitrate_kbps(100000, 72) == 88128);
    CHECK(fitting_bitrate_kbps(50000, 72) == 50000);
    CHECK(fitting_bitrate_kbps(200000, 120) == 146880);
    // The buffer is in bytes and below one maximum picture.
    CHECK(vbv_buffer_bytes(72000, 72) == 175000);
    CHECK(vbv_buffer_bytes(500000, 72) < kMaxPicture);

    {  // An oversized picture is refused and the rate drops at once.
        RateController c(100000, 72);
        const uint32_t before = c.rate(false);
        CHECK(!c.picture(400000, false));
        CHECK(c.rate(false) < before * 6 / 10);
    }
    {  // A picture close to the limit is sent, and the rate drops before one is lost.
        RateController c(100000, 72);
        const uint32_t before = c.rate(false);
        CHECK(c.picture(240000, false));
        CHECK(c.rate(false) < before);
    }
    {  // After a busy scene the rate comes all the way back, but not instantly.
        RateController c(100000, 72);
        for (int i = 0; i < 6; ++i) c.picture(500000, false);
        const uint32_t low = c.rate(false);
        CHECK(low < c.cap() / 5);
        for (int i = 0; i < 60; ++i) c.picture(30000, false);
        CHECK(c.rate(false) == low);
        for (int i = 0; i < 72 * 30; ++i) c.picture(100000, false);
        CHECK(c.rate(false) == c.cap());
    }
    {  // Pictures between comfortable and near the limit hold the rate where it is.
        RateController c(100000, 72);
        c.picture(400000, false);
        const uint32_t held = c.rate(false);
        for (int i = 0; i < 2000; ++i) c.picture(200000, false);
        CHECK(c.rate(false) == held);
    }
    {  // Repeated overshoots never take the rate to zero.
        RateController c(100000, 72);
        for (int i = 0; i < 100; ++i) c.picture(2000000, false);
        CHECK(c.rate(false) == RateController::kMinKbps);
    }
    {  // Keyframes start below the cap and adapt separately from the pictures between them.
        RateController c(100000, 72);
        const uint32_t first = c.rate(true);
        CHECK(first < c.rate(false));
        CHECK(!c.picture(500000, true));
        CHECK(c.rate(true) < first);
        CHECK(c.rate(false) == c.cap());
        const uint32_t low = c.rate(true);
        CHECK(c.picture(60000, true));
        CHECK(c.rate(true) > low);
        for (int i = 0; i < 60; ++i) c.picture(60000, true);
        CHECK(c.rate(true) == c.cap());
    }
    {  // A new encoder starts from the top again.
        RateController c(100000, 72);
        c.picture(900000, false);
        c.reset();
        CHECK(c.rate(false) == c.cap());
    }
    if (!failures) std::puts("rate_control_test: ok");
    return failures ? 1 : 0;
}
