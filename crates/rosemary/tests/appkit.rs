mod common;

use common::{appkit_fixture, run_guest_env};

fn launch() -> Option<(Option<i32>, String, String)> {
    let path = appkit_fixture()?;
    Some(run_guest_env(&[("ROSEMARY_OBJC", "builtin")], &path, &[]))
}

#[test]
fn the_delegate_wired_in_the_nib_is_told_the_application_launched() {
    let Some((status, out, err)) = launch() else {
        skip!("cannot build x86_64 fixtures")
    };
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines.first(),
        Some(&"will NSApplicationWillFinishLaunchingNotification"),
        "stdout: {out}\nstderr: {err}"
    );
    assert_eq!(
        lines.get(1),
        Some(&"did NSApplicationDidFinishLaunchingNotification"),
        "stdout: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("delegate is self 1\n"),
        "the nib's delegate outlet did not reach the application: {out}\nstderr: {err}"
    );
}

#[test]
fn a_guests_property_metadata_survives_the_replay() {
    let Some((status, out, err)) = launch() else {
        skip!("cannot build x86_64 fixtures")
    };
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("properties 1\n"),
        "the class reported no properties: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("property launches Ti,N,V_launches\n"),
        "the attribute string is not the one clang emitted: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("attributes 3 first T=i\n"),
        "the attribute string did not take apart: {out}\nstderr: {err}"
    );
}

const WINDOW_AUTOSAVE: &str = r#"
#import <AppKit/AppKit.h>
#include <stdio.h>
#include <string.h>

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "failed: %s\n", #test); return 1; } } while (0)

int main(int argc, char **argv) {
    CHECK(argc == 2);
    [NSApplication sharedApplication];
    NSRect saved = NSMakeRect(70, 150, 350, 240);
    NSRect initial = NSMakeRect(10, 20, 200, 150);
    NSWindow *window = [[NSWindow alloc] initWithContentRect:initial
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    CHECK(window);
    NSWindowController *controller = [[NSWindowController alloc] initWithWindow:window];
    controller.windowFrameAutosaveName = @"Main";
    CHECK([window.frameAutosaveName isEqualToString:@"Main"]);
    const char *action = argv[1];
    if (strcmp(action, "save") == 0) {
        [window setFrame:saved display:NO];
        CHECK(NSEqualRects(window.frame, saved));
        [window orderFront:nil];
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:2];
        while (window.frame.size.width != 380 && deadline.timeIntervalSinceNow > 0) {
            [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:deadline
                inMode:NSDefaultRunLoopMode dequeue:YES];
        }
        CHECK(window.frame.size.width == 380);
    } else if (strcmp(action, "zoom") == 0) {
        [window orderFront:nil];
        [window performZoom:nil];
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:2];
        NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
        NSString *key = @"NSWindow Frame Main";
        do {
            [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:deadline
                inMode:NSDefaultRunLoopMode dequeue:YES];
            if (window.zoomed && window.frame.size.width > 380
                && [[defaults stringForKey:key] isEqualToString:window.stringWithSavedFrame]) {
                return 0;
            }
        } while (deadline.timeIntervalSinceNow > 0);
        CHECK(0 && "zoomed frame was not saved");
    } else if (strcmp(action, "restore-zoom") == 0) {
        CHECK(window.zoomed);
        NSRect zoomed = window.frame;
        CHECK(zoomed.size.width > 380);
        [window orderFront:nil];
        CHECK(NSEqualRects(window.frame, zoomed));
        CHECK(window.zoomed);
    } else {
        saved.size.width = 380;
        CHECK(NSEqualRects(window.frame, saved));
        [window setFrameAutosaveName:@""];
        [window saveFrameUsingName:@"Manual"];
        [window setFrame:initial display:NO];
        CHECK([window setFrameUsingName:@"Manual"]);
        CHECK(NSEqualRects(window.frame, saved));

        NSWindow *fixed = [[NSWindow alloc] initWithContentRect:initial
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        NSSize size = fixed.frame.size;
        CHECK([fixed setFrameUsingName:@"Manual"]);
        CHECK(NSEqualRects(fixed.frame, NSMakeRect(
            saved.origin.x, NSMaxY(saved) - size.height, size.width, size.height)));
        CHECK([fixed setFrameUsingName:@"Manual" force:YES]);
        CHECK(NSEqualRects(fixed.frame, saved));

        [NSWindow removeFrameUsingName:@"Manual"];
        CHECK(![window setFrameUsingName:@"Manual"]);
    }
    return 0;
}
"#;

#[test]
#[ignore = "requires an SDL windowing session"]
fn a_window_restores_its_saved_frame_on_the_next_prefix_launch() {
    let Some(guest) = common::build_x86_64(
        "window_autosave",
        WINDOW_AUTOSAVE,
        &["-x", "objective-c", "-framework", "Cocoa"],
    ) else {
        skip!("cannot build x86_64 fixtures");
    };
    let directory =
        std::env::temp_dir().join(format!("rosemary-window-autosave-{}", std::process::id()));
    prefix::layout::create(&directory).unwrap();
    for action in ["save", "restore", "zoom", "restore-zoom"] {
        let output = common::driver_command()
            .env("ROSEMARY_PREFIX", &directory)
            .env("ROSEMARY_PREFIX_HOME", "prefix")
            .env("ROSEMARY_OBJC", "builtin")
            .env("ROSEMARY_LIBC", "builtin")
            .env("ROSEMARY_SERVER", "off")
            .env(
                "ROSEMARY_DEBUG_INPUT",
                if action == "save" {
                    "0:resize 380,240"
                } else {
                    ""
                },
            )
            .env_remove("ROSEMARY_DEBUG_INPUT_FILE")
            .env_remove("ROSEMARY_DEBUG_INPUT_WINDOW")
            .env_remove("ROSEMARY_DESKTOP")
            .args(["run", "--emulated", &guest, action])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{action}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    let plist = prefix::Prefix::at(&directory)
        .drive()
        .join("Users")
        .join(prefix::layout::user_name())
        .join("Library/Preferences/window_autosave.plist");
    let preferences = std::fs::read_to_string(plist).unwrap();
    assert!(preferences.contains("<key>NSWindow Frame Main</key>"));
    std::fs::remove_dir_all(directory).unwrap();
}
