//! `CGLTexImageIOSurface2D`, which this runtime emulates with copies: the
//! surface goes into the texture when it is bound, and the texture back out
//! into the surface at a flush. See `opengl::surface`.

mod common;

const SOURCE: &str = r#"
#define GL_SILENCE_DEPRECATION
#include <CoreFoundation/CoreFoundation.h>
#include <IOSurface/IOSurface.h>
#include <OpenGL/OpenGL.h>
#include <OpenGL/CGLIOSurface.h>
#include <OpenGL/gl3.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define CHECK(test) do { if (!(test)) { printf("line %d: %s\n", __LINE__, #test); return 1; } } while (0)
#define WIDTH 8
#define HEIGHT 4
/// Wider than a row of pixels, so that a copy honouring the row length shows.
#define ROW 64
#define PADDING 0xab
/// Opaque red, as `GL_BGRA` with `GL_UNSIGNED_INT_8_8_8_8_REV` stores it.
#define RED 0xffff0000u

static CFNumberRef number(int value) {
    return CFNumberCreate(NULL, kCFNumberIntType, &value);
}

static void fill(IOSurfaceRef surface, uint32_t bias) {
    IOSurfaceLock(surface, 0, NULL);
    uint8_t *base = IOSurfaceGetBaseAddress(surface);
    memset(base, PADDING, ROW * HEIGHT);
    for (int y = 0; y < HEIGHT; y++)
        for (int x = 0; x < WIDTH; x++) ((uint32_t *)(base + y * ROW))[x] = bias + y * WIDTH + x;
    IOSurfaceUnlock(surface, 0, NULL);
}

static int texture_holds(uint32_t bias) {
    uint32_t pixels[WIDTH * HEIGHT];
    glGetTexImage(GL_TEXTURE_RECTANGLE, 0, GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV, pixels);
    for (int i = 0; i < WIDTH * HEIGHT; i++)
        if (pixels[i] != bias + i) return 0;
    return 1;
}

int main(void) {
    CGLPixelFormatAttribute attributes[] = {
        kCGLPFAOpenGLProfile, (CGLPixelFormatAttribute)kCGLOGLPVersion_GL4_Core, 0
    };
    CGLPixelFormatObj pixel_format;
    GLint count;
    CGLContextObj context;
    CHECK(CGLChoosePixelFormat(attributes, &pixel_format, &count) == kCGLNoError && pixel_format);
    CHECK(CGLCreateContext(pixel_format, NULL, &context) == kCGLNoError);
    CGLSetCurrentContext(context);

    const void *keys[] = {
        kIOSurfaceWidth, kIOSurfaceHeight, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    };
    const void *values[] = { number(WIDTH), number(HEIGHT), number(4), number(ROW) };
    CFDictionaryRef properties = CFDictionaryCreate(NULL, keys, values, 4,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    IOSurfaceRef surface = IOSurfaceCreate(properties);
    CHECK(surface && IOSurfaceGetBytesPerRow(surface) == ROW);
    fill(surface, 1);

    GLuint texture, framebuffer;
    glGenTextures(1, &texture);
    glBindTexture(GL_TEXTURE_RECTANGLE, texture);
    CHECK(CGLTexImageIOSurface2D(context, GL_TEXTURE_RECTANGLE, GL_RGB, WIDTH, HEIGHT, GL_RGB,
                                 GL_FLOAT, surface, 0) == kCGLBadMatch);
    CHECK(CGLTexImageIOSurface2D(context, GL_TEXTURE_RECTANGLE, GL_RGBA, WIDTH, HEIGHT, GL_BGRA,
                                 GL_UNSIGNED_INT_8_8_8_8_REV, surface, 1) == kCGLBadValue);
    CHECK(CGLTexImageIOSurface2D(context, GL_TEXTURE_RECTANGLE, GL_RGBA, WIDTH, HEIGHT, GL_BGRA,
                                 GL_UNSIGNED_INT_8_8_8_8_REV, surface, 0) == kCGLNoError);
    CHECK(texture_holds(1));

    // Drawn into, then handed on at a flush, around the guest's own state.
    glGenFramebuffers(1, &framebuffer);
    glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_RECTANGLE, texture, 0);
    CHECK(glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE);
    glClearColor(1, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glPixelStorei(GL_PACK_ALIGNMENT, 8);
    glFlush();
    GLint read = 0, draw = 0, pack = 0, row_length = -1;
    glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &read);
    glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &draw);
    glGetIntegerv(GL_PACK_ALIGNMENT, &pack);
    glGetIntegerv(GL_PACK_ROW_LENGTH, &row_length);
    CHECK(read == (GLint)framebuffer && draw == (GLint)framebuffer);
    CHECK(pack == 8 && row_length == 0);
    IOSurfaceLock(surface, kIOSurfaceLockReadOnly, NULL);
    const uint8_t *base = IOSurfaceGetBaseAddress(surface);
    for (int y = 0; y < HEIGHT; y++) {
        for (int x = 0; x < WIDTH; x++) CHECK(((const uint32_t *)(base + y * ROW))[x] == RED);
        for (int i = WIDTH * 4; i < ROW; i++) CHECK(base[y * ROW + i] == PADDING);
    }
    IOSurfaceUnlock(surface, kIOSurfaceLockReadOnly, NULL);

    // Written on the CPU, then seen by the texture the next time it is bound.
    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    fill(surface, 100);
    glBindTexture(GL_TEXTURE_RECTANGLE, 0);
    glBindTexture(GL_TEXTURE_RECTANGLE, texture);
    CHECK(texture_holds(100));
    glGetIntegerv(GL_UNPACK_ROW_LENGTH, &row_length);
    CHECK(row_length == 0);
    CHECK(glGetError() == GL_NO_ERROR);

    glDeleteFramebuffers(1, &framebuffer);
    glDeleteTextures(1, &texture);
    CFRelease(surface);
    puts("surface shared");
    return 0;
}
"#;

#[test]
fn a_texture_bound_to_a_surface_follows_it_both_ways() {
    if cfg!(windows) && !sdl3::available() {
        skip!("no SDL3.dll")
    }
    let Some(path) = common::build_x86_64(
        "gl_iosurface",
        SOURCE,
        &[
            "-framework",
            "OpenGL",
            "-framework",
            "IOSurface",
            "-framework",
            "CoreFoundation",
        ],
    ) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = common::run_guest_env(
        &[
            ("ROSEMARY_OBJC", "builtin"),
            ("ROSEMARY_BUNDLED", "1"),
            ("ROSEMARY_PREFIX", "off"),
            ("ROSEMARY_LIBC", "builtin"),
        ],
        &path,
        &[],
    );
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    assert_eq!(out, "surface shared\n", "stderr: {err}");
}
