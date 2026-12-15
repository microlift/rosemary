// Floating point: scalar SSE2 (what x86-64 compilers emit for float/double), and
// x87 (32-bit-era code, `long double`, and some libm paths).
//
// Checksums are bit patterns, so a translator that rounds differently, flushes
// denormals or gets NaN propagation wrong produces a different checksum.
#include <math.h>

#include "harness.h"

static uint64_t bits(double d) { uint64_t u; memcpy(&u, &d, 8); return u; }

// The Computer Language Benchmarks Game n-body, five bodies.
typedef struct { double x, y, z, vx, vy, vz, m; } body;

KERNEL(fp_nbody, "fp", 1000000, 0, "n-body simulation, 5 bodies (scalar double, sqrt, div)") {
    const double pi = 3.141592653589793, sm = 4 * pi * pi, dpy = 365.24;
    body b[5] = {
        {0, 0, 0, 0, 0, 0, sm},
        {4.84143144246472090e+00, -1.16032004402742839e+00, -1.03622044471123109e-01, 1.66007664274403694e-03 * dpy,
         7.69901118419740425e-03 * dpy, -6.90460016972063023e-05 * dpy, 9.54791938424326609e-04 * sm},
        {8.34336671824457987e+00, 4.12479856412430479e+00, -4.03523417114321381e-01, -2.76742510726862411e-03 * dpy,
         4.99852801234917238e-03 * dpy, 2.30417297573763929e-05 * dpy, 2.85885980666130812e-04 * sm},
        {1.28943695621391310e+01, -1.51111514016986312e+01, -2.23307578892655734e-01, 2.96460137564761618e-03 * dpy,
         2.37847173959480950e-03 * dpy, -2.96589568540237556e-05 * dpy, 4.36624404335156298e-05 * sm},
        {1.53796971148509165e+01, -2.59193146099879641e+01, 1.79258772950371181e-01, 2.68067772490389322e-03 * dpy,
         1.62824170038242295e-03 * dpy, -9.51592254519715870e-05 * dpy, 5.15138902046611451e-05 * sm}};
    const double dt = 0.01;
    for (uint64_t s = 0; s < n; s++) {
        for (int i = 0; i < 5; i++)
            for (int j = i + 1; j < 5; j++) {
                double dx = b[i].x - b[j].x, dy = b[i].y - b[j].y, dz = b[i].z - b[j].z;
                double d2 = dx * dx + dy * dy + dz * dz, mag = dt / (d2 * sqrt(d2));
                b[i].vx -= dx * b[j].m * mag; b[i].vy -= dy * b[j].m * mag; b[i].vz -= dz * b[j].m * mag;
                b[j].vx += dx * b[i].m * mag; b[j].vy += dy * b[i].m * mag; b[j].vz += dz * b[i].m * mag;
            }
        for (int i = 0; i < 5; i++) { b[i].x += dt * b[i].vx; b[i].y += dt * b[i].vy; b[i].z += dt * b[i].vz; }
    }
    uint64_t h = 0;
    for (int i = 0; i < 5; i++) h = mix(mix(mix(h, bits(b[i].x)), bits(b[i].y)), bits(b[i].vz));
    return h;
}

KERNEL(fp_mandelbrot, "fp", 20, 0, "mandelbrot 256x256, escape-time loop (fp compare + branch)") {
    uint64_t total = 0;
    for (uint64_t it = 0; it < n; it++)
        for (int py = 0; py < 256; py++)
            for (int px = 0; px < 256; px++) {
                double cr = (px + (double)(it & 3) * 0.25) / 128.0 - 1.5, ci = py / 128.0 - 1.0;
                double zr = 0, zi = 0;
                int k = 0;
                while (k < 64 && zr * zr + zi * zi <= 4.0) {
                    double t = zr * zr - zi * zi + cr;
                    zi = 2 * zr * zi + ci;
                    zr = t;
                    k++;
                }
                total += k;
            }
    return total;
}

// `a == b` on doubles is `ucomisd; jne; jp`: the unordered (NaN) case lives in PF.
KERNEL(fp_compare_nan, "fp", 30000, 0, "count equal/unordered doubles (ucomisd + jp) over 8192 values") {
    double *v = malloc(8192 * sizeof *v);
    uint64_t s = 23;
    for (int i = 0; i < 8192; i++) {
        uint64_t r = xorshift(&s);
        v[i] = (r & 15) == 0 ? NAN : (double)(r % 64);
    }
    uint64_t eq = 0, un = 0;
    for (uint64_t it = 0; it < n; it++) {
        double probe = (double)(it & 63);
        for (int i = 0; i < 8192; i++) {
            eq += v[i] == probe;
            un += isunordered(v[i], probe);
        }
        OPAQUE(eq);
    }
    free(v);
    return eq * 1000003 + un;
}

KERNEL(fp_convert, "fp", 20000000, 0, "int<->double/float conversions (cvtsi2sd, cvttsd2si, cvtss2sd)") {
    uint64_t a = 0, s = 31;
    for (uint64_t i = 0; i < n; i++) {
        int64_t x = (int64_t)xorshift(&s) >> 20;
        double d = (double)x * 0.75;
        float f = (float)(x >> 16);
        a += (uint64_t)(int64_t)d + (uint64_t)(int32_t)(f * 0.5f) + (uint64_t)(int32_t)(d * 1e-6) + (uint64_t)(int64_t)(double)f;
    }
    return a;
}

KERNEL(fp_div_sqrt, "fp", 8000000, 0, "dependent divsd/sqrtsd chain") {
    double x = 1.5;
    for (uint64_t i = 0; i < n; i++) x = sqrt(x * 3.0 + 1.0) / (1.0 + x * 0.001);
    return bits(x);
}

// Denormal operands and results: hardware with different flush-to-zero or
// alternate FP behaviour needs care here.
KERNEL(fp_denormal, "fp", 20000000, 0, "arithmetic on denormal floats and doubles") {
    double d = 4.9406564584124654e-324 * 1000;
    float f = 1.4e-45f * 100;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        d = d * 0.75 + 4.9406564584124654e-324 * (double)(i & 7);
        f = f * 0.5f + 1.4e-45f * (float)(i & 3);
        uint32_t fb;
        memcpy(&fb, &f, 4);
        a += bits(d) ^ fb;
    }
    return a;
}

#if defined(__x86_64__)
#include <immintrin.h>

// x86 min/max return the second operand when either is NaN or both are zero, and
// cvttsd2si returns 0x8000000000000000 out of range; ARM's instructions differ in
// both, so a translator has to add fix-up code.
KERNEL(fp_x86_semantics, "fp", 60000000, 0, "minsd/maxsd with NaN and signed zero, out-of-range cvttsd2si") {
    const double vals[8] = {0.0, -0.0, NAN, 1e300, -1e300, 3.5, -2.25, INFINITY};
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        __m128d x = _mm_set_sd(vals[i & 7]), y = _mm_set_sd(vals[(i >> 3) & 7]);
        a += bits(_mm_cvtsd_f64(_mm_min_sd(x, y))) * 3 + bits(_mm_cvtsd_f64(_mm_max_sd(x, y)));
        a += (uint64_t)_mm_cvttsd_si64(x) + (uint64_t)_mm_cvtsd_si64(y);
    }
    return a;
}

KERNEL_T(fp_round_sse41, "fp", 20000000, F_SSE41, "sse4.1", "roundsd in all four modes (floor/ceil/trunc/nearest)") {
    double x = -1000.3;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        __m128d v = _mm_set_sd(x);
        a += bits(_mm_cvtsd_f64(_mm_floor_sd(v, v))) ^ bits(_mm_cvtsd_f64(_mm_ceil_sd(v, v)));
        a += bits(_mm_cvtsd_f64(_mm_round_sd(v, v, _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC)));
        a += bits(_mm_cvtsd_f64(_mm_round_sd(v, v, _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC)));
        x += 0.37;
        if (x > 1000) x = -1000.3;
    }
    return a;
}

// MXCSR rounding mode changes, as done around conversions in older game engines.
KERNEL(fp_mxcsr_switch, "fp", 5000000, 0, "change the MXCSR rounding mode, convert, restore") {
    uint32_t saved = _mm_getcsr();
    uint64_t a = 0;
    double x = 2.5;
    for (uint64_t i = 0; i < n; i++) {
        _mm_setcsr((saved & ~0x6000u) | ((uint32_t)(i & 3) << 13));
        a += (uint64_t)_mm_cvtsd_si64(_mm_set_sd(x + (double)(i & 15)));
        _mm_setcsr(saved);
    }
    return a;
}

// x87: long double is 80-bit extended on x86-64 macOS.
KERNEL(x87_arith, "x87", 300000, 0, "long double add/mul/div loop (80-bit x87)") {
    long double x = 1.0L, y = 0.999999L;
    for (uint64_t i = 0; i < n; i++) {
        x = x * y + 1.0L / (long double)(i + 1);
        if (x > 1e100L) x *= 1e-100L;
    }
    uint64_t m;
    uint16_t e;
    memcpy(&m, &x, 8);
    memcpy(&e, (char *)&x + 8, 2);
    return mix(m, e);
}

KERNEL(x87_transcendental, "x87", 80000, 0, "fsin, fcos, fptan, fyl2x, f2xm1 on varying inputs") {
    double a = 0;
    for (uint64_t i = 0; i < n; i++) {
        // f2xm1 is defined for |x| <= 1 only.
        double x = (double)(i & 511) * 0.001 + 0.01, s, c, t, l, e;
        __asm__("fldl %[x]\n fsin\n fstpl %[s]\n"
                "fldl %[x]\n fcos\n fstpl %[c]\n"
                "fldl %[x]\n fptan\n fstp %%st(0)\n fstpl %[t]\n"
                "fld1\n fldl %[x]\n fyl2x\n fstpl %[l]\n"
                "fldl %[x]\n f2xm1\n fstpl %[e]\n"
                : [s] "=m"(s), [c] "=m"(c), [t] "=m"(t), [l] "=m"(l), [e] "=m"(e)
                : [x] "m"(x));
        a += s + c + t + l + e;
    }
    return bits(a);
}

// 32-bit-era float-to-int: fistp under the current rounding mode, fisttp truncating.
KERNEL(x87_convert, "x87", 800000, 0, "fild/fistp/fisttp conversions and fxch") {
    int64_t acc = 0;
    for (uint64_t i = 0; i < n; i++) {
        int64_t v = (int64_t)(i * 2654435761u) >> 3, r1, r2;
        double h = 0.5;
        __asm__("fildq %[v]\n fmull %[h]\n fld %%st(0)\n fistpq %[r1]\n fxch %%st(0)\n fisttpq %[r2]\n"
                : [r1] "=m"(r1), [r2] "=m"(r2)
                : [v] "m"(v), [h] "m"(h));
        acc += r1 ^ r2;
    }
    return (uint64_t)acc;
}

// A polynomial kept entirely on the x87 stack: fxch and st(i) operands, the code
// FEX optimizes by keeping the stack in host registers across a block.
KERNEL(x87_stack, "x87", 300000, 0, "Horner polynomial on the x87 register stack (fxch, st(i))") {
    double acc = 0, x;
    static const double c[4] = {1.0, -0.5, 0.25, -0.125};
    for (uint64_t i = 0; i < n; i++) {
        x = (double)(i & 255) * 0.01;
        double r;
        __asm__("fldl %[x]\n fldl 24(%[c])\n fmul %%st(1), %%st\n faddl 16(%[c])\n"
                "fmul %%st(1), %%st\n faddl 8(%[c])\n fmul %%st(1), %%st\n faddl (%[c])\n"
                "fxch %%st(1)\n fmul %%st(0), %%st\n faddp\n fstpl %[r]\n"
                : [r] "=m"(r)
                : [x] "m"(x), [c] "r"(c)
                : "memory");
        acc += r;
    }
    return bits(acc);
}

KERNEL(x87_compare, "x87", 600000, 0, "fcomip / fucomip + fcmov selects") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        double x = (double)(i % 97), y = (double)(i % 89), r;
        __asm__("fldl %[y]\n fldl %[x]\n fcomi %%st(1), %%st\n fcmovb %%st(1), %%st\n fstpl %[r]\n fstp %%st(0)\n"
                : [r] "=m"(r)
                : [x] "m"(x), [y] "m"(y)
                : "cc");
        a += (uint64_t)r;
        __asm__("fldl %[y]\n fldl %[x]\n fucomip %%st(1), %%st\n fstp %%st(0)\n jbe 1f\n inc %[a]\n 1:\n"
                : [a] "+r"(a)
                : [x] "m"(x), [y] "m"(y)
                : "cc");
    }
    return a;
}
#endif

// libm calls: under Rosetta these run x86 libm code; under Rosemary they may be
// bridged to the host's, so this measures the import call as much as the math.
KERNEL(fp_libm, "fp", 3000000, 0, "sin, cos, exp, log, pow through libm") {
    double a = 0;
    for (uint64_t i = 0; i < n; i++) {
        double x = (double)(i & 4095) * 0.001 + 0.5;
        a += sin(x) + cos(x) + exp(x * 0.1) + log(x) + pow(x, 1.5);
    }
    return bits(a);
}
