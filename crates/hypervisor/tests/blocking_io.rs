#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::ffi::{CStr, OsStr};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let mut template = std::env::temp_dir()
            .join("rosemary-hv-blocking-io-XXXXXX")
            .into_os_string()
            .into_vec();
        template.push(0);
        // SAFETY: the writable, NUL-terminated template lives through the call.
        let path = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        assert!(!path.is_null(), "create temporary fixture directory");
        // SAFETY: a successful mkdtemp returns the NUL-terminated template.
        let path = unsafe { CStr::from_ptr(path) };
        Self(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_blocked_pipe_reader_lets_the_writer_run_on_one_vcpu() {
    let dir = TestDir::new();
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let guest = dir.0.join("blocking-pipe");
    let build = Command::new("cc")
        .args(["-arch", "arm64", "-o"])
        .arg(&guest)
        .arg(crate_dir.join("tests/fixtures/blocking_pipe.c"))
        .output()
        .expect("compile pipe fixture");
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let companion = dir.0.join("rosemary-hv");
    fs::copy(env!("CARGO_BIN_EXE_rosemary-hv"), &companion).expect("copy companion for signing");
    let sign = Command::new("codesign")
        .args(["--force", "--sign", "-", "--entitlements"])
        .arg(crate_dir.join("hypervisor.entitlements"))
        .arg(&companion)
        .output()
        .expect("sign companion");
    assert!(
        sign.status.success(),
        "{}",
        String::from_utf8_lossy(&sign.stderr)
    );

    let mut child = Command::new(companion)
        .arg(guest)
        .env("ROSEMARY_HV_VCPUS", "1")
        .spawn()
        .expect("start pipe fixture");
    let timeout = Duration::from_secs(10);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("check pipe fixture") {
            assert!(status.success(), "pipe fixture exited with {status}");
            break;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out pipe fixture");
            child.wait().expect("reap timed-out pipe fixture");
            panic!("pipe fixture timed out after {timeout:?} with one vCPU");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
