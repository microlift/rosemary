#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod common;

#[test]
fn a_blocked_pipe_reader_lets_the_writer_run_on_one_vcpu() {
    common::run_guest("blocking_pipe.c", &[]);
}

#[test]
fn opening_a_fifo_lets_the_peer_run_on_one_vcpu() {
    for call in ["open", "openat"] {
        common::run_guest("blocking_fifo.c", &[call]);
    }
}
