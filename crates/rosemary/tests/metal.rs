mod common;

// The guest runs on its process's main thread, as SDL's Cocoa driver requires.
const SOURCE: &str = r#"
#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#include <stdio.h>

#define CHECK(value) do { if (!(value)) { fprintf(stderr, "line %d: %s\n", __LINE__, #value); return 1; } } while (0)

int main(void) {
    [NSApplication sharedApplication];
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    CHECK(device);
    NSError *error = nil;
    id<MTLLibrary> library = [device newLibraryWithSource:
        @"kernel void clear(device uint* output [[buffer(0)]]) { output[0] = 42; }"
        options:nil error:&error];
    CHECK(library && !error);
    id<MTLFunction> function = [library newFunctionWithName:@"clear"];
    id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:function error:&error];
    CHECK(pipeline && !error);
    id<MTLBuffer> buffer = [device newBufferWithLength:16 options:MTLResourceStorageModeShared];
    id<MTLCommandQueue> queue = [device newCommandQueue];
    CHECK(buffer && queue);
    id<MTLCommandBuffer> command = [queue commandBuffer];
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    [compute setComputePipelineState:pipeline];
    [compute setBuffer:buffer offset:0 atIndex:0];
    [compute dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
    [compute endEncoding];
    [command commit];
    [command waitUntilCompleted];
    CHECK(command.status == MTLCommandBufferStatusCompleted);
    CHECK(*(unsigned int *)buffer.contents == 42);

    NSRect rect = NSMakeRect(0, 0, 320, 240);
    NSWindow *window = [[NSWindow alloc] initWithContentRect:rect
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    NSView *view = [[NSView alloc] initWithFrame:rect];
    [window setContentView:view];
    CAMetalLayer *layer = [CAMetalLayer layer];
    layer.device = device;
    layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
    layer.drawableSize = CGSizeMake(320, 240);
    [view setLayer:layer];
    [view setWantsLayer:YES];
    [window orderFront:nil];
    for (int frame = 0; frame < 12; ++frame) {
        id<CAMetalDrawable> drawable = [layer nextDrawable];
        CHECK(drawable);
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = drawable.texture;
        pass.colorAttachments[0].loadAction = MTLLoadActionClear;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        pass.colorAttachments[0].clearColor = MTLClearColorMake(0.25, 0.5, 0.75, 1.0);
        command = [queue commandBuffer];
        id<MTLRenderCommandEncoder> render = [command renderCommandEncoderWithDescriptor:pass];
        CHECK(render);
        [render endEncoding];
        [command presentDrawable:drawable];
        [command commit];
        [command waitUntilCompleted];
        CHECK(command.status == MTLCommandBufferStatusCompleted);
    }
    [window close];
    puts("translated compute and presentation verified");
    return 0;
}
"#;

// Presents a first frame, then the rest with the timing its argument names,
// by both the command buffer's and the drawable's own form, and checks
// `presentedTime` against it: "at-time" shows each frame no sooner than the
// time it asked for, counted from the first frame's `presentedTime`, and
// "minimum-duration" each after the last has been shown for DURATION, but not
// long after. The layer covers its window, which lets it be presented directly.
const TIMED_SOURCE: &str = r#"
#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define CHECK(value) do { if (!(value)) { fprintf(stderr, "line %d: %s\n", __LINE__, #value); return 1; } } while (0)

#define FRAMES 5
#define INTERVAL 0.1
// Shorter than a window takes to give back a directly presented drawable it
// keeps showing, which the minimum duration must not wait for.
#define DURATION 0.02
#define MAX_LATENESS 0.05
// presentedTime is host time in seconds, where a sum rounds.
#define ROUNDING 1e-9
#define PRESENT_TIMEOUT_POLLS 2000
#define POLL_MICROSECONDS 2000

static CFTimeInterval requested[FRAMES];
static CFTimeInterval shown[FRAMES];
static atomic_int presented;

// Later work is what retires a finished presentation copy, and the main
// thread's events what give the window its surface.
static BOOL await_presented(id<MTLCommandQueue> queue, int frames) {
    for (int poll = 0; atomic_load(&presented) < frames; ++poll) {
        if (poll == PRESENT_TIMEOUT_POLLS) {
            return NO;
        }
        NSEvent *event;
        while ((event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:nil
                inMode:NSDefaultRunLoopMode dequeue:YES])) {
            [NSApp sendEvent:event];
        }
        id<MTLCommandBuffer> later = [queue commandBuffer];
        [later commit];
        [later waitUntilCompleted];
        usleep(POLL_MICROSECONDS);
    }
    return YES;
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    BOOL atTime = strcmp(argv[1], "at-time") == 0;
    CHECK(atTime || strcmp(argv[1], "minimum-duration") == 0);
    [NSApplication sharedApplication];
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    CHECK(device);
    id<MTLCommandQueue> queue = [device newCommandQueue];
    NSRect rect = NSMakeRect(0, 0, 320, 240);
    NSWindow *window = [[NSWindow alloc] initWithContentRect:rect
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskFullSizeContentView
        backing:NSBackingStoreBuffered defer:NO];
    NSView *view = window.contentView;
    CAMetalLayer *layer = [CAMetalLayer layer];
    layer.device = device;
    layer.opaque = YES;
    layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
    layer.drawableSize = CGSizeMake(320, 240);
    [view setLayer:layer];
    [view setWantsLayer:YES];
    [window orderFront:nil];
    for (int frame = 0; frame < FRAMES; ++frame) {
        id<CAMetalDrawable> drawable = [layer nextDrawable];
        CHECK(drawable);
        [drawable addPresentedHandler:^(id<MTLDrawable> done) {
            shown[frame] = done.presentedTime;
            atomic_fetch_add(&presented, 1);
        }];
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = drawable.texture;
        pass.colorAttachments[0].loadAction = MTLLoadActionClear;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        id<MTLCommandBuffer> command = [queue commandBuffer];
        [[command renderCommandEncoderWithDescriptor:pass] endEncoding];
        requested[frame] = shown[0] + frame * INTERVAL;
        BOOL last = frame == FRAMES - 1;
        CFTimeInterval before = CACurrentMediaTime();
        if (frame == 0) {
            [command presentDrawable:drawable];
        } else if (!last && atTime) {
            [command presentDrawable:drawable atTime:requested[frame]];
        } else if (!last) {
            [command presentDrawable:drawable afterMinimumDuration:DURATION];
        }
        [command commit];
        if (frame == 0) {
            CHECK(await_presented(queue, 1));
            // presentedTime is on the guest's own media clock.
            CHECK(before <= shown[0] && shown[0] <= CACurrentMediaTime());
        } else if (last) {
            [command waitUntilScheduled];
            if (atTime) {
                [drawable presentAtTime:requested[frame]];
            } else {
                [drawable presentAfterMinimumDuration:DURATION];
            }
        }
    }
    CHECK(await_presented(queue, FRAMES));
    for (int frame = 1; frame < FRAMES; ++frame) {
        CHECK(shown[frame] != 0);
        if (atTime) {
            CHECK(shown[frame] >= requested[frame]);
        } else {
            CHECK(shown[frame] - shown[frame - 1] >= DURATION - ROUNDING);
            // The first timed frame follows one the fixture waited out.
            CHECK(frame == 1 || shown[frame] - shown[frame - 1] < DURATION + MAX_LATENESS);
        }
    }
    [window close];
    puts("timed presentation verified");
    return 0;
}
"#;

fn build(name: &str, source: &str) -> String {
    let host_arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    common::build_x86_64(
        name,
        source,
        &[
            "-x",
            "objective-c",
            "-framework",
            "AppKit",
            "-framework",
            "Metal",
            "-framework",
            "QuartzCore",
            "-arch",
            host_arch,
        ],
    )
    .expect("compile the Metal fixture")
}

fn fixture() -> String {
    static FIXTURE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FIXTURE
        .get_or_init(|| build("builtin_metal", SOURCE))
        .clone()
}

/// Why this host cannot run a Metal fixture.
fn unavailable() -> Option<&'static str> {
    if std::env::var_os("ROSEMARY_TEST_VULKAN").is_none() {
        return Some("set ROSEMARY_TEST_VULKAN=1 with a GPU and graphical session");
    }
    if !common::can_build_x86_64() {
        return Some("cannot build Mach-O Metal fixture");
    }
    None
}

/// Run a fixture which must succeed, for its stdout and stderr.
fn run(engine: &str, path: &str, args: &[&str]) -> (String, String) {
    let output = common::driver_command()
        .args(["run", engine, path])
        .args(args)
        .env("ROSEMARY_OBJC", "builtin")
        .env("ROSEMARY_BUNDLED", "1")
        .env("ROSEMARY_PREFIX", "off")
        .env("ROSEMARY_TRACE_METAL", "1")
        // No menu strip above the content, which a window-covering layer needs.
        .env("ROSEMARY_MENU", "none")
        .output()
        .expect("run the Metal fixture");
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{engine}: stdout: {out}\nstderr: {err}"
    );
    (out, err)
}

fn verify(engine: &str) {
    if let Some(reason) = unavailable() {
        skip!("{reason}")
    }
    let (out, err) = run(engine, &fixture(), &[]);
    assert!(
        out.contains("translated compute and presentation verified"),
        "{out}\n{err}"
    );
    assert!(
        err.contains("first window swapchain"),
        "no swapchain: {err}"
    );
    assert!(!err.contains("presenting through a readback"), "{err}");
    assert!(!err.contains("swapchain presentation failed"), "{err}");
}

#[test]
fn an_emulated_guest_runs_translated_compute_and_presents() {
    verify("--emulated");
}

#[cfg(target_os = "macos")]
#[test]
fn a_native_guest_runs_translated_compute_and_presents() {
    verify("--native");
}

fn timed_fixture() -> String {
    static FIXTURE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FIXTURE
        .get_or_init(|| build("builtin_metal_timed", TIMED_SOURCE))
        .clone()
}

fn verify_timed(timing: &str) {
    if let Some(reason) = unavailable() {
        skip!("{reason}")
    }
    let (out, err) = run("--emulated", &timed_fixture(), &[timing]);
    assert!(out.contains("timed presentation verified"), "{out}\n{err}");
}

#[test]
fn a_drawable_presented_at_a_time_is_shown_no_sooner() {
    verify_timed("at-time");
}

#[test]
fn a_drawable_presented_after_a_minimum_duration_follows_the_last_frame_no_sooner() {
    verify_timed("minimum-duration");
}
