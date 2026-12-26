//! What every Unix answers alike.

use std::io;
use std::path::PathBuf;
use std::process::Command;

use crate::fs::Root;

pub fn roots() -> Vec<Root> {
    vec![Root {
        name: String::new(),
        path: PathBuf::from("/"),
    }]
}

pub const CAN_FORK: bool = true;

pub fn start_detached(command: &mut Command) -> io::Result<()> {
    let status = command.status()?;
    match status.success() {
        true => Ok(()),
        false => Err(io::Error::other(status.to_string())),
    }
}

pub fn detach() -> io::Result<()> {
    // SAFETY: neither has a memory-safety precondition in a process of one
    // thread, and the half that ends has nothing to flush.
    unsafe {
        libc::setsid();
        match libc::fork() {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(()),
            _ => libc::_exit(0),
        }
    }
}
