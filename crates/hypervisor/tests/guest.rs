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

#[test]
fn a_blocked_signal_uses_the_disposition_at_delivery() {
    run_guest("blocked_signal.c", &[]);
}

#[test]
fn the_first_thread_to_unblock_a_process_signal_takes_it() {
    run_guest("blocked_signal.c", &["worker"]);
}

#[test]
fn a_private_memory_entry_mapping_is_independent() {
    run_guest("private_mapping.c", &["map"]);
}

#[test]
fn a_copied_remap_is_independent_of_the_host_mapping() {
    run_guest("private_mapping.c", &["remap"]);
}

#[test]
fn a_copied_remap_can_replace_its_source() {
    run_guest("private_mapping.c", &["overwrite"]);
}

#[test]
fn exec_of_a_non_executable_mach_o_returns_enoexec() {
    run_guest("exec_format.c", &[]);
}

#[test]
fn waitpid_reports_the_signal_of_an_unhandled_memory_fault() {
    run_guest("fault_status.c", &[]);
}
