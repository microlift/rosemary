//! Each detached build reports to one menu bar process over a private socket.
//! The connection is also the build's lifetime and its control channel. The UI
//! never needs to signal a PID, or load AppKit in a forked compiler process.

mod menu;

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use server::location;

use super::progress::{Board, BoardView, Phase};

const INTERVAL: Duration = Duration::from_millis(500);
const NORMAL: u8 = b'N';
const STOP: u8 = b'S';
const BACKGROUND: u8 = b'B';
const PRIORITY_FAILED: u8 = b'F';

/// Best effort. Neither the window server nor a responsive reader is required
/// for a build to run.
pub fn start(board: Arc<Board>) {
    let _ = std::thread::Builder::new()
        .name("aot-status".into())
        .spawn(move || {
            // Avoid flashing the menu bar for cache hits and very short builds.
            std::thread::sleep(INTERVAL);
            if let Err(error) = report(&board) {
                eprintln!("rosemary: aot status: {error}");
            }
        });
}

fn report(board: &Board) -> io::Result<()> {
    let directory = location::private_runtime_directory("aot-status")?;
    let mut child = None;
    let stream = connect(&directory, |listener| {
        child = Some(
            Command::new(std::env::current_exe()?)
                .arg("aot-status")
                .env("ROSEMARY_OBJC", "native")
                .stdin(OwnedFd::from(listener))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        Ok(())
    })?;
    let result = track(board, stream);
    if let Some(mut child) = child {
        // Normally the build exits first. Reap a helper that failed to start.
        let _ = child.try_wait();
    }
    result
}

fn track(board: &Board, mut stream: UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(INTERVAL))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut state = BACKGROUND;
    loop {
        let view = board.view();
        if view.phase == Phase::Done {
            return Ok(());
        }
        writeln!(stream, "{}{}", char::from(state), title(&view))?;
        let mut command = [0];
        match stream.read(&mut command) {
            Ok(0) => return Ok(()),
            Ok(_) if command[0] == STOP => {
                board.cancel();
                state = STOP;
            }
            Ok(_) if command[0] == NORMAL && matches!(state, BACKGROUND | PRIORITY_FAILED) => {
                state = match starnix::process::set_background(false) {
                    Ok(()) => NORMAL,
                    Err(_) => PRIORITY_FAILED,
                };
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
}

fn title(view: &BoardView) -> String {
    let program = view.program.replace(char::is_control, " ");
    let progress = match view.phase {
        Phase::Loading => "Loading…".to_owned(),
        Phase::Discovering => match view.images.last() {
            Some(i) if i.entries > 0 => format!("Planning {}/{} entries", i.examined, i.entries),
            _ => "Discovering regions…".to_owned(),
        },
        Phase::Compiling if view.deadline_reached => "Finishing active regions…".to_owned(),
        Phase::Compiling => {
            let done = view.finished().0;
            let total = view.planned().0;
            match (done * 100).checked_div(total) {
                Some(percent) => format!("{percent}% ({done}/{total} regions)"),
                None => "Compiling…".to_owned(),
            }
        }
        Phase::Finishing | Phase::Done => "Finishing…".to_owned(),
    };
    format!("{program} — {progress}")
}

fn gate(directory: &Path) -> io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(location::lock_in(directory))
}

/// Serialize launch with the helper's last accept. Bind and enqueue the first
/// connection before exec so simultaneous builds can join during AppKit startup.
fn connect(
    directory: &Path,
    launch: impl FnOnce(UnixListener) -> io::Result<()>,
) -> io::Result<UnixStream> {
    let lock = gate(directory)?;
    lock.lock()?;
    let socket = location::socket_in(directory);
    match UnixStream::connect(&socket) {
        Ok(stream) => return Ok(stream),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => std::fs::remove_file(&socket)?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(&socket)?;
    let stream = UnixStream::connect(&socket)?;
    launch(listener)?;
    Ok(stream)
}

struct Task {
    stream: UnixStream,
    pending: Vec<u8>,
    title: String,
    state: u8,
}

impl Task {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            pending: Vec::new(),
            title: "Loading…".into(),
            state: BACKGROUND,
        })
    }

    /// One state byte and a single UTF-8 line per update. Keep partial reads
    /// across timer ticks and bound work on the AppKit thread.
    fn refresh(&mut self) -> bool {
        let mut bytes = [0; 4096];
        let read = match self.stream.read(&mut bytes) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(e) => return matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
        };
        for &byte in &bytes[..read] {
            if byte == b'\n' {
                let Some((&state, text)) = self.pending.split_first() else {
                    return false;
                };
                let Ok(title) = std::str::from_utf8(text) else {
                    return false;
                };
                self.state = state;
                self.title = match state {
                    BACKGROUND => title.to_owned(),
                    NORMAL => format!("{title} · Normal priority"),
                    PRIORITY_FAILED => format!("{title} · Priority change failed"),
                    STOP => format!("{title} · Stopping…"),
                    _ => return false,
                };
                self.pending.clear();
            } else if self.pending.len() < bytes.len() {
                self.pending.push(byte);
            } else {
                return false;
            }
        }
        true
    }
}

struct Monitor {
    listener: UnixListener,
    gate: File,
    tasks: Vec<Task>,
}

impl Monitor {
    fn open() -> io::Result<Self> {
        let directory = location::private_runtime_directory("aot-status")?;
        let listener = UnixListener::from(io::stdin().as_fd().try_clone_to_owned()?);
        Self::new(&directory, listener)
    }

    fn new(directory: &Path, listener: UnixListener) -> io::Result<Self> {
        if listener.local_addr()?.as_pathname() != Some(&location::socket_in(directory)) {
            return Err(ErrorKind::InvalidInput.into());
        }
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            gate: gate(directory)?,
            tasks: Vec::new(),
        })
    }

    fn accept(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            if let Ok(task) = Task::new(stream) {
                self.tasks.push(task);
            }
        }
    }

    /// On idle exit keep the gate locked until the process has removed the item.
    fn refresh(&mut self) -> bool {
        self.accept();
        self.tasks.retain_mut(Task::refresh);
        if self.tasks.is_empty() && self.gate.try_lock().is_ok() {
            self.accept();
            if self.tasks.is_empty() {
                if let Ok(addr) = self.listener.local_addr()
                    && let Some(path) = addr.as_pathname()
                {
                    let _ = std::fs::remove_file(path);
                }
                return false;
            }
            let _ = self.gate.unlock();
        }
        true
    }

    fn send(&mut self, command: u8) {
        self.accept();
        for task in &mut self.tasks {
            if task.state != STOP && (command == STOP || task.state != NORMAL) {
                let _ = task.stream.write_all(&[command]);
            }
        }
    }
}

/// The helper runs on its own main thread with the native Objective-C runtime,
/// including when a prefix uses the built-in runtime.
pub fn run() -> ExitCode {
    let Ok(mut monitor) = Monitor::open() else {
        return ExitCode::FAILURE;
    };
    if monitor.refresh() {
        let _ = starnix::process::set_background(false);
        menu::run(monitor);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, OnceLock};

    #[test]
    fn progress_counts_refusals_across_images_and_keeps_one_line() {
        let board = Board::new("/bin/one\ntwo", false);
        let first = board.image("one");
        first.planned(3, 1);
        first.region_finished(true, true);
        let second = board.image("two");
        second.planned(5, 0);
        second.region_finished(false, false);
        board.set_phase(Phase::Compiling, "");
        assert_eq!(title(&board.view()), "one two — 25% (2/8 regions)");
    }

    #[test]
    fn partial_updates_and_disconnects_do_not_block_the_menu() {
        let (mut worker, ui) = UnixStream::pair().unwrap();
        let mut task = Task::new(ui).unwrap();
        worker.write_all(b"Bfirst\nNsec").unwrap();
        assert!(task.refresh());
        assert_eq!(task.title, "first");
        assert!(task.refresh());
        worker.write_all(b"ond\n").unwrap();
        assert!(task.refresh());
        assert_eq!(task.title, "second · Normal priority");
        drop(worker);
        assert!(!task.refresh());
    }

    #[test]
    fn simultaneous_builds_share_one_helper_until_the_last_disconnect() {
        let dir = std::env::temp_dir().join(format!("aot-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let monitor = OnceLock::new();
        let ready = Barrier::new(2);
        let join = || {
            ready.wait();
            connect(&dir, |listener| {
                assert!(monitor.set(Monitor::new(&dir, listener)?).is_ok());
                Ok(())
            })
            .unwrap()
        };
        let (mut first, mut second) = std::thread::scope(|scope| {
            let other = scope.spawn(join);
            (join(), other.join().unwrap())
        });
        let mut monitor = monitor.into_inner().unwrap();
        assert!(monitor.refresh());
        assert_eq!(monitor.tasks.len(), 2);
        for worker in [&first, &second] {
            worker.set_nonblocking(true).unwrap();
        }
        let mut command = [0];
        monitor.send(NORMAL);
        first.read_exact(&mut command).unwrap();
        assert_eq!(command, [NORMAL]);
        second.read_exact(&mut command).unwrap();
        assert_eq!(command, [NORMAL]);
        drop(first);
        assert!(monitor.refresh());
        assert_eq!(monitor.tasks.len(), 1);
        monitor.send(STOP);
        second.read_exact(&mut command).unwrap();
        assert_eq!(command, [STOP]);
        drop(second);
        assert!(!monitor.refresh());
        assert!(!location::socket_in(&dir).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
