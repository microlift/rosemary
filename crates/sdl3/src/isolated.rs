//! Running one test alone in a fresh process.
//!
//! SDL makes the first thread that uses video its owner, and keeps window and
//! joystick state process-wide, so a test that drives it cannot share its
//! process with libtest's other threads.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::desktop::{self, Config, Extent, host};

const CHILD: &str = "ROSEMARY_ISOLATED_TEST";
const HOST: &str = "ROSEMARY_DESKTOP_TEST_HOST";

fn test_command() -> std::io::Result<std::process::Command> {
    let current = std::thread::current();
    let name = current.name().expect("a test on its libtest thread");
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", name, "--test-threads=1"])
        .env(CHILD, "1");
    Ok(command)
}

/// Whether the calling test should run its body in this process.
///
/// Outside the child, this runs the calling test again in a child process,
/// asserts that it passed there, and answers false. The test is named by its
/// libtest thread, so that renaming it or its module cannot leave the child
/// running nothing.
pub fn run_here() -> bool {
    run_here_with_env(&[])
}

/// As [`run_here`], on SDL's dummy video backend: for a test of clipboard
/// contents, which it keeps local to the subprocess, or one that must have a
/// window, which Cocoa makes only on the main thread and libtest is not on it.
pub fn run_here_with_dummy_video() -> bool {
    run_here_with_env(&[("SDL_VIDEO_DRIVER", "dummy")])
}

/// As [`run_here_with_dummy_video`], with every window made on a virtual
/// desktop of `extent`, which is a value of `ROSEMARY_DESKTOP`.
pub fn run_here_on_dummy_desktop(extent: &str) -> bool {
    run_here_on_dummy_desktop_with(extent, launch_desktop)
}

pub(crate) fn desktop_directory() -> PathBuf {
    let guest =
        std::env::var(HOST).map_or_else(|_| std::process::id(), |id| id.parse::<u32>().unwrap());
    std::env::temp_dir().join(format!("rosemary-desktop-test-{guest}"))
}

// Rerun the same test as the host so this works in any crate's test binary.
pub(crate) fn launch_desktop(directory: &Path, extent: Extent) -> std::io::Result<()> {
    assert_eq!(directory, desktop_directory());
    test_command()?
        .env(HOST, std::process::id().to_string())
        .env(desktop::ENV, extent.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
}

pub(crate) fn run_here_on_dummy_desktop_with(extent: &str, launch: desktop::Launcher) -> bool {
    if !run_here_with_env(&[("SDL_VIDEO_DRIVER", "dummy"), (desktop::ENV, extent)]) {
        return false;
    }
    let directory = desktop_directory();
    if std::env::var_os(HOST).is_some() {
        host::run(&host::Options {
            directory: directory.clone(),
            extent: extent.parse().expect("a valid desktop extent"),
            linger: Duration::from_millis(200),
        })
        .expect("a desktop");
        let _ = std::fs::remove_dir_all(directory);
        return false;
    }
    desktop::configure(Config {
        directory,
        launch: Some(launch),
    });
    true
}

/// As [`run_here`], with `vars` set in the child: for a test that needs a
/// process-wide mode chosen before anything in the process starts.
pub fn run_here_with_env(vars: &[(&str, &str)]) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = test_command()
        .expect("the test binary")
        .envs(vars.iter().copied())
        .output()
        .expect("start the test in its own process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "{} failed in its own process: stdout={stdout} stderr={}",
        std::thread::current().name().unwrap(),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}
