//! Processes, as `std::os::unix::process` has them.

use std::ffi::OsStr;
use std::io::Error;
use std::process::{Command, ExitStatus};

use super::error::from_errno;
use crate::c_int;
use crate::win::errno;

pub trait CommandExt {
    /// Runs this in place of the calling program, and returns only if it cannot.
    fn exec(&mut self) -> Error;
    fn arg0(&mut self, name: impl AsRef<OsStr>) -> &mut Command;
}

impl CommandExt for Command {
    /// The caller's process stays and ends as the new one does; see `crate::execve`.
    fn exec(&mut self) -> Error {
        match self.status() {
            Ok(status) => crate::win::end(status.code().unwrap_or(1) as u32),
            Err(error) => from_errno(errno::from_io(&error)),
        }
    }

    /// Windows gives a program one command line, whose first word `std` writes as the
    /// program's own path.
    fn arg0(&mut self, _: impl AsRef<OsStr>) -> &mut Command {
        self
    }
}

pub trait ExitStatusExt {
    /// The signal that ended the process.
    fn signal(&self) -> Option<c_int>;
}

impl ExitStatusExt for ExitStatus {
    fn signal(&self) -> Option<c_int> {
        crate::win::signal_of(self.code()? as u32)
    }
}

pub fn parent_id() -> u32 {
    (unsafe { crate::getppid() }) as u32
}
