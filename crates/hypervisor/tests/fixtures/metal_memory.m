// Metal memory stress: CPU writes the GPU must see and GPU writes the CPU
// must see, across fresh allocations (driver address reuse) and persistent
// ring buffers. Natively and under rosemary-hv it must report 0 failures.
//
//   clang -fobjc-arc -O1 -arch arm64 metal_memory.m -framework Metal -framework Foundation -o metal_memory
//   ROSEMARY_HV_GPU_MEMORY=1 ROSEMARY_HV_SHARED_FILES=1 rosemary-hv ./metal_memory 10 4
//
// usage: metal_memory <seconds> <threads> [mode...]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char *kernel_source =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "\n"
    "// Copies what the CPU wrote, so the CPU can compare what the GPU saw.\n"
    "kernel void copy_words(device const uint *src [[buffer(0)]],\n"
    "                       device uint *dst [[buffer(1)]],\n"
    "                       uint i [[thread_position_in_grid]]) {\n"
    "    dst[i] = src[i];\n"
    "}\n"
    "\n"
    "// Writes a pattern the CPU then checks.\n"
    "kernel void fill_words(device uint *dst [[buffer(0)]],\n"
    "                       constant uint &seed [[buffer(1)]],\n"
    "                       uint i [[thread_position_in_grid]]) {\n"
    "    dst[i] = seed * 2654435761u + i;\n"
    "}\n"
    "\n"
    "// Reads a texture the CPU uploaded, into a buffer.\n"
    "kernel void read_texture(texture2d<uint, access::read> tex [[texture(0)]],\n"
    "                         device uint *dst [[buffer(0)]],\n"
    "                         uint2 p [[thread_position_in_grid]]) {\n"
    "    dst[p.y * tex.get_width() + p.x] = tex.read(p).r;\n"
    "}\n"
;

static id<MTLDevice> device;
static id<MTLComputePipelineState> copy_pso, fill_pso, tex_pso;
static double deadline;
static atomic_long failures, rounds_done[8];
static const char *mode_names[] = {"upload", "upload_wc", "ring", "ring_wc", "readback", "texture", "churn", "upload_nocopy"};
enum { UPLOAD, UPLOAD_WC, RING, RING_WC, READBACK, TEXTURE, CHURN, UPLOAD_NOCOPY, MODES };
static int enabled[MODES];

static double now(void) { return [NSDate timeIntervalSinceReferenceDate]; }

static uint32_t cpu_word(uint32_t seed, uint32_t i) { return (seed * 0x9E3779B1u) ^ (i * 0x85EBCA77u) ^ 0x5bd1e995u; }

static void report(int mode, uint32_t seed, const char *what, const void *addr, const uint32_t *got, uint32_t words,
                   uint32_t (*want)(uint32_t, uint32_t)) {
    uint32_t bad = 0, first = UINT32_MAX, zeros = 0, prev = 0;
    for (uint32_t i = 0; i < words; i++) {
        if (got[i] != want(seed, i)) {
            if (first == UINT32_MAX) first = i;
            bad++;
            if (got[i] == 0) zeros++;
            if (seed && got[i] == want(seed - 1, i)) prev++;
        }
    }
    if (!bad) return;
    atomic_fetch_add(&failures, 1);
    fprintf(stderr,
            "FAIL %s %s seed %u at %p: %u/%u words wrong (%u zero, %u previous round), first [%u] got %#x want %#x\n",
            mode_names[mode], what, seed, addr, bad, words, zeros, prev, first, got[first], want(seed, first));
}

static uint32_t gpu_word(uint32_t seed, uint32_t i) { return seed * 2654435761u + i; }

static id<MTLBuffer> output_buffer(uint32_t words) {
    return [device newBufferWithLength:words * 4 options:MTLResourceStorageModeShared];
}

static void dispatch_copy(id<MTLCommandQueue> q, id<MTLBuffer> src, NSUInteger src_off, id<MTLBuffer> dst, uint32_t words) {
    id<MTLCommandBuffer> cb = [q commandBuffer];
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:copy_pso];
    [e setBuffer:src offset:src_off atIndex:0];
    [e setBuffer:dst offset:0 atIndex:1];
    [e dispatchThreads:MTLSizeMake(words, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
    [e endEncoding];
    [cb commit];
    [cb waitUntilCompleted];
    if (cb.error) fprintf(stderr, "command buffer error: %s\n", cb.error.description.UTF8String);
}

static const uint32_t sizes[] = {256, 1024, 4096, 16384, 65536, 262144};
#define NSIZES (sizeof sizes / sizeof sizes[0])

static void upload(id<MTLCommandQueue> q, int mode, uint32_t seed) {
    uint32_t words = sizes[seed % NSIZES];
    MTLResourceOptions opts = MTLResourceStorageModeShared;
    if (mode == UPLOAD_WC) opts |= MTLResourceCPUCacheModeWriteCombined;
    id<MTLBuffer> src;
    void *nocopy = NULL;
    if (mode == UPLOAD_NOCOPY) {
        size_t len = ((size_t)words * 4 + 16383) & ~(size_t)16383;
        posix_memalign(&nocopy, 16384, len);
        src = [device newBufferWithBytesNoCopy:nocopy length:len options:opts deallocator:^(void *p, NSUInteger n) { free(p); }];
        if (!src) { fprintf(stderr, "FAIL upload_nocopy: no buffer\n"); atomic_fetch_add(&failures, 1); free(nocopy); return; }
    } else {
        src = [device newBufferWithLength:words * 4 options:opts];
    }
    uint32_t *p = src.contents;
    for (uint32_t i = 0; i < words; i++) p[i] = cpu_word(seed, i);
    id<MTLBuffer> dst = output_buffer(words);
    dispatch_copy(q, src, 0, dst, words);
    report(mode, seed, "gpu saw", p, dst.contents, words, cpu_word);
}

// A persistent buffer written slot by slot, as a renderer's per-frame
// constants and dynamic vertices are.
static void ring(id<MTLCommandQueue> q, int mode, id<MTLBuffer> buf, id<MTLBuffer> dst, uint32_t seed) {
    const uint32_t words = 4096, slots = buf.length / (words * 4);
    uint32_t slot = seed % slots;
    uint32_t *p = (uint32_t *)buf.contents + slot * words;
    for (uint32_t i = 0; i < words; i++) p[i] = cpu_word(seed, i);
    dispatch_copy(q, buf, slot * words * 4, dst, words);
    report(mode, seed, "gpu saw", p, dst.contents, words, cpu_word);
}

static void readback(id<MTLCommandQueue> q, uint32_t seed) {
    uint32_t words = sizes[seed % NSIZES];
    id<MTLBuffer> dst = output_buffer(words);
    id<MTLCommandBuffer> cb = [q commandBuffer];
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:fill_pso];
    [e setBuffer:dst offset:0 atIndex:0];
    [e setBytes:&seed length:4 atIndex:1];
    [e dispatchThreads:MTLSizeMake(words, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
    [e endEncoding];
    [cb commit];
    [cb waitUntilCompleted];
    report(READBACK, seed, "cpu saw", dst.contents, dst.contents, words, gpu_word);
}

static void texture(id<MTLCommandQueue> q, uint32_t seed) {
    uint32_t side = 64u << (seed % 4), words = side * side;
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR32Uint
                                                                                 width:side
                                                                                height:side
                                                                             mipmapped:NO];
    d.usage = MTLTextureUsageShaderRead;
    d.storageMode = MTLStorageModeShared;
    id<MTLTexture> tex = [device newTextureWithDescriptor:d];
    uint32_t *data = malloc(words * 4);
    for (uint32_t i = 0; i < words; i++) data[i] = cpu_word(seed, i);
    [tex replaceRegion:MTLRegionMake2D(0, 0, side, side) mipmapLevel:0 withBytes:data bytesPerRow:side * 4];
    free(data);
    id<MTLBuffer> dst = output_buffer(words);
    id<MTLCommandBuffer> cb = [q commandBuffer];
    id<MTLComputeCommandEncoder> e = [cb computeCommandEncoder];
    [e setComputePipelineState:tex_pso];
    [e setTexture:tex atIndex:0];
    [e setBuffer:dst offset:0 atIndex:0];
    [e dispatchThreads:MTLSizeMake(side, side, 1) threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
    [e endEncoding];
    [cb commit];
    [cb waitUntilCompleted];
    report(TEXTURE, seed, "gpu saw", (__bridge void *)tex, dst.contents, words, cpu_word);
}

// Allocates and frees buffers nonstop so drivers recycle addresses.
static void churn(uint32_t seed) {
    NSMutableArray *keep = [NSMutableArray array];
    for (int i = 0; i < 16; i++) {
        id<MTLBuffer> b = [device newBufferWithLength:sizes[(seed + i) % NSIZES] * 4 options:MTLResourceStorageModeShared];
        memset(b.contents, 0xa5, b.length);
        [keep addObject:b];
    }
}

static void *worker(void *arg) {
    uintptr_t index = (uintptr_t)arg;
    id<MTLCommandQueue> q = [device newCommandQueue];
    id<MTLBuffer> ring_buf = [device newBufferWithLength:8 * 4096 * 4 options:MTLResourceStorageModeShared];
    id<MTLBuffer> ring_wc = [device newBufferWithLength:8 * 4096 * 4
                                                options:MTLResourceStorageModeShared | MTLResourceCPUCacheModeWriteCombined];
    id<MTLBuffer> ring_dst = output_buffer(4096);
    uint32_t seed = (uint32_t)index * 1000003u + 1;
    while (now() < deadline) {
        for (int mode = 0; mode < MODES; mode++) {
            if (!enabled[mode]) continue;
            @autoreleasepool {
                switch (mode) {
                case UPLOAD: case UPLOAD_WC: case UPLOAD_NOCOPY: upload(q, mode, seed); break;
                case RING: ring(q, mode, ring_buf, ring_dst, seed); break;
                case RING_WC: ring(q, mode, ring_wc, ring_dst, seed); break;
                case READBACK: readback(q, seed); break;
                case TEXTURE: texture(q, seed); break;
                case CHURN: churn(seed); break;
                }
            }
            atomic_fetch_add(&rounds_done[mode], 1);
        }
        seed++;
    }
    return NULL;
}

static id<MTLComputePipelineState> pipeline(id<MTLLibrary> lib, NSString *name) {
    NSError *err = nil;
    id<MTLComputePipelineState> p = [device newComputePipelineStateWithFunction:[lib newFunctionWithName:name] error:&err];
    if (!p) { fprintf(stderr, "pipeline %s: %s\n", name.UTF8String, err.description.UTF8String); exit(2); }
    return p;
}

int main(int argc, char **argv) {
    if (argc < 3) { fprintf(stderr, "usage: %s <seconds> <threads> [mode...]\n", argv[0]); return 2; }
    setvbuf(stdout, NULL, _IOLBF, 0);
    @autoreleasepool {
        device = MTLCreateSystemDefaultDevice();
        if (!device) { fprintf(stderr, "no Metal device\n"); return 2; }
        NSError *err = nil;
        id<MTLLibrary> lib = [device newLibraryWithSource:@(kernel_source) options:nil error:&err];
        if (!lib) { fprintf(stderr, "library: %s\n", err.description.UTF8String); return 2; }
        copy_pso = pipeline(lib, @"copy_words");
        fill_pso = pipeline(lib, @"fill_words");
        tex_pso = pipeline(lib, @"read_texture");
        if (argc == 3) {
            for (int m = 0; m < MODES; m++) enabled[m] = m != UPLOAD_NOCOPY;
        }
        for (int a = 3; a < argc; a++)
            for (int m = 0; m < MODES; m++)
                if (!strcmp(argv[a], mode_names[m])) enabled[m] = 1;
        deadline = now() + atof(argv[1]);
        int threads = atoi(argv[2]);
        pthread_t t[64];
        for (int i = 0; i < threads; i++) pthread_create(&t[i], NULL, worker, (void *)(uintptr_t)i);
        for (int i = 0; i < threads; i++) pthread_join(t[i], NULL);
    }
    for (int m = 0; m < MODES; m++)
        if (enabled[m]) printf("%-14s %ld rounds\n", mode_names[m], atomic_load(&rounds_done[m]));
    printf("%ld failures\n", atomic_load(&failures));
    return atomic_load(&failures) ? 1 : 0;
}
