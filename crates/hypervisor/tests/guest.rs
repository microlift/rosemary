#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

use common::{run_guest, run_guest_on_vcpus};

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

#[test]
fn a_page_stops_changing_once_mprotect_returns() {
    run_guest_on_vcpus("tlb_shootdown.c", &[], 8);
}

#[test]
fn a_page_stops_changing_once_mprotect_returns_with_too_few_vcpus() {
    run_guest_on_vcpus("tlb_shootdown.c", &[], 3);
}

#[test]
fn threads_receiving_out_of_line_memory_at_once_get_separate_regions() {
    run_guest_on_vcpus("ool_receive.c", &[], 5);
}

#[test]
fn task_dyld_info_names_the_guests_own_dyld() {
    run_guest("dyld_state.c", &["images"]);
}

#[test]
fn dyld_may_expand_rpath_in_an_unrestricted_program() {
    run_guest("dyld_state.c", &["policy"]);
}

#[test]
fn dof_registrations_get_generations_that_fork_copies_and_exec_drops() {
    run_guest("dtrace_helper.c", &[]);
}

#[test]
fn a_kernel_control_name_resolves_to_its_id() {
    run_guest("kern_control.c", &[]);
}

#[test]
fn reallocate_grows_in_place_with_the_first_mappings_attributes() {
    run_guest("reallocate.c", &["in-place"]);
}

#[test]
fn reallocate_moves_pages_with_their_protection() {
    run_guest("reallocate.c", &["move"]);
}

#[test]
fn reallocate_to_a_fixed_address_obeys_overwrite_and_the_mask() {
    run_guest("reallocate.c", &["fixed"]);
}

#[test]
fn reallocate_refuses_what_xnu_refuses() {
    run_guest("reallocate.c", &["errors"]);
}

#[test]
fn reallocate_leaves_a_forked_childs_copy_of_moved_pages_alone() {
    run_guest("reallocate.c", &["fork"]);
}

#[test]
fn realloc_of_a_huge_allocation_keeps_its_contents() {
    run_guest("reallocate.c", &["malloc"]);
}

#[test]
fn a_reclaim_flush_deallocates_or_frees_entries_and_keeps_cancelled_ones() {
    run_guest("reclaim_ring.c", &["flush"]);
}

#[test]
fn a_reclaim_resize_reclaims_every_entry_within_the_reservation() {
    run_guest("reclaim_ring.c", &["resize"]);
}

#[test]
fn fork_copies_the_reclaim_ring() {
    run_guest("reclaim_ring.c", &["fork"]);
}

#[test]
fn exec_drops_the_reclaim_ring() {
    run_guest("reclaim_ring.c", &["exec"]);
}

#[test]
fn a_forked_child_can_name_its_threads() {
    run_guest("thread_name.c", &[]);
}
