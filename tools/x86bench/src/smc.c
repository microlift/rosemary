// Code the guest writes at run time: JIT compilers (Mono, LuaJIT, V8, JVMs) and
// self-modifying code. Rosetta 2 cannot translate this ahead of time, so it JITs it
// like any other translator; what differs is how each one notices writes to code.
//
// The machine code is emitted as bytes so the shapes are exact. Every kernel
// checks its arithmetic, so stale translations show up as a checksum mismatch.
#include <sys/mman.h>

#include "harness.h"

#if defined(__x86_64__)
typedef uint64_t (*jitfn)(uint64_t, uint64_t);

static uint8_t *code_alloc(size_t len) {
    void *p = mmap(NULL, len, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANON, -1, 0);
    if (p == MAP_FAILED) p = mmap(NULL, len, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
    if (p == MAP_FAILED) bench_skip("no writable and executable memory");
    return p;
}

static void put(uint8_t **p, const uint8_t *bytes, size_t len) {
    memcpy(*p, bytes, len);
    *p += len;
}

// x = count iterations of { x = 3x + 1; x ^= x >> 7 }, written once and run many
// times: generated code at steady state, which Rosetta also has to JIT.
KERNEL(jit_steady_loop, "jit", 1000000, 0, "guest-generated loop function, generated once, called n times") {
    uint8_t *code = code_alloc(4096), *p = code;
    static const uint8_t body[] = {
        0x48, 0x89, 0xf8,             // mov rax, rdi
        0x48, 0x8d, 0x44, 0x40, 0x01, // L: lea rax, [rax+rax*2+1]
        0x48, 0x89, 0xc2,             // mov rdx, rax
        0x48, 0xc1, 0xea, 0x07,       // shr rdx, 7
        0x48, 0x31, 0xd0,             // xor rax, rdx
        0x48, 0xff, 0xce,             // dec rsi
        0x75, 0xec,                   // jnz L
        0xc3,                         // ret
    };
    put(&p, body, sizeof body);
    jitfn f = (jitfn)code;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += f(i, 64);
    munmap(code, 4096);
    return a;
}

// Rewrite the 32-bit immediate of `mov eax, imm32` before every call: each write
// must retire the old translation.
KERNEL(jit_patch_imm, "jit", 4000, 0, "rewrite an instruction's immediate, then call it (true SMC)") {
    uint8_t *code = code_alloc(4096), *p = code;
    static const uint8_t body[] = {0xb8, 0, 0, 0, 0, 0x48, 0x01, 0xf8, 0xc3}; // mov eax, imm; add rax, rdi; ret
    put(&p, body, sizeof body);
    jitfn f = (jitfn)code;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint32_t imm = (uint32_t)(i * 2654435761u);
        memcpy(code + 1, &imm, 4);
        a += f(i, 0) - imm;
    }
    munmap(code, 4096);
    return a + n;
}

// Mono-style call-site repointing: a `mov rax, imm64; jmp rax` whose 8-byte,
// 8-aligned immediate is swapped between two targets.
KERNEL(jit_patch_target, "jit", 3000, 0, "swap an aligned movabs imm64 call target between two stubs") {
    uint8_t *code = code_alloc(4096);
    static const uint8_t site[] = {0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xe0}; // movabs rax, imm; jmp rax
    static const uint8_t inc[] = {0x48, 0x8d, 0x47, 0x01, 0xc3};                   // lea rax, [rdi+1]; ret
    static const uint8_t dbl[] = {0x48, 0x8d, 0x04, 0x3f, 0xc3};                   // lea rax, [rdi+rdi]; ret
    memcpy(code + 6, site, sizeof site);
    memcpy(code + 64, inc, sizeof inc);
    memcpy(code + 128, dbl, sizeof dbl);
    jitfn f = (jitfn)(code + 6);
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t target = (uint64_t)(code + ((i & 1) ? 128 : 64));
        __atomic_store_n((uint64_t *)(code + 8), target, __ATOMIC_RELEASE);
        a += f(i, 0);
    }
    munmap(code, 4096);
    return a;
}

// Data stored on the same page as code that runs: no code byte changes, but a
// translator that protects whole pages sees every store as a possible SMC write.
KERNEL(jit_data_on_code_page, "jit", 4000, 0, "store to data beside live code on the same page, then call it") {
    uint8_t *code = code_alloc(4096), *p = code;
    static const uint8_t body[] = {
        0x48, 0x8b, 0x05, 0xf9, 0x07, 0, 0, // mov rax, [rip+0x7f9] (offset 2048)
        0x48, 0x01, 0xf8,                   // add rax, rdi
        0xc3,                               // ret
    };
    put(&p, body, sizeof body);
    jitfn f = (jitfn)code;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        *(volatile uint64_t *)(code + 2048) = i * 3;
        a += f(i, 0);
    }
    munmap(code, 4096);
    return a;
}

// Many distinct small functions, each called twice: translation throughput, the
// cost a JIT-heavy guest pays at startup and on every new method.
KERNEL(jit_churn, "jit", 20000, 0, "generate n distinct functions and call each twice (translation cost)") {
    // A new salt every call changes every function, so no cache can reuse an
    // earlier translation; it cancels out of the checksum.
    static uint32_t salt;
    salt += 0x10001;
    size_t len = (n * 16 + 4095) & ~(size_t)4095;
    uint8_t *code = code_alloc(len);
    for (uint64_t k = 0; k < n; k++) {
        uint8_t *p = code + k * 16;
        uint32_t imm = (uint32_t)k + salt;
        uint8_t fn[16] = {0x48, 0x8d, 0x87, 0, 0, 0, 0,  // lea rax, [rdi+imm32]
                          0x48, 0x6b, 0xc0, 0x03,        // imul rax, rax, 3
                          0xc3, 0xcc, 0xcc, 0xcc, 0xcc}; // ret; int3 padding
        memcpy(fn + 3, &imm, 4);
        memcpy(p, fn, 16);
    }
    uint64_t a = 0;
    for (uint64_t k = 0; k < n; k++) {
        jitfn f = (jitfn)(code + k * 16);
        a += f(k, 0) + f(k + 1, 0) - 6 * (uint64_t)salt;
    }
    munmap(code, len);
    return a;
}
#endif
