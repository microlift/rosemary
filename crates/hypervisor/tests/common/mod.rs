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
            .join("rosemary-hv-test-XXXXXX")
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

pub fn run_guest(fixture: &str, args: &[&str]) {
    run_guest_on_vcpus(fixture, args, 1);
}

/// Run `fixture` with at most `vcpus` vCPUs, so that more than one guest
/// thread can be in the companion at once.
pub fn run_guest_on_vcpus(fixture: &str, args: &[&str], vcpus: usize) {
    let dir = TestDir::new();
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let guest = dir.0.join("guest");
    let build = Command::new("cc")
        .args(["-arch", "arm64", "-O1", "-o"])
        .arg(&guest)
        .arg(crate_dir.join("tests/fixtures").join(fixture))
        .output()
        .expect("compile guest fixture");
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

    let stderr = dir.0.join("stderr");
    let mut child = Command::new(companion)
        .current_dir(&dir.0)
        .stderr(fs::File::create(&stderr).expect("capture guest diagnostics"))
        .arg(guest)
        .args(args)
        .env("ROSEMARY_HV_VCPUS", vcpus.to_string())
        .spawn()
        .expect("start guest fixture");
    // Only to end a guest that hangs: a loaded machine takes seconds over these.
    let timeout = Duration::from_secs(60);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("check guest fixture") {
            assert!(
                status.success(),
                "guest fixture exited with {status}\n{}",
                fs::read_to_string(&stderr).unwrap_or_default()
            );
            break;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out guest fixture");
            child.wait().expect("reap timed-out guest fixture");
            panic!(
                "guest fixture timed out after {timeout:?} with {vcpus} vCPUs\n{}",
                fs::read_to_string(&stderr).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
