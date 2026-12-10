//! One backend per host, each answering the same set of functions.
//!
//! This is the only place in the crate that branches on the host.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub use freebsd::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod sysctl;

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod ifmedia;
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
pub use ifmedia::link_medium;

#[cfg(target_os = "linux")]
mod procmap;

#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
mod kinfo;

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
mod other;
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
pub use other::*;

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        io::{self, Write},
        os::unix::fs::MetadataExt,
        path::Path,
        process::{self, Command, Stdio},
        thread,
        time::Duration,
    };

    use crate::process::{FileId, InUse, in_use};

    fn file_id(path: &Path) -> FileId {
        let stat = fs::metadata(path)
            .unwrap_or_else(|e| panic!("No metadata for {}: {}", path.display(), e));
        (stat.dev(), stat.ino())
    }

    #[test]
    fn in_use_current_process() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let file_path = root.path().join("hai_from_in_use");
        let _file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)?;

        let cwd = env::current_dir()?;
        env::set_current_dir(root.path())?;
        let InUse {
            directories, open, ..
        } = in_use(process::id() as i32).expect("in_use should succeed on self");

        let cwd_id = file_id(root.path());
        assert!(
            directories.contains(&cwd_id),
            "CWD missing from directories"
        );

        let file_id = file_id(&file_path);
        assert!(open.contains(&file_id));

        env::set_current_dir(&cwd)?;
        Ok(())
    }

    #[test]
    fn in_use_external_process() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let file_path = root.path().join("hai_from_in_use");
        let _file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)?;
        let expected = file_id(&file_path);

        // Spawn a shell process that waits on stdin.
        let mut child = Command::new("sh")
            .args(["-c", "exec 3< \"$1\"; IFS= read -r line", "in_use_ext_proc"])
            .arg(&file_path)
            .stdin(Stdio::piped())
            .spawn()?;

        // Try for at most two seconds in case we need to wait for the shell to launch.
        let mut actual = None;
        for _ in 0..4 {
            if let Some(fds) = in_use(child.id() as i32) {
                actual = Some(fds);
                if actual.as_ref().unwrap().open.contains(&expected) {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(500));
        }

        // Reap child
        child.stdin.take().unwrap().write_all(b"\n")?;
        assert!(child.wait()?.success());

        assert!(actual.unwrap().open.contains(&expected));

        Ok(())
    }
}
