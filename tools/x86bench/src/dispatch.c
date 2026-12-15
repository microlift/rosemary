// Indirect jumps: bytecode interpreters and large switches.
//
// The interpreters run the same program over the same small register file, so
// their checksums agree; only the dispatch shape differs. Interpreters (Lua/Luau,
// Python, JavaScript baseline tiers, emulators) are a large share of real guest
// time, and each handler is often a separate region under a translator.
#include "harness.h"

enum { OP_ADD, OP_SUB, OP_XOR, OP_SHL, OP_MUL, OP_LOAD, OP_STORE, OP_JNZ, OP_DEC, OP_INC, OP_MOV, OP_HALT, OP_COUNT };
typedef struct { uint8_t op, a, b, c; } insn;

// A fixed program: an inner loop with mixed arithmetic and memory, run `n` times.
static const insn *program(void) {
    static insn p[64];
    static int built;
    if (built) return p;
    int k = 0;
    p[k++] = (insn){OP_MOV, 7, 0, 16};   // r7 = 16 (inner trip count)
    int top = k;
    p[k++] = (insn){OP_ADD, 0, 0, 1};
    p[k++] = (insn){OP_XOR, 1, 1, 0};
    p[k++] = (insn){OP_SHL, 2, 1, 3};
    p[k++] = (insn){OP_MUL, 3, 3, 2};
    p[k++] = (insn){OP_STORE, 3, 0, 0};
    p[k++] = (insn){OP_LOAD, 4, 1, 0};
    p[k++] = (insn){OP_SUB, 5, 4, 3};
    p[k++] = (insn){OP_INC, 6, 0, 0};
    p[k++] = (insn){OP_ADD, 1, 1, 5};
    p[k++] = (insn){OP_DEC, 7, 0, 0};
    p[k++] = (insn){OP_JNZ, 7, (uint8_t)top, 0};
    p[k++] = (insn){OP_HALT, 0, 0, 0};
    built = 1;
    return p;
}

#define MEM 64
#define HANDLERS                                              \
    H(OP_ADD, r[i.a] = r[i.b] + r[i.c] + 1)                   \
    H(OP_SUB, r[i.a] = r[i.b] - r[i.c])                       \
    H(OP_XOR, r[i.a] = r[i.b] ^ (r[i.c] * 0x9e37))            \
    H(OP_SHL, r[i.a] = r[i.b] << (i.c & 63))                  \
    H(OP_MUL, r[i.a] = (r[i.b] | 1) * (r[i.c] | 3))           \
    H(OP_LOAD, r[i.a] = mem[r[i.b] & (MEM - 1)])              \
    H(OP_STORE, mem[r[i.b] & (MEM - 1)] = r[i.a])             \
    H(OP_DEC, r[i.a]--)                                       \
    H(OP_INC, r[i.a]++)                                       \
    H(OP_MOV, r[i.a] = i.c)

KERNEL(interp_switch, "dispatch", 200000, 0, "bytecode interpreter, switch dispatch (one jump table)") {
    const insn *p = program();
    uint64_t r[8] = {1, 2, 3, 4, 5, 6, 7, 8}, mem[MEM] = {0};
    for (uint64_t it = 0; it < n; it++) {
        const insn *pc = p;
        for (;;) {
            insn i = *pc++;
            switch (i.op) {
#define H(op, body) case op: body; continue;
                HANDLERS
#undef H
            case OP_JNZ:
                if (r[i.a]) pc = p + i.b;
                continue;
            case OP_HALT:
                break;
            }
            break;
        }
    }
    uint64_t h = 0;
    for (int k = 0; k < 8; k++) h = mix(h, r[k]);
    return mix(h, hash_bytes(mem, sizeof mem));
}

KERNEL(interp_threaded, "dispatch", 200000, 0, "bytecode interpreter, computed goto at every handler") {
    const insn *p = program();
    uint64_t r[8] = {1, 2, 3, 4, 5, 6, 7, 8}, mem[MEM] = {0};
    static void *const labels[OP_COUNT] = {
        [OP_ADD] = &&L_OP_ADD, [OP_SUB] = &&L_OP_SUB, [OP_XOR] = &&L_OP_XOR, [OP_SHL] = &&L_OP_SHL,
        [OP_MUL] = &&L_OP_MUL, [OP_LOAD] = &&L_OP_LOAD, [OP_STORE] = &&L_OP_STORE, [OP_JNZ] = &&L_OP_JNZ,
        [OP_DEC] = &&L_OP_DEC, [OP_INC] = &&L_OP_INC, [OP_MOV] = &&L_OP_MOV, [OP_HALT] = &&L_OP_HALT};
    for (uint64_t it = 0; it < n; it++) {
        const insn *pc = p;
        insn i;
#define NEXT() do { i = *pc++; goto *labels[i.op]; } while (0)
        NEXT();
#define H(op, body) L_##op: body; NEXT();
        HANDLERS
#undef H
    L_OP_JNZ:
        if (r[i.a]) pc = p + i.b;
        NEXT();
    L_OP_HALT:;
#undef NEXT
    }
    uint64_t h = 0;
    for (int k = 0; k < 8; k++) h = mix(h, r[k]);
    return mix(h, hash_bytes(mem, sizeof mem));
}

// One function per opcode, called through a table: the shape of many VMs and of
// any `std::function`/callback-heavy code.
typedef struct { uint64_t r[8], mem[MEM]; const insn *pc; const insn *base; } vm;
typedef int (*handler)(vm *, insn);
#define H(op, body) NOINLINE static int h_##op(vm *v, insn i) { uint64_t *r = v->r, *mem = v->mem; (void)mem; body; return 1; }
HANDLERS
#undef H
NOINLINE static int h_OP_JNZ(vm *v, insn i) { if (v->r[i.a]) v->pc = v->base + i.b; return 1; }
NOINLINE static int h_OP_HALT(vm *v, insn i) { (void)v; (void)i; return 0; }
static handler const handlers[OP_COUNT] = {
    h_OP_ADD, h_OP_SUB, h_OP_XOR, h_OP_SHL, h_OP_MUL, h_OP_LOAD, h_OP_STORE, h_OP_JNZ, h_OP_DEC, h_OP_INC, h_OP_MOV, h_OP_HALT};

KERNEL(interp_calls, "dispatch", 200000, 0, "bytecode interpreter, one indirect call per opcode") {
    static vm v;
    for (int k = 0; k < 8; k++) v.r[k] = k + 1;
    for (int k = 0; k < MEM; k++) v.mem[k] = 0;
    v.base = program();
    for (uint64_t it = 0; it < n; it++) {
        v.pc = v.base;
        for (;;) {
            insn i = *v.pc++;
            if (!handlers[i.op](&v, i)) break;
        }
    }
    uint64_t h = 0;
    for (int k = 0; k < 8; k++) h = mix(h, v.r[k]);
    return mix(h, hash_bytes(v.mem, sizeof v.mem));
}

KERNEL(switch_dense, "dispatch", 10000000, 0, "64-case switch on random values (unpredictable jump table)") {
    uint64_t a = 1, s = 77;
    for (uint64_t i = 0; i < n; i++) {
        switch (xorshift(&s) & 63) {
#define C(k) case k: a = a * (k | 1) + (k ^ 0x5a); break;
            C(0) C(1) C(2) C(3) C(4) C(5) C(6) C(7) C(8) C(9) C(10) C(11) C(12) C(13) C(14) C(15)
            C(16) C(17) C(18) C(19) C(20) C(21) C(22) C(23) C(24) C(25) C(26) C(27) C(28) C(29) C(30) C(31)
            C(32) C(33) C(34) C(35) C(36) C(37) C(38) C(39) C(40) C(41) C(42) C(43) C(44) C(45) C(46) C(47)
            C(48) C(49) C(50) C(51) C(52) C(53) C(54) C(55) C(56) C(57) C(58) C(59) C(60) C(61) C(62) C(63)
#undef C
        }
    }
    return a;
}

// Data-dependent branches over random data: mispredicts cost the same everywhere,
// so the difference is what the translator adds around each branch.
KERNEL(branch_random, "dispatch", 30000000, 0, "unpredictable conditional branches") {
    uint64_t a = 0, b = 0, s = 5;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s);
        if (x & 1) a += x; else b ^= x;
        if (x & 2) a ^= b;
        OPAQUE(a);
    }
    return a ^ b;
}

static void quicksort(uint32_t *v, long lo, long hi) {
    while (lo < hi) {
        uint32_t pivot = v[(lo + hi) / 2];
        long i = lo, j = hi;
        while (i <= j) {
            while (v[i] < pivot) i++;
            while (v[j] > pivot) j--;
            if (i <= j) { uint32_t t = v[i]; v[i] = v[j]; v[j] = t; i++; j--; }
        }
        if (j - lo < hi - i) { quicksort(v, lo, j); lo = i; }
        else { quicksort(v, i, hi); hi = j; }
    }
}

KERNEL(sort_quick, "dispatch", 800000, 0, "hand-written quicksort of n random 32-bit integers") {
    uint32_t *v = bench_buffer(n * 4, 3);
    quicksort(v, 0, (long)n - 1);
    uint64_t h = hash_bytes(v, n * 4);
    free(v);
    return h;
}
