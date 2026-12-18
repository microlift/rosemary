// Calls, returns and indirect transfers between functions.
//
// The first six are the `callbench` shapes from docs/design/x86-emulation-performance.md,
// so results stay comparable with its tables. Each callee is noinline and the empty asm
// keeps it from being turned into straight-line code.
#include "harness.h"

typedef uint64_t (*fn1)(uint64_t);

NOINLINE uint64_t leaf(uint64_t x) { CLOBBER(); return x * 3 + 1; }
NOINLINE uint64_t leaf2(uint64_t x) { CLOBBER(); return x ^ 0x55; }
NOINLINE uint64_t mid_direct(uint64_t x) { uint64_t r = leaf(x); CLOBBER(); return r + 1; }
static fn1 volatile vfp = leaf2;
NOINLINE uint64_t mid_indirect(uint64_t x) { uint64_t r = vfp(x); CLOBBER(); return r + 1; }
NOINLINE uint64_t d3(uint64_t x) { uint64_t r = mid_indirect(x); CLOBBER(); return r + 3; }
NOINLINE uint64_t d2(uint64_t x) { uint64_t r = d3(x); CLOBBER(); return r + 2; }
NOINLINE uint64_t d1(uint64_t x) { uint64_t r = d2(x); CLOBBER(); return r + 1; }
NOINLINE uint64_t fib(uint64_t n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
NOINLINE uint64_t deepb(uint64_t n);
NOINLINE uint64_t deepa(uint64_t n) { uint64_t r = n ? deepb(n - 1) : 0; CLOBBER(); return r + 1; }
NOINLINE uint64_t deepb(uint64_t n) { uint64_t r = n ? deepa(n - 1) : 0; CLOBBER(); return r + 2; }

KERNEL(call_leaf, "calls", 40000000, 0, "direct call to a leaf, return through the region boundary") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += leaf(a + i);
    return a;
}

KERNEL(call_direct2, "calls", 20000000, 0, "two nested direct calls") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += mid_direct(a + i);
    return a;
}

KERNEL(call_indirect, "calls", 40000000, 0, "monomorphic indirect call through a function pointer") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += vfp(a + i);
    return a;
}

KERNEL(call_nest_indirect, "calls", 10000000, 0, "four direct calls, then an indirect one") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += d1(a + i);
    return a;
}

// fib(25) or fib(26) per unit, so work stays linear in n.
KERNEL(call_fib, "calls", 300, 0, "recursive fib: calls and returns that stay inside one region") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += fib(25 + (i & 1));
    return a;
}

KERNEL(call_deep, "calls", 10000, 0, "recursion 1000 deep, past the hardware return predictor") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += deepa(1000);
    return a;
}

// One callee reached from 16 call sites in random order: every return goes to a
// different place, so a single indirect-branch history cannot predict it, but a
// return stack can. The 24-step loop keeps the callee from being trivial.
NOINLINE uint64_t poly_work(uint64_t x) {
    for (int i = 0; i < 24; i++) { x = x * 0x9e3779b97f4a7c15ull + i; CLOBBER(); }
    return x;
}

KERNEL(call_poly_sites, "calls", 3000000, 0, "one callee from 16 call sites in random order") {
    uint64_t a = 0, s = 0x1234567;
    for (uint64_t i = 0; i < n; i++) {
        switch (xorshift(&s) & 15) {
#define SITE(k) case k: a += poly_work(a + k); break;
            SITE(0) SITE(1) SITE(2) SITE(3) SITE(4) SITE(5) SITE(6) SITE(7)
            SITE(8) SITE(9) SITE(10) SITE(11) SITE(12) SITE(13) SITE(14) SITE(15)
#undef SITE
        }
    }
    return a;
}

#define TARGET(k) NOINLINE static uint64_t t##k(uint64_t x) { CLOBBER(); return (x ^ k) * (2 * k + 1); }
TARGET(0) TARGET(1) TARGET(2) TARGET(3) TARGET(4) TARGET(5) TARGET(6) TARGET(7)
#undef TARGET
static fn1 const targets[8] = {t0, t1, t2, t3, t4, t5, t6, t7};

KERNEL(call_megamorphic, "calls", 10000000, 0, "indirect call site with 8 targets chosen at random") {
    uint64_t a = 0, s = 0xabcdef;
    fn1 const *volatile table = targets;
    for (uint64_t i = 0; i < n; i++) a += table[xorshift(&s) & 7](a + i);
    return a;
}

// C++-style objects: a vtable pointer per object, a small virtual method.
typedef struct shape shape;
struct shape_vt { uint64_t (*area)(const shape *); uint64_t (*scale)(shape *, uint64_t); };
struct shape { const struct shape_vt *vt; uint64_t a, b; };
NOINLINE static uint64_t sq_area(const shape *s) { return s->a * s->a; }
NOINLINE static uint64_t sq_scale(shape *s, uint64_t k) { s->a += k; return s->a; }
NOINLINE static uint64_t re_area(const shape *s) { return s->a * s->b; }
NOINLINE static uint64_t re_scale(shape *s, uint64_t k) { s->a += k; s->b ^= k; return s->b; }
NOINLINE static uint64_t tr_area(const shape *s) { return s->a * s->b / 2; }
NOINLINE static uint64_t tr_scale(shape *s, uint64_t k) { s->b += k; return s->a; }
static const struct shape_vt vts[3] = {{sq_area, sq_scale}, {re_area, re_scale}, {tr_area, tr_scale}};

KERNEL(call_virtual, "calls", 10000000, 0, "virtual calls over a 256-object array of 3 classes") {
    static shape objs[256];
    uint64_t s = 99;
    for (int i = 0; i < 256; i++) objs[i] = (shape){&vts[xorshift(&s) % 3], i, i * 7};
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        shape *o = &objs[i & 255];
        a += o->vt->area(o);
        a ^= o->vt->scale(o, i & 3);
    }
    return a;
}

// Sibling calls through `jmp`: the last callee's `ret` returns to the first caller.
NOINLINE static uint64_t tail_c(uint64_t x, uint64_t d) { CLOBBER(); return x + d; }
static uint64_t (*volatile tail_next)(uint64_t, uint64_t) = tail_c;
NOINLINE static uint64_t tail_b(uint64_t x, uint64_t d) { CLOBBER(); __attribute__((musttail)) return tail_next(x ^ d, d + 1); }
NOINLINE static uint64_t tail_a(uint64_t x, uint64_t d) { CLOBBER(); __attribute__((musttail)) return tail_b(x * 3, d + 1); }

KERNEL(call_tail, "calls", 15000000, 0, "direct then indirect tail call (jmp), one ret") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += tail_a(a + i, i & 7);
    return a;
}

#if defined(__x86_64__)
// `push`/`pop` of every callee-saved register, the shape of a large C++ prologue.
__attribute__((naked, noinline)) static uint64_t heavy_frame(uint64_t x) {
    __asm__(
        "push %rbp\n mov %rsp, %rbp\n push %r15\n push %r14\n push %r13\n push %r12\n push %rbx\n"
        "sub $40, %rsp\n"
        "lea 1(%rdi), %rbx\n lea 2(%rdi), %r12\n lea 3(%rdi), %r13\n lea 4(%rdi), %r14\n lea 5(%rdi), %r15\n"
        "mov %rbx, (%rsp)\n mov %r12, 8(%rsp)\n"
        "add %r12, %rbx\n add %r14, %r13\n xor %r15, %rbx\n lea (%rbx,%r13), %rax\n add 8(%rsp), %rax\n"
        "add $40, %rsp\n pop %rbx\n pop %r12\n pop %r13\n pop %r14\n pop %r15\n pop %rbp\n ret\n");
}

KERNEL(call_heavy_frame, "calls", 15000000, 0, "callee that saves all callee-saved registers") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += heavy_frame(a + i);
    return a;
}

// Hand-written code may leave flags live across a call; the ABI does not promise
// it, but the hardware keeps them. The callee touches no flags.
__attribute__((naked, noinline)) static void flag_keeper(void) { __asm__("ret\n"); }

KERNEL(call_flags_live, "calls", 50000000, 0, "cmp, call a flag-preserving callee, then branch on the flags") {
    uint64_t a = 0, i = 0;
    __asm__ volatile(
        "1:\n"
        "mov %[i], %%rax\n and $3, %%rax\n cmp $2, %%rax\n"
        // Step over the red zone the compiler may be using; `lea` keeps the flags.
        "lea -128(%%rsp), %%rsp\n call %P[f]\n lea 128(%%rsp), %%rsp\n"
        "jb 2f\n add $3, %[a]\n jmp 3f\n"
        "2: add $1, %[a]\n"
        "3: inc %[i]\n cmp %[n], %[i]\n jb 1b\n"
        : [a] "+r"(a), [i] "+r"(i)
        : [n] "r"(n), [f] "i"(flag_keeper)
        : "rax", "cc", "memory");
    return a;
}
#endif
