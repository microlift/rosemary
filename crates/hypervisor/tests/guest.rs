#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use common::run_guest;

#[test]
fn a_shared_page_first_written_after_fork_is_visible_to_the_parent() {
    run_guest("shared_anon.c", &[]);
}

#[test]
fn changing_inheritance_to_copy_includes_pages_only_a_child_touched() {
    run_guest("shared_anon.c", &["copy"]);
}
