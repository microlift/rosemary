//! A console as a descriptor. On its own, as a process has only one console.
#![cfg(windows)]

use std::ffi::c_void;
use std::time::{Duration, Instant};

use posix::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Console::*;

fn key(input: *mut c_void, down: bool) {
    let mut record = INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        ..Default::default()
    };
    record.Event.KeyEvent = KEY_EVENT_RECORD {
        bKeyDown: down.into(),
        wRepeatCount: 1,
        wVirtualKeyCode: 0x41,
        wVirtualScanCode: 0,
        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: 0x61 },
        dwControlKeyState: 0,
    };
    let mut written = 0;
    // SAFETY: one record, and a writable count.
    assert_ne!(
        unsafe { WriteConsoleInputW(input, &record, 1, &mut written) },
        0
    );
}

#[test]
fn a_key_let_go_of_does_not_end_a_wait_for_the_next() {
    // SAFETY: a console of this process's own, opened by name.
    let input = unsafe {
        let standard = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        let handles = standard.map(|which| GetStdHandle(which));
        FreeConsole();
        let made = AllocConsole();
        // Which a new console takes the place of.
        for (which, handle) in standard.into_iter().zip(handles) {
            SetStdHandle(which, handle);
        }
        if made == 0 {
            eprintln!("skipped: no console here");
            return;
        }
        let name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: the calls' own arguments.
    unsafe {
        FlushConsoleInputBuffer(input);
        let fd = open(c"/dev/tty".as_ptr(), O_RDWR);
        assert!(fd >= 0);
        key(input, false);
        let handle = input as usize;
        let typist = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            key(handle as *mut c_void, true);
        });
        let mut entry = pollfd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let start = Instant::now();
        assert_eq!(poll(&mut entry, 1, 5000), 1);
        assert!(start.elapsed() < Duration::from_secs(4));
        typist.join().unwrap();
    }
}
