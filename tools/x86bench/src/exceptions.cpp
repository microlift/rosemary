// C++ exceptions unwinding through translated frames: the unwinder reads guest
// unwind info and restores guest registers frame by frame.
#include <stdexcept>

extern "C" {
#include "harness.h"
}

NOINLINE static uint64_t thrower(uint64_t depth, uint64_t v) {
    if (depth == 0) throw std::runtime_error("x86bench");
    uint64_t r = thrower(depth - 1, v * 3 + 1);
    CLOBBER();
    return r + 1;
}

KERNEL(rt_cxx_throw, "runtime", 2000, 0, "C++ throw/catch through 8 translated frames") {
    uint64_t caught = 0;
    for (uint64_t i = 0; i < n; i++) {
        try {
            caught += thrower(8, i);
        } catch (const std::exception &e) {
            caught += 1 + (e.what()[0] == 'x');
        }
    }
    return caught;
}
