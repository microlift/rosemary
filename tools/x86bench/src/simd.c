// Packed SSE/AVX: what game engines, codecs and string libraries spend their time
// in. Most map one-to-one onto NEON; the ones that do not (pmovmskb, pshufb with the
// high bit, packs with saturation, pcmpistri, 256-bit AVX on a 128-bit host) are the
// interesting ones.
#include "harness.h"

#if defined(__x86_64__)
#include <immintrin.h>

static uint64_t hash_m128(__m128i v) {
    uint64_t lo = (uint64_t)_mm_cvtsi128_si64(v), hi = (uint64_t)_mm_cvtsi128_si64(_mm_unpackhi_epi64(v, v));
    return mix(lo, hi);
}

KERNEL(simd_saxpy, "simd", 200000, 0, "y = a*x + y over 4096 floats (mulps/addps)") {
    float *x = aligned_alloc(64, 4096 * 4), *y = aligned_alloc(64, 4096 * 4);
    for (int i = 0; i < 4096; i++) { x[i] = (float)i * 0.5f; y[i] = (float)(4096 - i); }
    for (uint64_t it = 0; it < n; it++) {
        __m128 a = _mm_set1_ps(it & 1 ? 0.999f : 1.001f);
        for (int i = 0; i < 4096; i += 4)
            _mm_store_ps(y + i, _mm_add_ps(_mm_mul_ps(a, _mm_load_ps(x + i)), _mm_load_ps(y + i)));
    }
    uint64_t h = hash_bytes(y, 4096 * 4);
    free(x);
    free(y);
    return h;
}

// 4x4 matrix multiply with shufps broadcasts: every game engine's transform code.
KERNEL(simd_mat4, "simd", 10000000, 0, "4x4 float matrix multiply (shufps broadcast + mulps/addps)") {
    __m128 m[4] = {_mm_setr_ps(1, 0.01f, 0, 0), _mm_setr_ps(0, 1, 0.01f, 0), _mm_setr_ps(0, 0, 1, 0.01f),
                   _mm_setr_ps(0.01f, 0, 0, 1)};
    __m128 acc[4] = {_mm_setr_ps(1, 0, 0, 0), _mm_setr_ps(0, 1, 0, 0), _mm_setr_ps(0, 0, 1, 0), _mm_setr_ps(0, 0, 0, 1)};
    for (uint64_t it = 0; it < n; it++) {
        __m128 r[4];
        for (int i = 0; i < 4; i++) {
            __m128 a = acc[i];
            r[i] = _mm_add_ps(_mm_add_ps(_mm_mul_ps(_mm_shuffle_ps(a, a, 0x00), m[0]), _mm_mul_ps(_mm_shuffle_ps(a, a, 0x55), m[1])),
                              _mm_add_ps(_mm_mul_ps(_mm_shuffle_ps(a, a, 0xaa), m[2]), _mm_mul_ps(_mm_shuffle_ps(a, a, 0xff), m[3])));
        }
        // Renormalize exactly (divps, not rcpps, whose precision varies by CPU) so the
        // values stay finite and the checksum stays meaningful.
        __m128 scale = _mm_set1_ps(1.0f);
        if ((it & 63) == 63) scale = _mm_div_ps(scale, _mm_shuffle_ps(r[0], r[0], 0x00));
        for (int i = 0; i < 4; i++) acc[i] = _mm_mul_ps(r[i], scale);
    }
    return hash_bytes(acc, sizeof acc);
}

KERNEL(simd_dot_i16, "simd", 300000, 0, "int16 dot product, pmaddwd + paddd over 4096 elements") {
    int16_t *a = bench_buffer(8192, 11), *b = bench_buffer(8192, 12);
    __m128i acc = _mm_setzero_si128();
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 4096; i += 8)
            acc = _mm_add_epi32(acc, _mm_madd_epi16(_mm_load_si128((__m128i *)(a + i)), _mm_load_si128((__m128i *)(b + i))));
        a[it & 4095] ^= 1;
    }
    free(a);
    free(b);
    return hash_m128(acc);
}

// SSE2 strlen/memchr, as Apple's libc and every string library do it.
KERNEL(simd_strlen_sse2, "simd", 200000, 0, "pcmpeqb + pmovmskb + bsf scan of a 4 KiB string") {
    char *s = aligned_alloc(16, 4096 + 32);
    for (int i = 0; i < 4096 + 32; i++) s[i] = (char)(i % 200 + 1);
    uint64_t total = 0;
    for (uint64_t it = 0; it < n; it++) {
        size_t end = 4000 + (it & 63);
        s[end] = 0;
        const __m128i zero = _mm_setzero_si128();
        size_t i = 0;
        for (;; i += 16) {
            int mask = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_load_si128((const __m128i *)(s + i)), zero));
            if (mask) { total += i + (size_t)__builtin_ctz(mask); break; }
        }
        s[end] = 1;
    }
    free(s);
    return total;
}

KERNEL_T(simd_pshufb_lut, "simd", 100000, F_SSSE3, "ssse3", "nibble popcount through a pshufb lookup table (4 KiB)") {
    uint8_t *v = bench_buffer(4096, 13);
    const __m128i lut = _mm_setr_epi8(0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4), low = _mm_set1_epi8(0x0f);
    __m128i acc = _mm_setzero_si128();
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 4096; i += 16) {
            __m128i x = _mm_load_si128((const __m128i *)(v + i));
            __m128i c = _mm_add_epi8(_mm_shuffle_epi8(lut, _mm_and_si128(x, low)),
                                     _mm_shuffle_epi8(lut, _mm_and_si128(_mm_srli_epi16(x, 4), low)));
            acc = _mm_add_epi64(acc, _mm_sad_epu8(c, _mm_setzero_si128()));
        }
        v[it & 4095]++;
    }
    free(v);
    return hash_m128(acc);
}

// Alpha blend of RGBA8 pixels: unpack to 16 bits, multiply, shift, pack with
// unsigned saturation. The shape of software rasterizers and image codecs.
KERNEL(simd_blend_u8, "simd", 200000, 0, "RGBA8 alpha blend: punpck, pmullw, psrlw, packuswb (4 KiB)") {
    uint8_t *dst = bench_buffer(4096, 14), *src = bench_buffer(4096, 15);
    const __m128i z = _mm_setzero_si128();
    for (uint64_t it = 0; it < n; it++) {
        __m128i alpha = _mm_set1_epi16((short)(it & 255)), inv = _mm_set1_epi16((short)(255 - (it & 255)));
        for (int i = 0; i < 4096; i += 16) {
            __m128i s = _mm_load_si128((const __m128i *)(src + i)), d = _mm_load_si128((const __m128i *)(dst + i));
            __m128i lo = _mm_srli_epi16(_mm_add_epi16(_mm_mullo_epi16(_mm_unpacklo_epi8(s, z), alpha), _mm_mullo_epi16(_mm_unpacklo_epi8(d, z), inv)), 8);
            __m128i hi = _mm_srli_epi16(_mm_add_epi16(_mm_mullo_epi16(_mm_unpackhi_epi8(s, z), alpha), _mm_mullo_epi16(_mm_unpackhi_epi8(d, z), inv)), 8);
            _mm_store_si128((__m128i *)(dst + i), _mm_packus_epi16(lo, hi));
        }
    }
    uint64_t h = hash_bytes(dst, 4096);
    free(dst);
    free(src);
    return h;
}

// minps/maxps/cmpps and movmskps, with NaNs: x86 semantics differ from NEON's.
KERNEL(simd_minmax_nan, "simd", 200000, 0, "minps/maxps/cmpltps/movmskps over floats with NaNs (4 KiB)") {
    float *v = aligned_alloc(16, 4096);
    uint64_t s = 19;
    for (int i = 0; i < 1024; i++) v[i] = (xorshift(&s) & 31) == 0 ? __builtin_nanf("") : (float)(i % 37) - 18.0f;
    __m128 lo = _mm_set1_ps(1e30f), hi = _mm_set1_ps(-1e30f);
    uint64_t masks = 0;
    for (uint64_t it = 0; it < n; it++) {
        __m128 t = _mm_set1_ps((float)(it & 15) - 8.0f);
        for (int i = 0; i < 1024; i += 4) {
            __m128 x = _mm_load_ps(v + i);
            lo = _mm_min_ps(x, lo);
            hi = _mm_max_ps(hi, x);
            masks += (unsigned)_mm_movemask_ps(_mm_cmplt_ps(x, t));
        }
    }
    free(v);
    return mix(hash_bytes(&lo, 16) ^ hash_bytes(&hi, 16), masks);
}

KERNEL(simd_convert_ps, "simd", 200000, 0, "cvtps2dq/cvttps2dq/cvtdq2ps incl. out-of-range lanes (4 KiB)") {
    float *v = aligned_alloc(16, 4096);
    for (int i = 0; i < 1024; i++) v[i] = (float)(i - 512) * (i % 17 == 0 ? 1e7f : 0.37f);
    __m128i acc = _mm_setzero_si128();
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 1024; i += 4) {
            __m128 x = _mm_load_ps(v + i);
            __m128i a = _mm_cvtps_epi32(x), b = _mm_cvttps_epi32(x);
            acc = _mm_add_epi32(acc, _mm_xor_si128(a, b));
            acc = _mm_add_epi32(acc, _mm_cvttps_epi32(_mm_mul_ps(_mm_cvtepi32_ps(b), _mm_set1_ps(0.5f))));
        }
    }
    free(v);
    return hash_m128(acc);
}

KERNEL_T(simd_shuffles, "simd", 10000000, F_SSSE3, "ssse3", "pshufd/punpck/palignr/psrldq data movement") {
    __m128i a = _mm_setr_epi32(1, 2, 3, 4), b = _mm_setr_epi32(5, 6, 7, 8);
    for (uint64_t it = 0; it < n; it++) {
        __m128i c = _mm_shuffle_epi32(a, 0x1b);
        __m128i d = _mm_unpacklo_epi16(c, b);
        __m128i e = _mm_alignr_epi8(d, a, 5);
        b = _mm_add_epi32(_mm_srli_si128(e, 3), _mm_unpackhi_epi32(b, c));
        a = _mm_xor_si128(a, _mm_slli_epi64(e, 1));
    }
    return hash_m128(_mm_xor_si128(a, b));
}

KERNEL_T(simd_pcmpistri, "simd", 2000, F_SSE42, "sse4.2", "SSE4.2 pcmpistri: find any of a byte set in 4 KiB") {
    char *s = aligned_alloc(16, 4096 + 16);
    for (int i = 0; i < 4096 + 16; i++) s[i] = (char)('a' + i % 20);
    s[4096] = 0;
    const __m128i set = _mm_setr_epi8('x', 'y', 'z', '!', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    uint64_t total = 0;
    for (uint64_t it = 0; it < n; it++) {
        size_t hit = 1024 + (it & 1023);
        s[hit] = '!';
        for (size_t i = 0;; i += 16) {
            int idx = _mm_cmpistri(set, _mm_load_si128((const __m128i *)(s + i)), _SIDD_UBYTE_OPS | _SIDD_CMP_EQUAL_ANY);
            if (idx < 16) { total += i + (size_t)idx; break; }
        }
        s[hit] = (char)('a' + hit % 20);
    }
    free(s);
    return total;
}

__attribute__((target("avx2,fma"))) static void saxpy256(float *y, const float *x, float a) {
    __m256 va = _mm256_set1_ps(a);
    for (int i = 0; i < 4096; i += 8) _mm256_store_ps(y + i, _mm256_fmadd_ps(va, _mm256_load_ps(x + i), _mm256_load_ps(y + i)));
}

KERNEL(avx2_fma_saxpy, "simd", 40000, F_AVX2 | F_FMA, "256-bit vfmadd saxpy over 4096 floats") {
    float *x = aligned_alloc(64, 4096 * 4), *y = aligned_alloc(64, 4096 * 4);
    for (int i = 0; i < 4096; i++) { x[i] = (float)i * 0.5f; y[i] = (float)(4096 - i); }
    for (uint64_t it = 0; it < n; it++) saxpy256(y, x, it & 1 ? 0.999f : 1.001f);
    uint64_t h = hash_bytes(y, 4096 * 4);
    free(x);
    free(y);
    return h;
}

__attribute__((target("avx2"))) static uint64_t gather_sum(const int32_t *table, const int32_t *idx, int count) {
    __m256i acc = _mm256_setzero_si256();
    for (int i = 0; i < count; i += 8)
        acc = _mm256_add_epi32(acc, _mm256_i32gather_epi32(table, _mm256_load_si256((const __m256i *)(idx + i)), 4));
    __m128i r = _mm_add_epi32(_mm256_castsi256_si128(acc), _mm256_extracti128_si256(acc, 1));
    return hash_m128(r);
}

KERNEL(avx2_gather, "simd", 60000, F_AVX2, "vpgatherdd from a 4 KiB table (4096 indices)") {
    int32_t *table = bench_buffer(4096, 16), *idx = aligned_alloc(32, 4096 * 4);
    uint64_t s = 5, h = 0;
    for (int i = 0; i < 4096; i++) idx[i] = (int32_t)(xorshift(&s) & 1023);
    for (uint64_t it = 0; it < n; it++) { h ^= gather_sum(table, idx, 4096); idx[it & 4095] ^= 1; }
    free(table);
    free(idx);
    return h;
}

__attribute__((target("avx2"))) static __m256i avx_int_step(__m256i a, __m256i b) {
    a = _mm256_add_epi32(a, _mm256_shuffle_epi32(b, 0x4e));
    b = _mm256_xor_si256(b, _mm256_permute4x64_epi64(a, 0x93));
    return _mm256_add_epi64(_mm256_mullo_epi32(a, b), _mm256_srli_epi64(b, 7));
}

__attribute__((target("avx2"))) static uint64_t avx_int_loop(uint64_t n) {
    __m256i a = _mm256_setr_epi32(1, 2, 3, 4, 5, 6, 7, 8), b = _mm256_set1_epi32(0x01234567);
    for (uint64_t i = 0; i < n; i++) {
        __m256i c = avx_int_step(a, b);
        b = a;
        a = c;
    }
    a = _mm256_xor_si256(a, b);
    return hash_m128(_mm_xor_si128(_mm256_castsi256_si128(a), _mm256_extracti128_si256(a, 1)));
}

KERNEL(avx2_int_mix, "simd", 20000000, F_AVX2, "256-bit integer add/xor/mul/permute chain") {
    return avx_int_loop(n);
}
#endif
