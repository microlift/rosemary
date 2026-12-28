//! `rosemary server`, and joining a guest to its prefix's server.
//!
//! The server is this same binary run as `rosemary server`. A guest's first
//! question starts one if none is listening (see `server::client`), so nobody
//! has to start it by hand; the subcommand exists for that launch, and for a
//! person who wants to run one in the foreground or stop one.

use libc::os::ffi::OsStrExt;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// Whether guests use a process server, from `ROSEMARY_SERVER`.
fn enabled() -> bool {
    !matches!(
        std::env::var("ROSEMARY_SERVER").as_deref(),
        Ok("off" | "0" | "false")
    )
}

/// The server directory for the prefix this process runs in, which is where
/// the prefix's other rendezvous points live too.
pub(crate) fn directory() -> PathBuf {
    let prefix = prefix::ns::current().map(|prefix| prefix.directory());
    server::location::directory_for(prefix)
}

/// Run this binary with `args`, as a subcommand that daemonizes itself.
pub(crate) fn launch_detached(args: &[&OsStr]) -> std::io::Result<()> {
    let exe = darwin::exe::current()?;
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    starnix::process::start_detached(&mut command)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{} launch: {e}", args[0].display())))
}

/// Start a detached server for `directory`.
fn launch(directory: &Path) -> std::io::Result<()> {
    launch_detached(&[
        "server".as_ref(),
        "--directory".as_ref(),
        directory.as_os_str(),
    ])
}

/// Point this process at its prefix's server, unless guests are kept apart.
/// Idempotent.
pub fn configure() {
    if enabled() {
        server::client::configure(server::client::Config {
            directory: directory(),
            launch: Some(launch),
        });
    }
}

/// Point this process at its prefix's server and check in as the guest at
/// `guest`, before the program's first instruction. Without a server the
/// check-in still settles who the guest is, from its image alone.
pub fn join(guest: &str, argv: &[OsString]) {
    configure();
    let argv = argv
        .iter()
        .map(|arg| arg.as_encoded_bytes().to_vec())
        .collect();
    darwin::process::check_in(guest, argv);
}

/// Where launchd lives in a prefix.
const LAUNCHD: &str = "/sbin/launchd";

/// The control socket MiniDarwin's launchd listens on once its jobs are
/// loaded, which is when the prefix has finished booting.
const LAUNCHD_SOCKET: &str = "/private/var/run/minidarwin-launchd/control.sock";

/// Whether a prefix boots its launchd, from `ROSEMARY_LAUNCHD`.
fn launchd_enabled() -> bool {
    !matches!(
        std::env::var("ROSEMARY_LAUNCHD").as_deref(),
        Ok("off" | "0" | "false")
    )
}

/// The prefix's launchd, for a server serving that prefix's `directory`.
///
/// `None` outside a prefix - the host's own `/sbin/launchd` is not this
/// runtime's to start - and for a prefix whose base has none.
fn init_for(directory: &Path) -> Option<server::daemon::Init> {
    // launchd forks to start each of its jobs.
    if !starnix::process::CAN_FORK || !launchd_enabled() {
        return None;
    }
    let prefix = prefix::ns::current()?;
    if server::location::directory_for(Some(prefix.directory())) != directory {
        return None;
    }
    if !prefix::ns::host_path(LAUNCHD).is_file() {
        return None;
    }
    Some(server::daemon::Init {
        program: darwin::exe::current().ok()?,
        args: vec!["run".into(), LAUNCHD.into()],
        current_dir: prefix::ns::host_path("/"),
        console: Some(prefix.console()),
        ready: Some(launchd_socket()),
    })
}

/// The host address launchd's control socket answers at: the short alias its
/// `bind` went through when a deep prefix (a Flatpak's `~/.var/app/...`)
/// pushes the file's own path past `sun_path`, which no `connect` can use.
fn launchd_socket() -> PathBuf {
    darwin::sockpath::to_host(LAUNCHD_SOCKET.as_bytes())
        .ok()
        .and_then(|host| {
            let path = std::ffi::CStr::from_bytes_until_nul(&host.bytes).ok()?;
            Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
        })
        .unwrap_or_else(|| prefix::ns::host_path(LAUNCHD_SOCKET))
}

/// How long a server outlives its last guest, from `ROSEMARY_SERVER_LINGER`.
fn linger() -> Duration {
    std::env::var("ROSEMARY_SERVER_LINGER")
        .ok()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map_or(server::daemon::DEFAULT_LINGER, Duration::from_secs_f64)
}

/// Leave the caller's session, and the directory it was in.
pub(crate) fn detach() {
    // A daemon that could not is still the one that was asked for.
    let _ = starnix::process::detach();
    let _ = std::env::set_current_dir("/");
}

/// `rosemary server [--directory DIR] [--foreground] [--stop]`.
pub fn command(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut directory_arg = None;
    let mut foreground = false;
    let mut stop = false;
    while let Some(arg) = args.next() {
        match arg.to_str().unwrap_or_default() {
            "--directory" => directory_arg = args.next().map(PathBuf::from),
            "--foreground" => foreground = true,
            "--stop" => stop = true,
            other => {
                eprintln!("rosemary server: unknown argument {other:?}");
                eprintln!("usage: rosemary server [--directory DIR] [--foreground] [--stop]");
                return ExitCode::FAILURE;
            }
        }
    }
    let directory = directory_arg.unwrap_or_else(|| {
        crate::prefix_cli::settle_prefix();
        directory()
    });
    if stop {
        return match server::daemon::stop(&server::location::socket_in(&directory)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rosemary server: no server at {}: {e}", directory.display());
                ExitCode::FAILURE
            }
        };
    }
    if !foreground {
        detach();
    }
    let options = server::daemon::Options {
        init: init_for(&directory),
        directory,
        linger: linger(),
    };
    if let Err(e) = starnix::process::set_name(c"Rosemary Server") {
        eprintln!("could not set the process server name: {e}");
    }
    match server::daemon::run(&options) {
        Ok(server::daemon::Outcome::Finished) => ExitCode::SUCCESS,
        // Somebody else won the race to start one, which is what was wanted.
        Ok(server::daemon::Outcome::AlreadyRunning) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rosemary server: {e}");
            ExitCode::FAILURE
        }
    }
}
