//! WebKit under the built-in Objective-C runtime on macOS, where the guest's
//! web views are the host's.

#![cfg(target_os = "macos")]

mod common;

const SOURCE: &str = include_str!("fixtures/webkit.m");
const FLAGS: &[&str] = &[
    "-x",
    "objective-c",
    "-fobjc-arc",
    "-framework",
    "AppKit",
    "-framework",
    "WebKit",
];

fn passes(mode: &str) {
    let guests = [
        ("--emulated", common::build_x86_64("webkit", SOURCE, FLAGS)),
        (
            "--native",
            common::build_native_with("webkit_native", SOURCE, FLAGS),
        ),
    ];
    for (backend, guest) in guests {
        let Some(guest) = guest else {
            skip!("cannot build fixtures for {backend}")
        };
        let out = common::driver_command()
            .env("ROSEMARY_OBJC", "builtin")
            .args(["run", backend, &guest, mode])
            .output()
            .expect("running the driver");
        assert!(
            out.status.success(),
            "{backend}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_delegate_follows_and_refuses_navigations() {
    passes("navigation");
}

#[test]
fn scripts_return_values_and_errors() {
    passes("script");
}

#[test]
fn pages_post_messages_and_get_replies() {
    passes("messages");
}

#[test]
fn a_guest_object_serves_a_custom_scheme() {
    passes("scheme");
}

#[test]
fn a_delegate_makes_the_view_for_a_new_window() {
    passes("popup");
}

#[test]
fn a_cookie_survives_the_cookie_store() {
    passes("cookies");
}

#[test]
fn a_domain_cookie_reaches_subdomains_but_an_http_only_one_not_their_scripts() {
    passes("session");
}

#[test]
fn a_views_title_can_be_observed() {
    passes("observation");
}

#[test]
fn settings_read_back_as_they_were_set() {
    passes("settings");
}

#[test]
fn a_webkit1_view_runs_script_that_calls_the_guest() {
    passes("legacy");
}
