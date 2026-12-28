//! Handles and sockets that `std` opened, as descriptors.
//!
//! A handle can be lent, and stays `std`'s. A socket can only be given: a socket of this
//! layer's never blocks in Winsock, which one that `std` still reads has to.

use std::sync::Arc;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Networking::WinSock::SOCKET;

use super::errno::Res;
use super::fd::{Description, install};
use super::file::File;
use super::socket::Socket;
use super::*;

/// Lent descriptors stay clear of the low numbers, which a program gets to count on.
const FIRST: c_int = 1024;

/// Puts `description` where `fd` is, or somewhere new.
fn renew(description: Arc<Description>, fd: Option<c_int>) -> Option<c_int> {
    match fd {
        Some(fd) => super::fd::replace(fd, description).ok(),
        None => install(description, true, FIRST).ok(),
    }
}

pub(crate) fn file(handle: HANDLE, fd: Option<c_int>) -> Option<c_int> {
    renew(
        Description::new(File::new(handle, false, false), O_RDWR),
        fd,
    )
}

fn pipe(handle: HANDLE, writable: bool, fd: Option<c_int>) -> Option<c_int> {
    // A second handle, since the pipe's own object closes what it has.
    let handle = super::process::duplicate(handle, false).ok()?;
    renew(super::pipe::adopt(handle, writable, 0), fd)
}

pub(crate) fn reader(handle: HANDLE, fd: Option<c_int>) -> Option<c_int> {
    pipe(handle, false, fd)
}

pub(crate) fn writer(handle: HANDLE, fd: Option<c_int>) -> Option<c_int> {
    pipe(handle, true, fd)
}

fn give(description: Res<Arc<Description>>) -> c_int {
    super::errno::returning(description.and_then(|d| install(d, true, 0)), -1)
}

pub(crate) fn give_file(handle: HANDLE) -> c_int {
    give(Ok(Description::new(File::new(handle, true, false), O_RDWR)))
}

pub(crate) fn give_socket(raw: SOCKET) -> c_int {
    let socket = Socket::inherited(raw as HANDLE).ok_or(ENOTSOCK);
    give(socket.map(|socket| Description::new(socket, O_RDWR)))
}

/// A handle of the caller's own to what `fd` names.
pub(crate) fn duplicate(fd: c_int) -> Res<HANDLE> {
    let description = super::fd::get(fd)?;
    super::process::duplicate(description.object.handle().ok_or(EINVAL)?, false)
}
