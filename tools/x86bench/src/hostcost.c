// What the host CPU charges for the instruction sequences a translator can choose
// between. These run only in the native arm64 build (engine `native`) and answer
// design questions without building anything: for example, how much a `dmb ish`
// per access costs against `ldapr`/`stlr` on the same loop, or how deep the
// return predictor goes.
//
// Every variant computes the same checksum as its plain counterpart.
#include "harness.h"

#if defined(__aarch64__)
enum { WORDS = 64 * 1024 / 8 };

static uint64_t *src_words, *dst_words;
static void words_setup(void) {
    if (!src_words) {
        src_words = bench_buffer(WORDS * 8, 1);
        dst_words = bench_buffer(WORDS * 8, 2);
    }
}

// One copy loop per ordering scheme, identical apart from the marked lines.
#define COPY_LOOP(name, what, pre_load, load, post_load, pre_store, store)                         \
    KERNEL(name, "hostcost", 6000, 0, what) {                                                    \
        words_setup();                                                                           \
        for (uint64_t it = 0; it < n; it++) {                                                    \
            const uint64_t *s = src_words;                                                       \
            uint64_t *d = dst_words, c = WORDS, v;                                               \
            __asm__ volatile("1:\n" pre_load load post_load pre_store store                      \
                             "add %[s], %[s], #8\n add %[d], %[d], #8\n subs %[c], %[c], #1\n b.ne 1b\n" \
                             : [s] "+r"(s), [d] "+r"(d), [c] "+r"(c), [v] "=&r"(v)               \
                             :                                                                   \
                             : "memory", "cc");                                                  \
        }                                                                                        \
        return hash_bytes(dst_words, 64);                                                        \
    }

COPY_LOOP(hc_copy_plain, "64 KiB word copy: plain ldr/str (hardware TSO or no ordering)", "",
          "ldr %[v], [%[s]]\n", "", "", "str %[v], [%[d]]\n")
COPY_LOOP(hc_copy_dmb_both, "64 KiB word copy: dmb ish before every load and store", "dmb ish\n",
          "ldr %[v], [%[s]]\n", "", "dmb ish\n", "str %[v], [%[d]]\n")
COPY_LOOP(hc_copy_half_barriers, "64 KiB word copy: ldr; dmb ishld and dmb ish; str", "",
          "ldr %[v], [%[s]]\n", "dmb ishld\n", "dmb ish\n", "str %[v], [%[d]]\n")
COPY_LOOP(hc_copy_ldar_stlr, "64 KiB word copy: ldar/stlr (acquire/release)", "", "ldar %[v], [%[s]]\n", "",
          "", "stlr %[v], [%[d]]\n")
COPY_LOOP(hc_copy_ldapr_stlr, "64 KiB word copy: ldapr/stlr (FEAT_LRCPC, FEX's TSO scheme)", "",
          "ldapr %[v], [%[s]]\n", "", "", "stlr %[v], [%[d]]\n")
COPY_LOOP(hc_copy_stlr_only, "64 KiB word copy: plain loads, stlr stores", "", "ldr %[v], [%[s]]\n", "", "",
          "stlr %[v], [%[d]]\n")

// 128-bit copies: SSE moves have no acquire/release form, so vector TSO is barriers.
KERNEL(hc_copy_q_plain, "hostcost", 20000, 0, "64 KiB 16-byte copy: ldr q/str q") {
    words_setup();
    for (uint64_t it = 0; it < n; it++) {
        const uint64_t *s = src_words;
        uint64_t *d = dst_words, c = WORDS / 2;
        __asm__ volatile("1: ldr q0, [%[s]], #16\n str q0, [%[d]], #16\n subs %[c], %[c], #1\n b.ne 1b\n"
                         : [s] "+r"(s), [d] "+r"(d), [c] "+r"(c) : : "v0", "memory", "cc");
    }
    return hash_bytes(dst_words, 64);
}

KERNEL(hc_copy_q_dmb, "hostcost", 2000, 0, "64 KiB 16-byte copy: dmb ish before each ldr q and str q") {
    words_setup();
    for (uint64_t it = 0; it < n; it++) {
        const uint64_t *s = src_words;
        uint64_t *d = dst_words, c = WORDS / 2;
        __asm__ volatile("1: dmb ish\n ldr q0, [%[s]], #16\n dmb ish\n str q0, [%[d]], #16\n subs %[c], %[c], #1\n b.ne 1b\n"
                         : [s] "+r"(s), [d] "+r"(d), [c] "+r"(c) : : "v0", "memory", "cc");
    }
    return hash_bytes(dst_words, 64);
}

// Return prediction: `bl`/`ret` recursion of a given depth, and the same with a
// `br` return, which is what a translator without a return stack emits.
__attribute__((naked, noinline)) static void rec_ret(uint64_t depth) {
    __asm__("cbz x0, 1f\n stp x29, x30, [sp, #-16]!\n sub x0, x0, #1\n bl _rec_ret\n ldp x29, x30, [sp], #16\n 1: ret\n");
}

__attribute__((naked, noinline)) static void rec_br(uint64_t depth) {
    __asm__("cbz x0, 1f\n stp x29, x30, [sp, #-16]!\n sub x0, x0, #1\n bl _rec_br\n ldp x29, x30, [sp], #16\n 1: br x30\n");
}

#define REC_KERNEL(name, fn, depth, n_, what)                    \
    KERNEL(name, "hostcost", n_, 0, what) {                      \
        for (uint64_t i = 0; i < n; i++) fn(depth);              \
        return n * depth;                                        \
    }

REC_KERNEL(hc_ret_depth16, rec_ret, 16, 3000000, "bl/ret recursion 16 deep (within the return stack)")
REC_KERNEL(hc_ret_depth128, rec_ret, 128, 300000, "bl/ret recursion 128 deep (past the return stack)")
REC_KERNEL(hc_br_depth16, rec_br, 16, 3000000, "bl then br x30 return, 16 deep (no return-stack use)")
REC_KERNEL(hc_br_depth128, rec_br, 128, 300000, "bl then br x30 return, 128 deep")

// Saving guest flags through NZCV, as FEX does at block boundaries without FlagM.
KERNEL(hc_nzcv_roundtrip, "hostcost", 30000000, 0, "adds, mrs nzcv, msr nzcv, b.cs (flags through a register)") {
    uint64_t a = 0, f;
    for (uint64_t i = 0; i < n; i++)
        __asm__ volatile("adds %[a], %[a], %[i]\n mrs %[f], nzcv\n add %[a], %[a], #3\n msr nzcv, %[f]\n b.cc 1f\n add %[a], %[a], #1\n 1:\n"
                         : [a] "+r"(a), [f] "=&r"(f)
                         : [i] "r"(i * 0x9e3779b97f4a7c15ull)
                         : "cc");
    return a;
}

KERNEL(hc_flags_materialized, "hostcost", 30000000, 0, "adds, then cset CF/ZF/SF/OF into bytes and store them (eager flags)") {
    uint8_t flags[8];
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t c, z, s, o;
        __asm__ volatile("adds %[a], %[a], %[i]\n cset %[c], cs\n cset %[z], eq\n cset %[s], mi\n cset %[o], vs\n"
                         "strb %w[c], [%[f]]\n strb %w[z], [%[f], #1]\n strb %w[s], [%[f], #2]\n strb %w[o], [%[f], #3]\n"
                         : [a] "+r"(a), [c] "=&r"(c), [z] "=&r"(z), [s] "=&r"(s), [o] "=&r"(o)
                         : [i] "r"(i * 0x9e3779b97f4a7c15ull), [f] "r"(flags)
                         : "cc", "memory");
        a += flags[0];
    }
    return a;
}
#endif
