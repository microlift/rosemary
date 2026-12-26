//! What a guest under a prefix shares with the host and with other prefixes.
#![cfg(target_os = "macos")]

mod common;

use std::path::{Path, PathBuf};

struct Prefix(PathBuf);

impl Prefix {
    fn new(name: &str) -> Prefix {
        let directory =
            std::env::temp_dir().join(format!("rosemary-{name}-{}", std::process::id()));
        prefix::layout::create(&directory).unwrap();
        Prefix(directory)
    }
}

impl Drop for Prefix {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `guest` under `prefix`; its exit status, with its output for a failure.
fn run(prefix: &Path, guest: &str, action: &str) -> (Option<i32>, String) {
    let output = common::driver_command()
        .env("ROSEMARY_PREFIX", prefix)
        .env("ROSEMARY_PREFIX_HOME", "prefix")
        .env("ROSEMARY_OBJC", "builtin")
        .env("ROSEMARY_LIBC", "builtin")
        .env("ROSEMARY_SERVER", "off")
        .args(["run", "--emulated", guest, action])
        .output()
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    (output.status.code(), String::from_utf8_lossy(&said).into())
}

const NAMES: &str = r#"
#include <fcntl.h>
#include <semaphore.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/sem.h>

int main(int argc, char **argv) {
    const char *name = "/rosemary-isolation";
    const key_t key = 0x52534d59;
    if (strcmp(argv[1], "make") == 0) {
        if (sem_open(name, O_CREAT, 0600, 1) == SEM_FAILED) return 1;
        if (shm_open(name, O_CREAT | O_RDWR, 0600) < 0) return 2;
        return semget(key, 1, IPC_CREAT | 0600) < 0 ? 3 : 0;
    }
    if (strcmp(argv[1], "remove") == 0) {
        int set = semget(key, 1, 0600);
        return sem_unlink(name) | shm_unlink(name) | semctl(set, 0, IPC_RMID);
    }
    // A bit for each object found.
    return (sem_open(name, 0) != SEM_FAILED) | (shm_open(name, O_RDWR) >= 0) << 1
        | (semget(key, 1, 0600) >= 0) << 2;
}
"#;

#[test]
fn ipc_names_are_shared_within_a_prefix_only() {
    let Some(guest) = common::build_x86_64("ipc_names", NAMES, &[]) else {
        skip!("cannot build x86_64 fixtures");
    };
    let (one, two) = (Prefix::new("ipc-one"), Prefix::new("ipc-two"));
    let made = run(&one.0, &guest, "make");
    let (same, other) = (run(&one.0, &guest, "look"), run(&two.0, &guest, "look"));
    let removed = run(&one.0, &guest, "remove");
    assert_eq!(made.0, Some(0), "{}", made.1);
    assert_eq!(same.0, Some(0b111), "{}", same.1);
    assert_eq!(other.0, Some(0), "{}", other.1);
    assert_eq!(removed.0, Some(0), "{}", removed.1);
}

/// Every expectation here is macOS's own answer.
const METHODS: &str = r#"
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import <Security/Security.h>
#include <stdio.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "failed: %s\n", #test); return 1; } } while (0)

static int layers(void) {
    CALayer *layer = [CALayer layer];
    CHECK(layer.actions == nil);
    layer.actions = @{@"position" : [NSNull null], @"bounds" : @"action"};
    CHECK([layer actionForKey:@"position"] == nil);
    CHECK([(id)[layer actionForKey:@"bounds"] isEqual:@"action"]);
    CAMetalLayer *metal = [CAMetalLayer layer];
    CHECK(!metal.presentsWithTransaction);
    metal.presentsWithTransaction = YES;
    CHECK(metal.presentsWithTransaction);
    return 0;
}

static int fonts(void) {
    const CGFloat scaled[6] = {13, 0, 0, 13, 0, 0};
    CHECK([NSFont fontWithName:@"Helvetica" matrix:scaled].pointSize == 13);
    NSFont *arial = [NSFont fontWithName:@"Arial" size:24];
    CHECK(NSEqualSizes(arial.maximumAdvancement, NSMakeSize(48, 0)));
    NSFontDescriptor *plain = [NSFontDescriptor fontDescriptorWithName:@"Arial" size:14];
    NSFontDescriptor *bold = [plain fontDescriptorWithSymbolicTraits:NSFontBoldTrait];
    CHECK([[NSFont fontWithDescriptor:bold size:0].fontName isEqual:@"Arial-BoldMT"]);
    CHECK([[NSFontDescriptor fontDescriptorWithName:@"Zapfino" size:14]
              fontDescriptorWithSymbolicTraits:NSFontBoldTrait] == nil);
    return 0;
}

static int window_menu(void) {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Window"];
    NSApp.windowsMenu = menu;
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 50, 50)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:YES];
    CHECK(window.orderedIndex == 1);
    [NSApp addWindowsItem:window title:@"one" filename:NO];
    [NSApp addWindowsItem:window title:@"again" filename:NO];
    CHECK(menu.numberOfItems == 1 && [[menu itemAtIndex:0].title isEqual:@"one"]);
    [NSApp changeWindowsItem:window title:@"two" filename:NO];
    CHECK(menu.numberOfItems == 1 && [[menu itemAtIndex:0].title isEqual:@"two"]);
    [NSApp removeWindowsItem:window];
    CHECK(menu.numberOfItems == 0);
    return 0;
}

static int collections(void) {
    NSDictionary *dictionary = @{@"a" : @[@1, [NSNull null]]};
    CHECK([[dictionary mutableCopy] isEqual:dictionary] && dictionary.hash == 1);
    CHECK([[NSSet setWithObject:dictionary] containsObject:[dictionary mutableCopy]]);
    CHECK(![@[@1] isEqual:@{@1 : @1}]);
    NSError *error = nil;
    NSURL *file = [NSURL fileURLWithPath:@"/tmp/collections.plist"];
    CHECK([@{@"a" : @1} writeToURL:file error:&error] && error == nil);
    CHECK([[NSDictionary dictionaryWithContentsOfURL:file] isEqual:@{@"a" : @1}]);
    CHECK(![@{@"a" : [NSObject new]} writeToURL:file error:&error]);
    CHECK(error.code == NSPropertyListWriteStreamError);
    return 0;
}

static int gradient(void) {
    unsigned char pixels[4 * 4] = {0};
    CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
    CGContextRef context = CGBitmapContextCreate(pixels, 4, 1, 8, 16, space,
        kCGImageAlphaPremultipliedLast);
    const CGFloat ends[8] = {0, 0, 0, 1, 1, 1, 1, 1};
    CGGradientRef ramp = CGGradientCreateWithColorComponents(space, ends, NULL, 2);
    CGContextDrawLinearGradient(context, ramp, CGPointZero, CGPointMake(4, 0), 0);
    CHECK(pixels[0] < pixels[4] && pixels[4] < pixels[8] && pixels[8] < pixels[12]);
    CHECK(pixels[3] == 255);
    return 0;
}

static int keychain(void) {
    CHECK(SecKeychainAddGenericPassword(NULL, 7, "service", 7, "account", 6, "secret", NULL) == 0);
    UInt32 length = 0;
    void *data = NULL;
    CHECK(SecKeychainFindGenericPassword(NULL, 7, "service", 7, "account", &length, &data, NULL) == 0);
    CHECK(length == 6 && memcmp(data, "secret", 6) == 0);
    return 0;
}

// The host would answer procNotFound: no process has this id.
static int apple_events(void) {
    pid_t nobody = 0x7ffffff0;
    AEDesc target;
    CHECK(AECreateDesc(typeKernelProcessID, &nobody, sizeof nobody, &target) == noErr);
    CHECK(AESendMessage(&target, NULL, kAENoReply, kAEDefaultTimeout) == errAEEventNotPermitted);
    CHECK(AEDisposeDesc(&target) == noErr);
    return 0;
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        return apple_events() || layers() || fonts() || window_menu() || collections() || gradient() || keychain();
    }
}
"#;

#[test]
fn a_client_finds_the_appkit_methods_it_sends() {
    let Some(guest) = common::build_x86_64(
        "client_methods",
        METHODS,
        &[
            "-w",
            "-x",
            "objective-c",
            "-framework",
            "Cocoa",
            "-framework",
            "QuartzCore",
            "-framework",
            "Security",
        ],
    ) else {
        skip!("cannot build x86_64 fixtures");
    };
    let prefix = Prefix::new("client-methods");
    let (status, said) = run(&prefix.0, &guest, "");
    assert_eq!(status, Some(0), "{said}");
}
