//! What the Windows half promises its callers: Linux's behavior.
#![cfg(windows)]

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use posix::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use posix::*;

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

fn scratch(name: &str) -> CString {
    // Process ids come round again, and an earlier run may have left its files.
    static RUN: std::sync::LazyLock<u128> = std::sync::LazyLock::new(|| {
        let now = std::time::SystemTime::now();
        now.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    });
    let directory = std::env::temp_dir().join(format!("posix-{}-{}", std::process::id(), *RUN));
    std::fs::create_dir_all(&directory).unwrap();
    CString::new(directory.join(name).to_str().unwrap()).unwrap()
}

fn pipe_pair() -> [OwnedFd; 2] {
    let mut fds = [0; 2];
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
}

fn ready(fd: c_int, events: c_short, timeout: c_int) -> c_short {
    let mut entry = pollfd {
        fd,
        events,
        revents: 0,
    };
    unsafe { poll(&mut entry, 1, timeout) };
    entry.revents
}

fn put(fd: c_int, data: &[u8]) -> isize {
    unsafe { write(fd, data.as_ptr().cast(), data.len()) }
}

fn take(fd: c_int, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    let n = unsafe { read(fd, out.as_mut_ptr().cast(), len) };
    out.truncate(usize::try_from(n).expect("a read that works"));
    out
}

#[test]
fn a_file_keeps_its_contents_position_and_identity() {
    let path = scratch("file");
    unsafe {
        let fd = open(path.as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o644);
        assert!(fd >= 0, "{}", errno());
        assert_eq!(put(fd, b"hello world"), 11);
        assert_eq!(lseek(fd, 6, SEEK_SET), 6);
        assert_eq!(take(fd, 32), b"world");
        let mut at = [0u8; 5];
        assert_eq!(pread(fd, at.as_mut_ptr().cast(), 5, 0), 5);
        assert_eq!(&at, b"hello");
        assert_eq!(lseek(fd, 0, SEEK_CUR), 11);

        let mut one: stat = std::mem::zeroed();
        let mut two: stat = std::mem::zeroed();
        assert_eq!(fstat(fd, &mut one), 0);
        assert_eq!(posix::stat(path.as_ptr(), &mut two), 0);
        assert_eq!((one.st_dev, one.st_ino), (two.st_dev, two.st_ino));
        assert_eq!(one.st_size, 11);
        assert_eq!(one.st_mode & S_IFMT, S_IFREG);

        // An open file can be removed, and another made in its place.
        assert_eq!(unlink(path.as_ptr()), 0);
        assert_eq!(access(path.as_ptr(), F_OK), -1);
        assert_eq!(errno(), ENOENT);
        assert_eq!(pread(fd, at.as_mut_ptr().cast(), 5, 6), 5);
        assert_eq!(&at, b"world");
        let again = open(path.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o644);
        assert!(again >= 0, "{}", errno());
        close(again);
        close(fd);
        // Not `fd` again, which may be another test's by now.
        const NEVER_OPEN: c_int = 60_000;
        assert_eq!(close(NEVER_OPEN), -1);
        assert_eq!(errno(), EBADF);
    }
}

#[test]
fn a_rename_replaces_an_open_file() {
    let (from, to) = (scratch("from"), scratch("to"));
    std::fs::write(from.to_str().unwrap(), "new").unwrap();
    std::fs::write(to.to_str().unwrap(), "old").unwrap();
    unsafe {
        let fd = open(to.as_ptr(), O_RDONLY);
        assert_eq!(rename(from.as_ptr(), to.as_ptr()), 0, "{}", errno());
        assert_eq!(take(fd, 8), b"old");
        close(fd);
    }
    assert_eq!(std::fs::read(to.to_str().unwrap()).unwrap(), b"new");
}

#[test]
fn a_directory_lists_what_is_in_it() {
    let path = scratch("directory");
    unsafe {
        assert_eq!(mkdir(path.as_ptr(), 0o755), 0);
        assert_eq!(mkdir(path.as_ptr(), 0o755), -1);
        assert_eq!(errno(), EEXIST);
        std::fs::write(format!("{}/a", path.to_str().unwrap()), "").unwrap();
        let link = CString::new(format!("{}/l", path.to_str().unwrap())).unwrap();
        assert_eq!(symlink(c"a".as_ptr(), link.as_ptr()), 0, "{}", errno());
        let directory = opendir(path.as_ptr());
        assert!(!directory.is_null());
        let mut names = Vec::new();
        while let Some(entry) = readdir(directory).as_ref() {
            let name = CStr::from_ptr(entry.d_name.as_ptr()).to_str().unwrap();
            names.push((name.to_owned(), entry.d_type));
        }
        closedir(directory);
        names.sort();
        assert_eq!(
            names,
            [
                (".".into(), DT_DIR),
                ("..".into(), DT_DIR),
                ("a".into(), DT_REG),
                ("l".into(), DT_LNK)
            ]
        );
        let mut target = [0 as c_char; 16];
        assert_eq!(readlink(link.as_ptr(), target.as_mut_ptr(), 16), 1);
        assert_eq!(target[0] as u8, b'a');
        assert_eq!(rmdir(path.as_ptr()), -1);
        assert_eq!(errno(), ENOTEMPTY);
    }
}

#[test]
fn a_pipe_is_polled_and_ends_when_its_writer_closes() {
    let [reader, writer] = pipe_pair();
    let read_fd = reader.as_raw_fd();
    assert_eq!(ready(read_fd, POLLIN, 0), 0);
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        put(writer.as_raw_fd(), b"x");
        writer
    });
    let start = Instant::now();
    assert_eq!(ready(read_fd, POLLIN, 5000), POLLIN);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(take(read_fd, 8), b"x");
    drop(thread.join().unwrap());
    assert_eq!(ready(read_fd, POLLIN, 1000) & POLLHUP, POLLHUP);
    assert_eq!(take(read_fd, 8), b"");
}

#[test]
fn a_full_pipe_blocks_or_refuses_its_writer() {
    let [reader, writer] = pipe_pair();
    let (r, w) = (reader.as_raw_fd(), writer.as_raw_fd());
    unsafe {
        assert_eq!(fcntl(w, F_SETFL, O_NONBLOCK), 0);
        let chunk = [7u8; 4096];
        let mut total = 0;
        while put(w, &chunk) > 0 {
            total += 4096;
            assert!(total < 1 << 24);
        }
        assert_eq!(errno(), EAGAIN);
        fcntl(w, F_SETFL, 0);
        let thread = std::thread::spawn(move || put(w, &chunk));
        let mut seen = 0;
        while seen < total + 4096 {
            seen += take(r, 65536).len();
        }
        assert_eq!(thread.join().unwrap(), 4096);
    }
}

#[test]
fn an_event_and_a_timer_are_descriptors() {
    unsafe {
        let event = eventfd(0, EFD_NONBLOCK);
        assert_eq!(ready(event, POLLIN, 0), 0);
        put(event, &3u64.to_ne_bytes());
        put(event, &4u64.to_ne_bytes());
        assert_eq!(ready(event, POLLIN, 0), POLLIN);
        assert_eq!(take(event, 8), 7u64.to_ne_bytes());
        assert_eq!(read(event, [0u8; 8].as_mut_ptr().cast(), 8), -1);
        assert_eq!(errno(), EAGAIN);

        let timer = timerfd_create(CLOCK_MONOTONIC, 0);
        let when = itimerspec {
            it_interval: timespec::default(),
            it_value: timespec {
                tv_sec: 0,
                tv_nsec: 40_000_000,
            },
        };
        let start = Instant::now();
        assert_eq!(timerfd_settime(timer, 0, &when, std::ptr::null_mut()), 0);
        assert_eq!(ready(timer, POLLIN, 5000), POLLIN);
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(40) && took < Duration::from_secs(1),
            "{took:?}"
        );
        assert_eq!(take(timer, 8), 1u64.to_ne_bytes());
        close(event);
        close(timer);
    }
}

/// Sends `fd` from one local socket to the other, with a byte, and gives the copy.
fn pass(from: c_int, to: c_int, fd: c_int) -> c_int {
    unsafe {
        let mut data = *b"!";
        let mut vector = iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut control = [0u64; 8];
        let mut message: msghdr = std::mem::zeroed();
        message.msg_iov = &mut vector;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = CMSG_SPACE(4) as usize;
        let header = CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = SOL_SOCKET;
        (*header).cmsg_type = SCM_RIGHTS;
        (*header).cmsg_len = CMSG_LEN(4) as usize;
        CMSG_DATA(header).cast::<c_int>().write_unaligned(fd);
        assert_eq!(sendmsg(from, &message, 0), 1);

        data = *b"?";
        control = [0; 8];
        message.msg_controllen = size_of_val(&control);
        assert_eq!(recvmsg(to, &mut message, 0), 1);
        assert_eq!(&data, b"!");
        let header = CMSG_FIRSTHDR(&message);
        CMSG_DATA(header).cast::<c_int>().read_unaligned()
    }
}

#[test]
fn a_local_socket_carries_bytes_and_descriptors() {
    let mut fds = [0; 2];
    let [reader, writer] = pipe_pair();
    unsafe {
        assert_eq!(socketpair(AF_UNIX, SOCK_STREAM, 0, fds.as_mut_ptr()), 0);
        let passed = pass(fds[0], fds[1], writer.as_raw_fd());
        assert_ne!(passed, writer.as_raw_fd());
        put(passed, b"through");
        assert_eq!(take(reader.as_raw_fd(), 16), b"through");
        close(passed);
        close(fds[0]);
        assert_eq!(take(fds[1], 4), b"");
        close(fds[1]);
    }
}

fn unix_address(path: &CStr) -> sockaddr_un {
    let mut address: sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = AF_UNIX as sa_family_t;
    for (to, &from) in address.sun_path.iter_mut().zip(path.to_bytes()) {
        *to = from as c_char;
    }
    address
}

#[test]
fn a_named_datagram_socket_keeps_boundaries_and_refuses_when_gone() {
    const SIZE: socklen_t = size_of::<sockaddr_un>() as socklen_t;
    let path = scratch("datagram");
    let address = unix_address(&path);
    let address = (&raw const address).cast::<sockaddr>();
    let [reader, writer] = pipe_pair();
    unsafe {
        let new = || socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
        let (receiver, sender) = (new(), new());
        assert_eq!(connect(sender, address, SIZE), -1);
        assert_eq!(*__errno_location(), ENOENT);
        assert_eq!(bind(receiver, address, SIZE), 0);
        assert_eq!(connect(sender, address, SIZE), 0);
        for text in [&b"one"[..], b"", b"three"] {
            let sent = send(sender, text.as_ptr().cast(), text.len(), 0);
            assert_eq!(sent, text.len() as ssize_t);
        }
        assert_eq!(ready(receiver, POLLIN, 0), POLLIN);
        assert_eq!(take(receiver, 16), b"one");
        assert_eq!(take(receiver, 16), b"");
        assert_eq!(take(receiver, 2), b"th");
        assert_eq!(ready(receiver, POLLIN, 0), 0);

        let passed = pass(sender, receiver, writer.as_raw_fd());
        put(passed, b"through");
        assert_eq!(take(reader.as_raw_fd(), 16), b"through");
        close(passed);

        // What does not fit is refused, not lost, and then has room again.
        let mut sent = 0;
        while send(sender, [0u8; 8192].as_ptr().cast(), 8192, 0) == 8192 {
            sent += 1;
        }
        assert_eq!(*__errno_location(), EAGAIN);
        for _ in 0..sent {
            assert_eq!(take(receiver, 9000).len(), 8192);
        }
        assert_eq!(send(sender, b"x".as_ptr().cast(), 1, 0), 1);

        close(receiver);
        assert_eq!(send(sender, b"x".as_ptr().cast(), 1, 0), -1);
        assert_eq!(*__errno_location(), ECONNREFUSED);
        let late = new();
        assert_eq!(connect(late, address, SIZE), -1);
        assert_eq!(*__errno_location(), ECONNREFUSED);
        close(late);
        close(sender);
        unlink(path.as_ptr());
    }
}

#[test]
fn a_named_socket_knows_its_client() {
    use posix::os::net::{UnixListener, UnixStream};
    use std::io::{Read, Write};
    let path = scratch("socket");
    let listener = UnixListener::bind(path.to_str().unwrap()).unwrap();
    let mut entry: stat = unsafe { std::mem::zeroed() };
    unsafe { posix::stat(path.as_ptr(), &mut entry) };
    assert_eq!(entry.st_mode & S_IFMT, S_IFSOCK);
    assert_eq!(ready(listener.as_raw_fd(), POLLIN, 0), 0);
    let name = path.clone();
    let thread = std::thread::spawn(move || {
        let mut client = UnixStream::connect(name.to_str().unwrap()).unwrap();
        client.write_all(b"ping").unwrap();
        let mut answer = [0; 4];
        client.read_exact(&mut answer).unwrap();
        answer
    });
    assert_eq!(ready(listener.as_raw_fd(), POLLIN, 5000), POLLIN);
    let (mut server, _) = listener.accept().unwrap();
    let mut question = [0; 4];
    server.read_exact(&mut question).unwrap();
    assert_eq!(&question, b"ping");
    let mut peer = ucred::default();
    let mut len = size_of::<ucred>() as socklen_t;
    let found = unsafe {
        getsockopt(
            server.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut len,
        )
    };
    assert_eq!(
        (found, peer.pid, peer.uid),
        (0, unsafe { getpid() }, unsafe { getuid() })
    );
    server.write_all(b"pong").unwrap();
    assert_eq!(&thread.join().unwrap(), b"pong");
    drop(listener);
    let refused = UnixStream::connect(path.to_str().unwrap()).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[test]
fn a_silent_stranger_does_not_hold_up_a_named_socket() {
    use posix::os::net::{UnixListener, UnixStream};
    use std::io::{Read, Write};
    let path = scratch("strangers");
    let listener = UnixListener::bind(path.to_str().unwrap()).unwrap();
    let card = std::fs::read_to_string(path.to_str().unwrap()).unwrap();
    let port: u16 = card.split(' ').nth(1).unwrap().parse().unwrap();
    let strangers = [0; 3].map(|_| std::net::TcpStream::connect(("127.0.0.1", port)).unwrap());
    let start = Instant::now();
    assert_eq!(ready(listener.as_raw_fd(), POLLIN, 50), 0);
    listener.set_nonblocking(true).unwrap();
    let nobody = listener.accept().map(drop).unwrap_err();
    assert_eq!(nobody.kind(), std::io::ErrorKind::WouldBlock);
    listener.set_nonblocking(false).unwrap();
    let name = path.clone();
    let client = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let mut client = UnixStream::connect(name.to_str().unwrap()).unwrap();
        client.write_all(b"ping").unwrap();
        client
    });
    let (mut server, _) = listener.accept().unwrap();
    let mut question = [0; 4];
    server.read_exact(&mut question).unwrap();
    assert_eq!(&question, b"ping");
    assert!(start.elapsed() < Duration::from_secs(2));
    drop((client.join().unwrap(), strangers));
}

#[test]
fn polling_a_pipe_for_room_sends_its_reader_nothing() {
    use std::io::Read;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreatePipe(
            read: *mut *mut c_void,
            write: *mut *mut c_void,
            security: *const c_void,
            size: u32,
        ) -> i32;
    }
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    let (mut reader, writer) = unsafe {
        assert_ne!(CreatePipe(&mut read, &mut write, std::ptr::null(), 0), 0);
        (
            std::fs::File::from(OwnedHandle::from_raw_handle(read)),
            std::process::ChildStdin::from(OwnedHandle::from_raw_handle(write)),
        )
    };
    let fd = writer.as_raw_fd();
    let thread = std::thread::spawn(move || {
        let mut out = [0; 4];
        // As a program that is not of this layer reads, once.
        let read = reader.read(&mut out).unwrap();
        (reader, out[..read].to_vec())
    });
    std::thread::sleep(Duration::from_millis(50));
    for _ in 0..3 {
        assert_eq!(ready(fd, POLLOUT, 0), POLLOUT);
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(put(fd, b"data"), 4);
    let (reader, got) = thread.join().unwrap();
    assert_eq!(got, b"data");
    drop(reader);
    assert_eq!(ready(fd, POLLOUT, 0) & POLLERR, POLLERR);
}

#[test]
fn a_tcp_connection_is_made_without_blocking() {
    unsafe {
        let listener = socket(AF_INET, SOCK_STREAM, 0);
        let mut address: sockaddr_in = std::mem::zeroed();
        address.sin_family = AF_INET as sa_family_t;
        address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        let mut len = size_of::<sockaddr_in>() as socklen_t;
        assert_eq!(bind(listener, (&raw const address).cast(), len), 0);
        assert_eq!(listen(listener, 4), 0);
        assert_eq!(
            getsockname(listener, (&raw mut address).cast(), &mut len),
            0
        );
        assert_ne!(address.sin_port, 0);

        let client = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
        let status = connect(client, (&raw const address).cast(), len);
        assert!(status == 0 || errno() == EINPROGRESS, "{}", errno());
        assert_eq!(ready(client, POLLOUT, 5000), POLLOUT);
        let server = accept(listener, std::ptr::null_mut(), std::ptr::null_mut());
        assert!(server >= 0);
        assert_eq!(put(client, b"data"), 4);
        assert_eq!(take(server, 16), b"data");
        assert_eq!(ready(server, POLLIN, 0), 0);
        close(client);
        assert_eq!(ready(server, POLLIN, 5000) & POLLIN, POLLIN);
        assert_eq!(take(server, 16), b"");
        close(server);
        close(listener);
    }
}

#[test]
fn a_mapping_is_made_split_protected_and_shared() {
    unsafe {
        let len = 16 * 4096;
        let at = mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(at, MAP_FAILED, "{}", errno());
        at.cast::<u8>().add(5 * 4096).write(9);
        // A page out of the middle goes and comes back, and its neighbours stay.
        assert_eq!(munmap(at.add(4096), 4096), 0);
        let again = mmap(
            at.add(4096),
            4096,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        );
        assert_eq!(again, at.add(4096), "{}", errno());
        assert_eq!(at.cast::<u8>().add(5 * 4096).read(), 9);
        assert_eq!(mprotect(at, len, PROT_READ), 0);
        assert_eq!(munmap(at, len), 0);

        let fd = memfd_create(c"shared".as_ptr(), 0);
        assert_eq!(ftruncate(fd, 1 << 16), 0);
        let view = || {
            let view = mmap(
                std::ptr::null_mut(),
                1 << 16,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                0,
            );
            assert_ne!(view, MAP_FAILED, "{}", errno());
            view.cast::<u32>()
        };
        let (one, two) = (view(), view());
        one.write(0x1234);
        assert_eq!(two.read(), 0x1234);
        munmap(one.cast(), 1 << 16);
        munmap(two.cast(), 1 << 16);
        close(fd);
    }
}

#[test]
fn a_file_is_mapped_over_part_of_a_reservation() {
    let path = scratch("mapped");
    std::fs::write(path.to_str().unwrap(), vec![0x5a; 3 * 4096]).unwrap();
    unsafe {
        let len = 1 << 20;
        let at = mmap(
            std::ptr::null_mut(),
            len,
            PROT_NONE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE,
            -1,
            0,
        );
        assert_ne!(at, MAP_FAILED);
        let fd = open(path.as_ptr(), O_RDONLY);
        // A Mach-O's segments: page aligned, and at offsets Windows would not take.
        let view = mmap(
            at.add(5 * 4096),
            2 * 4096,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_FIXED,
            fd,
            4096,
        );
        assert_eq!(view, at.add(5 * 4096), "{}", errno());
        assert_eq!(view.cast::<u8>().add(4097).read(), 0x5a);
        view.cast::<u8>().write(1);
        let mut byte = 0u8;
        pread(fd, (&raw mut byte).cast(), 1, 4096);
        assert_eq!(byte, 0x5a);
        close(fd);
        assert_eq!(munmap(at, len), 0);
    }
}

#[test]
fn threads_wait_for_a_condition_and_return_a_value() {
    static mut LOCK: pthread_mutex_t = PTHREAD_MUTEX_INITIALIZER;
    static mut COND: pthread_cond_t = PTHREAD_COND_INITIALIZER;
    static TURN: AtomicU32 = AtomicU32::new(0);
    extern "C" fn body(argument: *mut c_void) -> *mut c_void {
        let mine = argument as u32;
        unsafe {
            pthread_mutex_lock(&raw mut LOCK);
            while TURN.load(Ordering::Relaxed) != mine {
                pthread_cond_wait(&raw mut COND, &raw mut LOCK);
            }
            TURN.fetch_add(1, Ordering::Relaxed);
            pthread_cond_broadcast(&raw mut COND);
            pthread_mutex_unlock(&raw mut LOCK);
        }
        (argument as usize * 2) as *mut c_void
    }
    unsafe {
        let mut threads = [0; 8];
        for (i, thread) in threads.iter_mut().enumerate().rev() {
            let status = pthread_create(thread, std::ptr::null(), body, i as *mut c_void);
            assert_eq!(status, 0);
        }
        for (i, &thread) in threads.iter().enumerate() {
            let mut value = std::ptr::null_mut();
            assert_eq!(pthread_join(thread, &mut value), 0);
            assert_eq!(value as usize, i * 2);
        }

        let mut now = timespec::default();
        clock_gettime(CLOCK_REALTIME, &mut now);
        now.tv_sec -= 1;
        pthread_mutex_lock(&raw mut LOCK);
        let status = pthread_cond_timedwait(&raw mut COND, &raw mut LOCK, &now);
        assert_eq!(status, ETIMEDOUT);
        assert_eq!(pthread_mutex_trylock(&raw mut LOCK), EBUSY);
        pthread_mutex_unlock(&raw mut LOCK);
    }
}

fn handle(signo: c_int, handler: extern "C" fn(c_int, *mut siginfo_t, *mut c_void), flags: c_int) {
    unsafe {
        let mut action: sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as sighandler_t;
        action.sa_flags = SA_SIGINFO | flags;
        assert_eq!(sigaction(signo, &action, std::ptr::null_mut()), 0);
    }
}

/// One at a time: a handler is the whole process's.
static SIGNALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_fault_reaches_its_handler_which_may_move_the_program_on() {
    static mut SAW: (usize, c_int) = (0, 0);
    extern "C" fn handler(_: c_int, info: *mut siginfo_t, context: *mut c_void) {
        unsafe {
            SAW = ((*info).si_addr() as usize, (*info).si_code);
            let registers = &mut (*context.cast::<ucontext_t>()).uc_mcontext.gregs;
            // Past `mov eax, [rcx]`, with an answer in its place.
            registers[REG_RIP as usize] += 2;
            registers[REG_RAX as usize] = 77;
        }
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGSEGV, handler, 0);
    let mut got: u64;
    let at = 0x2340usize;
    unsafe {
        std::arch::asm!(".byte 0x8b, 0x01", in("rcx") at, out("rax") got);
        assert_eq!((got, SAW.0), (77, at));
        signal(SIGSEGV, SIG_DFL);
    }
}

#[test]
fn a_blocked_signal_waits_until_it_is_let_through() {
    static COUNT: AtomicI32 = AtomicI32::new(0);
    extern "C" fn handler(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
        COUNT.fetch_add(1, Ordering::Relaxed);
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGUSR1, handler, 0);
    unsafe {
        let mut set: sigset_t = std::mem::zeroed();
        let mut before: sigset_t = std::mem::zeroed();
        sigemptyset(&mut set);
        sigaddset(&mut set, SIGUSR1);
        pthread_sigmask(SIG_BLOCK, &set, &mut before);
        raise(SIGUSR1);
        assert_eq!(COUNT.load(Ordering::Relaxed), 0);
        pthread_sigmask(SIG_SETMASK, &before, std::ptr::null_mut());
        assert_eq!(COUNT.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn a_signal_a_fault_handler_blocks_is_delivered_after_it() {
    static ORDER: std::sync::Mutex<Vec<c_int>> = std::sync::Mutex::new(Vec::new());
    static IN_FAULT: AtomicI32 = AtomicI32::new(0);
    extern "C" fn on_fault(signo: c_int, _: *mut siginfo_t, state: *mut c_void) {
        IN_FAULT.store(1, Ordering::SeqCst);
        while IN_FAULT.load(Ordering::SeqCst) == 1 {
            std::hint::spin_loop();
        }
        ORDER.lock().unwrap().push(signo);
        let state = unsafe { &mut *state.cast::<ucontext_t>() };
        state.uc_mcontext.gregs[REG_RIP as usize] += 2;
    }
    extern "C" fn on_signal(signo: c_int, _: *mut siginfo_t, _: *mut c_void) {
        ORDER.lock().unwrap().push(signo);
    }
    /// Faults, then computes until the signal has come, with no call to notice it in.
    extern "C" fn faulting(_: *mut c_void) -> *mut c_void {
        unsafe {
            std::arch::asm!(".byte 0x8b, 0x01", in("rcx") 0x2340usize, out("rax") _);
        }
        std::ptr::null_mut()
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGUSR1, on_signal, 0);
    unsafe {
        let mut action: sigaction = std::mem::zeroed();
        action.sa_sigaction = on_fault as *const () as usize;
        action.sa_flags = SA_SIGINFO;
        sigaddset(&mut action.sa_mask, SIGUSR1);
        sigaction(SIGSEGV, &action, std::ptr::null_mut());
        let mut thread = 0;
        pthread_create(
            &mut thread,
            std::ptr::null(),
            faulting,
            std::ptr::null_mut(),
        );
        while IN_FAULT.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        assert_eq!(pthread_kill(thread, SIGUSR1), 0);
        IN_FAULT.store(2, Ordering::SeqCst);
        pthread_join(thread, std::ptr::null_mut());
        signal(SIGSEGV, SIG_DFL);
    }
    assert_eq!(*ORDER.lock().unwrap(), [SIGSEGV, SIGUSR1]);
}

#[test]
fn a_library_handles_its_own_fault_before_the_program() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn IsBadReadPtr(at: *const c_void, len: usize) -> i32;
    }
    static CAUGHT: AtomicI32 = AtomicI32::new(0);
    extern "C" fn handler(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
        CAUGHT.fetch_add(1, Ordering::Relaxed);
        unsafe { _exit(1) };
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGSEGV, handler, 0);
    unsafe {
        assert_eq!(IsBadReadPtr(0x2340 as *const c_void, 4), 1);
        signal(SIGSEGV, SIG_DFL);
    }
    assert_eq!(CAUGHT.load(Ordering::Relaxed), 0);
}

#[test]
fn a_signal_keeps_the_upper_halves_of_wide_registers() {
    static COUNT: AtomicI32 = AtomicI32::new(0);
    static STOP: AtomicI32 = AtomicI32::new(0);
    extern "C" fn handler(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
        unsafe { std::arch::asm!("vzeroall", out("ymm0") _, out("ymm1") _, out("ymm15") _) };
        COUNT.fetch_add(1, Ordering::SeqCst);
    }
    /// How often `ymm15` was not what it was set to.
    #[target_feature(enable = "avx")]
    fn spin() -> u64 {
        let ones = [u64::MAX; 4];
        let mut now = [0u64; 4];
        let mut bad = 0;
        while STOP.load(Ordering::Relaxed) == 0 {
            unsafe {
                std::arch::asm!(
                    "vmovdqu ymm15, [{ones}]",
                    "2: dec {n}",
                    "jnz 2b",
                    "vmovdqu [{now}], ymm15",
                    ones = in(reg) &ones,
                    now = in(reg) &mut now,
                    n = inout(reg) 100_000u64 => _,
                    out("ymm15") _,
                );
            }
            bad += u64::from(now != ones);
        }
        bad
    }
    extern "C" fn spinning(_: *mut c_void) -> *mut c_void {
        unsafe { spin() as *mut c_void }
    }
    if !std::arch::is_x86_feature_detected!("avx") {
        eprintln!("skipped: no AVX here");
        return;
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGUSR2, handler, 0);
    unsafe {
        let mut thread = 0;
        pthread_create(
            &mut thread,
            std::ptr::null(),
            spinning,
            std::ptr::null_mut(),
        );
        for sent in 1..=20 {
            pthread_kill(thread, SIGUSR2);
            let start = Instant::now();
            while COUNT.load(Ordering::SeqCst) != sent {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::yield_now();
            }
        }
        STOP.store(1, Ordering::Relaxed);
        let mut bad = std::ptr::null_mut();
        pthread_join(thread, &mut bad);
        assert_eq!(bad as usize, 0);
    }
}

/// The highest of many handles made at once, which rises by those left open. Wine does
/// not count a process's handles.
fn highest_handle() -> usize {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::CreateEventW;
    let made: Vec<_> = (0..64)
        .map(|_| unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) })
        .collect();
    let highest = made.iter().map(|&handle| handle as usize).max().unwrap();
    for handle in made {
        unsafe { CloseHandle(handle) };
    }
    highest
}

#[test]
fn a_joined_thread_leaves_nothing_open() {
    extern "C" fn nothing(_: *mut c_void) -> *mut c_void {
        std::ptr::null_mut()
    }
    const THREADS: usize = 1000;
    /// What handles are multiples of.
    const STEP: usize = 4;
    let before = highest_handle();
    for _ in 0..THREADS {
        unsafe {
            let mut thread = 0;
            assert_eq!(
                pthread_create(&mut thread, std::ptr::null(), nothing, std::ptr::null_mut()),
                0
            );
            pthread_join(thread, std::ptr::null_mut());
        }
    }
    // Some are only noticed later, and other tests open handles meanwhile.
    let left = highest_handle().saturating_sub(before) / STEP;
    assert!(
        left < THREADS / 2,
        "{left} handles left by {THREADS} threads"
    );
}

#[test]
fn a_signal_interrupts_another_thread_running_or_waiting() {
    static COUNT: AtomicI32 = AtomicI32::new(0);
    static STOP: AtomicI32 = AtomicI32::new(0);
    static READY: AtomicI32 = AtomicI32::new(0);
    extern "C" fn handler(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
        COUNT.fetch_add(1, Ordering::SeqCst);
    }
    extern "C" fn waiting(fd: *mut c_void) -> *mut c_void {
        let mut byte = 0u8;
        READY.store(1, Ordering::SeqCst);
        let n = unsafe { read(fd as c_int, (&raw mut byte).cast(), 1) };
        assert_eq!((n, errno()), (-1, EINTR));
        std::ptr::null_mut()
    }
    extern "C" fn spinning(_: *mut c_void) -> *mut c_void {
        let mut sum = 0u64;
        while STOP.load(Ordering::Relaxed) == 0 {
            sum = std::hint::black_box(sum + 1);
        }
        std::ptr::null_mut()
    }
    let _held = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    handle(SIGUSR2, handler, 0);
    let [reader, _writer] = pipe_pair();
    unsafe {
        let mut threads = [0; 2];
        let fd = reader.as_raw_fd() as usize as *mut c_void;
        pthread_create(&mut threads[0], std::ptr::null(), waiting, fd);
        pthread_create(&mut threads[1], std::ptr::null(), spinning, fd);
        while READY.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        // From there to waiting in `read`.
        usleep(200_000);
        for (i, &thread) in threads.iter().enumerate() {
            assert_eq!(pthread_kill(thread, SIGUSR2), 0);
            let start = Instant::now();
            while COUNT.load(Ordering::SeqCst) != i as i32 + 1 {
                assert!(start.elapsed() < Duration::from_secs(5), "thread {i}");
                std::thread::yield_now();
            }
        }
        STOP.store(1, Ordering::Relaxed);
        for thread in threads {
            pthread_join(thread, std::ptr::null_mut());
        }
    }
}

const CHILD: &str = "POSIX_TEST_CHILD";

/// Not a test: what [`a_child_has_the_descriptors_it_was_given`] starts.
#[test]
fn child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    assert_eq!(take(9, 16), b"for the child");
    put(1, b"from the child");
    unsafe { _exit(23) };
}

/// Starts [`child`] with each `(from, to)` of `descriptors`.
fn start_child(descriptors: &[(c_int, c_int)]) -> pid_t {
    let program = std::env::current_exe().unwrap();
    let program = CString::new(program.to_str().unwrap()).unwrap();
    let filter = c"child";
    let argv = [
        program.as_ptr().cast_mut(),
        filter.as_ptr().cast_mut(),
        c"--exact".as_ptr().cast_mut(),
        c"--nocapture".as_ptr().cast_mut(),
        std::ptr::null_mut(),
    ];
    let variables: Vec<CString> = std::env::vars()
        .chain([(CHILD.into(), "1".into())])
        .map(|(name, value)| CString::new(format!("{name}={value}")).unwrap())
        .collect();
    let mut envp: Vec<_> = variables.iter().map(|v| v.as_ptr().cast_mut()).collect();
    envp.push(std::ptr::null_mut());
    let mut pid = 0;
    unsafe {
        let mut actions = std::mem::zeroed();
        posix_spawn_file_actions_init(&mut actions);
        for &(from, to) in descriptors {
            posix_spawn_file_actions_adddup2(&mut actions, from, to);
        }
        let status = posix_spawn(
            &mut pid,
            program.as_ptr(),
            &actions,
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        );
        assert_eq!(status, 0);
        posix_spawn_file_actions_destroy(&mut actions);
    }
    pid
}

#[test]
fn a_child_has_the_descriptors_it_was_given() {
    let [question, asker] = pipe_pair();
    let [answers, answer] = pipe_pair();
    // Done in order, and `answer` may itself be 9 beside other tests.
    let pid = start_child(&[(answer.as_raw_fd(), 1), (question.as_raw_fd(), 9)]);
    put(asker.as_raw_fd(), b"for the child");
    drop(answer);
    let mut said = Vec::new();
    loop {
        match take(answers.as_raw_fd(), 256) {
            part if part.is_empty() => break,
            part => said.extend(part),
        }
    }
    let said = String::from_utf8_lossy(&said).into_owned();
    let mut status = 0;
    unsafe {
        assert_eq!(waitpid(pid, &mut status, 0), pid);
        assert!(said.contains("from the child"), "{said:?}, {status:#x}");
        assert!(WIFEXITED(status));
        assert_eq!(WEXITSTATUS(status), 23);
        assert_eq!(waitpid(pid, &mut status, 0), -1);
        assert_eq!(errno(), ECHILD);
    }
}

#[test]
fn a_child_goes_on_appending_to_its_output() {
    let path = scratch("log");
    std::fs::write(path.to_str().unwrap(), "before\n").unwrap();
    let [question, asker] = pipe_pair();
    put(asker.as_raw_fd(), b"for the child");
    unsafe {
        let log = open(path.as_ptr(), O_WRONLY | O_APPEND);
        let pid = start_child(&[(log, 1), (question.as_raw_fd(), 9)]);
        close(log);
        let mut status = 0;
        assert_eq!(waitpid(pid, &mut status, 0), pid);
        assert_eq!(WEXITSTATUS(status), 23);
    }
    let log = std::fs::read_to_string(path.to_str().unwrap()).unwrap();
    assert!(log.starts_with("before\n"), "{log:?}");
    assert!(log.contains("from the child"), "{log:?}");
}

#[test]
fn a_thread_and_the_process_have_priorities_of_their_own() {
    let me = unsafe { getpid() } as id_t;
    std::thread::spawn(move || unsafe {
        assert_eq!(setpriority(PRIO_PROCESS, 0, 10), 0);
        assert_eq!(getpriority(PRIO_PROCESS, 0), 10);
        assert_eq!(getpriority(PRIO_PROCESS, me), 0);
        assert_eq!((setpriority(PRIO_PROCESS, 0, -5), errno()), (-1, EACCES));
    })
    .join()
    .unwrap();
    unsafe {
        use windows_sys::Win32::System::Threading::*;
        assert_eq!(getpriority(PRIO_PROCESS, 0), 0);
        assert_eq!(setpriority(PRIO_PROCESS, me, 19), 0);
        let class = GetPriorityClass(GetCurrentProcess());
        assert_eq!(setpriority(PRIO_PROCESS, me, 0), 0);
        assert_eq!(class, IDLE_PRIORITY_CLASS);
    }
}

#[test]
fn a_file_of_std_is_unlocked_and_relocked_through_its_descriptor() {
    let path = scratch("std-lock");
    let open = || std::fs::File::create(path.to_str().unwrap()).unwrap();
    let (file, other) = (open(), open());
    // Asked for each time, as a program does.
    let lock = |file: &std::fs::File, how| unsafe { flock(file.as_raw_fd(), how | LOCK_NB) };
    assert_eq!(lock(&file, LOCK_EX), 0);
    assert_eq!(lock(&other, LOCK_SH), -1);
    assert_eq!(lock(&file, LOCK_SH), 0);
    assert_eq!(lock(&other, LOCK_SH), 0);
    assert_eq!(lock(&other, LOCK_UN), 0);
    let copy = file.try_clone().unwrap();
    assert_eq!(lock(&file, LOCK_UN), 0);
    assert_eq!(lock(&other, LOCK_EX), 0);
    drop(copy);
}

#[test]
fn a_time_is_formatted_and_read_back() {
    unsafe {
        let when: time_t = 1_709_210_096; // Thursday 29 February 2024, 12:34:56 UTC.
        let mut parts: tm = std::mem::zeroed();
        gmtime_r(&when, &mut parts);
        let mut text = [0 as c_char; 128];
        let format = c"%Y-%m-%d %H:%M:%S %a %b %j %G-W%V-%u %U %W %e|%-d|%y %p %I %%";
        strftime(text.as_mut_ptr(), text.len(), format.as_ptr(), &parts);
        assert_eq!(
            CStr::from_ptr(text.as_ptr()).to_str().unwrap(),
            "2024-02-29 12:34:56 Thu Feb 060 2024-W09-4 08 09 29|29|24 PM 12 %"
        );
        assert_eq!(timegm(&mut parts), when);
    }
}

#[test]
fn text_is_bytes_in_c_and_characters_in_utf8() {
    unsafe {
        let utf8 = newlocale(LC_ALL_MASK, c"C.UTF-8".as_ptr(), std::ptr::null_mut());
        assert!(newlocale(LC_ALL_MASK, c"xx_YY".as_ptr(), std::ptr::null_mut()).is_null());
        let text = c"\u{e9}".as_ptr();
        let mut wide = 0;
        assert_eq!(mbtowc(&mut wide, text, 2), 1);
        let before = uselocale(utf8);
        assert_eq!(mbtowc(&mut wide, text, 2), 2);
        assert_eq!(wide, 0xe9);
        // A character in two halves.
        let mut state = std::mem::zeroed();
        assert_eq!(mbrtowc(&mut wide, text, 1, &mut state), usize::MAX - 1);
        assert_eq!(mbrtowc(&mut wide, text.add(1), 1, &mut state), 1);
        assert_eq!(wide, 0xe9);
        uselocale(before);
        freelocale(utf8);
    }
}

#[test]
fn a_file_std_opened_has_a_descriptor() {
    use std::io::Write;
    let path = scratch("std");
    let mut file = std::fs::File::create(path.to_str().unwrap()).unwrap();
    assert_eq!(file.as_raw_fd(), file.as_raw_fd());
    file.write_all(b"one").unwrap();
    put(file.as_raw_fd(), b"two");
    file.write_all(b"three").unwrap();
    drop(file);
    let text = std::fs::read(path.to_str().unwrap()).unwrap();
    assert_eq!(text, b"onetwothree");
}

#[test]
fn the_c_library_is_found_by_name_and_the_runtimes_is_not() {
    let find = |name: &CStr| unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) };
    assert_eq!(find(c"strlen"), strlen as *mut c_void);
    assert_eq!(find(c"strtol"), strtol as *mut c_void);
    assert!(find(c"_wcsicmp").is_null());
    assert!(find(c"printf").is_null());
}

#[test]
fn an_epoll_tells_levels_from_edges_and_is_itself_polled() {
    unsafe {
        let mut fds = [0; 2];
        assert_eq!(pipe2(fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC), 0);
        let [read_end, write_end] = fds;
        let watch = |events: c_int| {
            let epoll = epoll_create1(EPOLL_CLOEXEC);
            let mut event = epoll_event {
                events: events as u32,
                u64: 7,
            };
            assert_eq!(epoll_ctl(epoll, EPOLL_CTL_ADD, read_end, &mut event), 0);
            epoll
        };
        let ready = |epoll| {
            let mut event = epoll_event::default();
            let count = epoll_wait(epoll, &mut event, 1, 0);
            let (data, events) = (event.u64, event.events);
            assert!(count == 0 || (data, events) == (7, EPOLLIN as u32));
            count
        };
        let (level, edge) = (watch(EPOLLIN), watch(EPOLLIN | EPOLLET));
        let outer = epoll_create1(0);
        let mut event = epoll_event {
            events: EPOLLIN as u32,
            u64: 7,
        };
        assert_eq!(epoll_ctl(outer, EPOLL_CTL_ADD, edge, &mut event), 0);
        assert_eq!([ready(level), ready(edge), ready(outer)], [0, 0, 0]);

        put(write_end, b"ab");
        assert_eq!([ready(outer), ready(level), ready(edge)], [1, 1, 1]);
        assert_eq!([ready(outer), ready(level), ready(edge)], [0, 1, 0]);
        let mut byte = 0u8;
        assert_eq!(read(read_end, (&raw mut byte).cast(), 1), 1);
        assert_eq!([ready(level), ready(edge)], [1, 0]);
        put(write_end, b"c");
        assert_eq!([ready(level), ready(edge)], [1, 1]);

        // A waiting thread hears of what another does.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            put(write_end, b"d");
        });
        assert_eq!(epoll_wait(outer, &mut event, 1, 5000), 1);
        writer.join().unwrap();

        // Closing its descriptor takes it out.
        close(read_end);
        assert_eq!([ready(level), ready(edge)], [0, 0]);
        for fd in [write_end, level, edge, outer] {
            close(fd);
        }
    }
}

#[test]
fn a_name_win32_reserves_is_an_ordinary_one() {
    let directory = std::env::temp_dir().join(format!("posix-names-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let names = ["a:b?", "end.", "\"<|>*"];
    unsafe {
        for name in names {
            let path = CString::new(format!("{}/{name}", directory.display())).unwrap();
            let fd = open(path.as_ptr(), O_CREAT | O_EXCL | O_WRONLY, 0o600);
            assert!(fd >= 0, "{name}");
            close(fd);
        }
        let path = CString::new(directory.to_str().unwrap()).unwrap();
        let listing = opendir(path.as_ptr());
        let mut found = Vec::new();
        loop {
            let entry = readdir(listing);
            if entry.is_null() {
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            found.push(name.to_str().unwrap().to_owned());
        }
        closedir(listing);
        assert!(
            names.iter().all(|name| found.iter().any(|f| f == name)),
            "{found:?}"
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_directory_with_a_reserved_name_is_used_by_its_descriptor() {
    let path = scratch("Notes: 2026.");
    let inside = CString::new(format!("{}/in", path.to_str().unwrap())).unwrap();
    unsafe {
        assert_eq!(mkdir(path.as_ptr(), 0o755), 0, "{}", errno());
        let directory = open(path.as_ptr(), O_RDONLY | O_DIRECTORY);
        assert!(directory >= 0, "{}", errno());
        let fd = openat(directory, c"in".as_ptr(), O_CREAT | O_WRONLY, 0o600);
        assert!(fd >= 0, "{}", errno());
        assert_eq!(fchmod(fd, 0o400), 0, "{}", errno());
        assert_eq!(fchmod(fd, 0o600), 0, "{}", errno());
        close(fd);
        assert_eq!(access(inside.as_ptr(), F_OK), 0, "{}", errno());
        let listing = fdopendir(directory);
        assert!(!listing.is_null(), "{}", errno());
        closedir(listing);
    }
    let path = path.to_str().unwrap();
    assert!(posix::os::fs::metadata(path).unwrap().is_dir());
    assert!(posix::os::fs::symlink_metadata(path).unwrap().is_dir());
    posix::os::fs::open_directory(path).unwrap();
}

fn lock(fd: c_int, command: c_int, kind: c_int, start: off_t, len: off_t) -> Result<c_int, c_int> {
    let mut lock = flock {
        l_type: kind as c_short,
        l_whence: SEEK_SET as c_short,
        l_start: start,
        l_len: len,
        l_pid: 0,
    };
    match unsafe { fcntl(fd, command, &raw mut lock) } {
        -1 => Err(errno()),
        _ => Ok(c_int::from(lock.l_type)),
    }
}

#[test]
fn a_file_lock_is_converted_split_and_released() {
    let path = scratch("locked");
    unsafe {
        let one = open(path.as_ptr(), O_RDWR | O_CREAT, 0o600);
        let two = open(path.as_ptr(), O_RDWR);
        assert_eq!(put(one, b"0123456789"), 10);
        let set = |fd, kind, start, len| lock(fd, F_SETLK, kind, start, len);

        // Shared by both, so neither can have it alone, or loses its share by asking.
        set(one, F_RDLCK, 0, 10).unwrap();
        set(two, F_RDLCK, 0, 10).unwrap();
        assert_eq!(set(one, F_WRLCK, 0, 10), Err(EAGAIN));
        set(one, F_UNLCK, 0, 0).unwrap();
        assert_eq!(set(one, F_WRLCK, 0, 10), Err(EAGAIN));
        set(two, F_UNLCK, 0, 0).unwrap();

        set(one, F_RDLCK, 0, 10).unwrap();
        set(one, F_WRLCK, 0, 10).unwrap();
        assert_eq!(set(two, F_RDLCK, 3, 1), Err(EAGAIN));
        // A lock keeps nobody from the file itself.
        assert_eq!(pread(two, [0u8; 4].as_mut_ptr().cast(), 4, 0), 4);
        assert_eq!(put(two, b"ab"), 2);

        // The middle alone, and the ends stay.
        set(one, F_UNLCK, 4, 2).unwrap();
        set(two, F_WRLCK, 4, 2).unwrap();
        assert_eq!(set(two, F_RDLCK, 3, 1), Err(EAGAIN));
        assert_eq!(set(two, F_RDLCK, 6, 1), Err(EAGAIN));
        assert_eq!(lock(one, F_GETLK, F_RDLCK, 0, 4), Ok(F_UNLCK));
        assert_eq!(lock(one, F_GETLK, F_RDLCK, 0, 5), Ok(F_RDLCK));

        // Exclusive to shared, in part.
        set(one, F_RDLCK, 0, 2).unwrap();
        set(two, F_RDLCK, 0, 2).unwrap();
        assert_eq!(set(two, F_RDLCK, 2, 1), Err(EAGAIN));
        set(one, F_UNLCK, 0, 0).unwrap();
        set(two, F_WRLCK, 0, 0).unwrap();
        close(one);
        close(two);
    }
}

#[test]
fn a_whole_file_lock_is_upgraded_and_waited_for() {
    let path = scratch("flocked");
    unsafe {
        let one = open(path.as_ptr(), O_RDWR | O_CREAT, 0o600);
        let two = open(path.as_ptr(), O_RDWR);
        assert_eq!(flock(one, LOCK_SH), 0);
        assert_eq!(flock(one, LOCK_EX), 0);
        assert_eq!(flock(two, LOCK_SH | LOCK_NB), -1);
        assert_eq!(errno(), EWOULDBLOCK);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| flock(two, LOCK_EX));
            std::thread::sleep(Duration::from_millis(30));
            assert!(!waiter.is_finished());
            assert_eq!(flock(one, LOCK_UN), 0);
            assert_eq!(waiter.join().unwrap(), 0);
        });
        close(one);
        close(two);
    }
}

#[test]
fn append_mode_is_turned_on_and_off_by_fcntl() {
    let path = scratch("appended");
    unsafe {
        let fd = open(path.as_ptr(), O_RDWR | O_CREAT, 0o600);
        assert_eq!(put(fd, b"abcd"), 4);
        assert_eq!(fcntl(fd, F_SETFL, O_APPEND), 0);
        lseek(fd, 0, SEEK_SET);
        put(fd, b"ef");
        assert_eq!(fcntl(fd, F_SETFL, 0), 0);
        lseek(fd, 0, SEEK_SET);
        put(fd, b"X");
        assert_eq!(fsync(fd), 0, "{}", errno());
        close(fd);
        let fd = open(path.as_ptr(), O_RDONLY);
        assert_eq!(take(fd, 16), b"Xbcdef");
        // Nothing to flush, which is no failure.
        assert_eq!(fsync(fd), 0, "{}", errno());
        close(fd);
    }
}

#[test]
fn a_link_to_nothing_is_still_a_link() {
    unsafe {
        let link = scratch("dangling");
        assert_eq!(symlink(c"nowhere".as_ptr(), link.as_ptr()), 0);
        let mut found: stat = std::mem::zeroed();
        assert_eq!(lstat(link.as_ptr(), &mut found), 0, "{}", errno());
        assert_eq!(found.st_mode & S_IFMT, S_IFLNK);
        assert_eq!(posix::stat(link.as_ptr(), &mut found), -1);
        assert_eq!(unlink(link.as_ptr()), 0, "{}", errno());
        assert_eq!(lstat(link.as_ptr(), &mut found), -1);
    }
}

/// What `dlsym` finds for `name`, as the function it is.
macro_rules! found {
    ($name:literal as $type:ty) => {{
        let at = dlsym(RTLD_DEFAULT, $name.as_ptr());
        assert!(!at.is_null(), "{:?}", $name);
        std::mem::transmute::<*mut c_void, $type>(at)
    }};
}

#[test]
fn the_maths_library_is_found_by_name() {
    unsafe {
        let sinf = found!(c"sinf" as unsafe extern "C" fn(f32) -> f32);
        assert_eq!(sinf(1.0), 1f32.sin());
        let lround = found!(c"lround" as unsafe extern "C" fn(f64) -> i64);
        assert_eq!(lround(-6_000_000_000.5), -6_000_000_001);
        let exp10 = found!(c"exp10" as unsafe extern "C" fn(f64) -> f64);
        assert_eq!(exp10(3.0), 1000.0);
        let frexpf = found!(c"frexpf" as unsafe extern "C" fn(f32, *mut c_int) -> f32);
        let mut exponent = 0;
        assert_eq!((frexpf(6.0, &mut exponent), exponent), (0.75, 3));
    }
}

#[test]
fn a_time_reads_back_as_it_was_written() {
    unsafe {
        let when: time_t = 1_700_000_000;
        let mut time: tm = std::mem::zeroed();
        gmtime_r(&when, &mut time);
        let mut text = [0; 64];
        let format = c"%a, %d %b %Y %I:%M:%S %p";
        assert_ne!(
            strftime(text.as_mut_ptr(), text.len(), format.as_ptr(), &time),
            0
        );
        let mut read: tm = std::mem::zeroed();
        let end = strptime(text.as_ptr(), format.as_ptr(), &mut read);
        assert_eq!(*end, 0);
        assert_eq!(timegm(&mut read), when);
        assert!(strptime(c"32".as_ptr(), c"%d".as_ptr(), &mut read).is_null());
    }
}

#[test]
fn paths_split_as_posix_describes() {
    let cut = |path: &std::ffi::CStr, how: unsafe extern "C" fn(*mut c_char) -> *mut c_char| {
        let mut text: Vec<c_char> = path
            .to_bytes_with_nul()
            .iter()
            .map(|&b| b as c_char)
            .collect();
        unsafe { std::ffi::CStr::from_ptr(how(text.as_mut_ptr())) }.to_owned()
    };
    for (path, above, last) in [
        (c"/usr/lib", c"/usr", c"lib"),
        (c"/usr/", c"/", c"usr"),
        (c"usr", c".", c"usr"),
        (c"a//b//", c"a", c"b"),
        (c"/", c"/", c"/"),
        (c"///", c"/", c"/"),
        (c"", c".", c"."),
    ] {
        assert_eq!(cut(path, dirname).as_c_str(), above, "{path:?}");
        assert_eq!(cut(path, basename).as_c_str(), last, "{path:?}");
    }
}

#[test]
fn a_search_tree_keeps_its_order_as_it_shrinks() {
    unsafe extern "C" fn compare(a: *const c_void, b: *const c_void) -> c_int {
        a.addr().cmp(&b.addr()) as c_int
    }
    thread_local! {
        static SEEN: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    unsafe extern "C" fn visit(node: *const c_void, order: c_uint, _: c_int) {
        const POSTORDER: c_uint = 1;
        const LEAF: c_uint = 3;
        if order == POSTORDER || order == LEAF {
            let key = unsafe { *node.cast::<usize>() };
            SEEN.with_borrow_mut(|seen| seen.push(key));
        }
    }
    let key = |n: usize| std::ptr::without_provenance::<c_void>(n);
    let mut root = std::ptr::null_mut();
    unsafe {
        for n in [50, 20, 80, 10, 30, 70, 90, 60, 75] {
            assert!(!tsearch(key(n), &mut root, compare).is_null());
        }
        for n in [50, 10, 80] {
            assert!(!tdelete(key(n), &mut root, compare).is_null());
        }
        assert!(tfind(key(50), &root, compare).is_null());
        twalk(root, visit);
    }
    assert_eq!(SEEN.take(), [20, 30, 60, 70, 75, 90]);
}

#[test]
fn wide_strings_hold_32_bit_characters() {
    let wide =
        |text: &str| -> Vec<wchar_t> { text.chars().map(|c| c as wchar_t).chain([0]).collect() };
    unsafe {
        let text = wide("  -42\u{1f600}");
        let mut end = std::ptr::null_mut();
        assert_eq!(wcstol(text.as_ptr(), &mut end, 10), -42);
        assert_eq!(*end, 0x1f600);
        assert_eq!(wcslen(text.as_ptr()), 6);
        let (whole, part) = (wide("abcabd"), wide("abd"));
        assert_eq!(
            wcsstr(whole.as_ptr(), part.as_ptr()),
            whole.as_ptr().add(3).cast_mut()
        );
    }
}

#[test]
fn an_address_may_be_written_short() {
    let read = |text: &std::ffi::CStr| u32::from_be(unsafe { inet_addr(text.as_ptr()) });
    assert_eq!(read(c"127.1"), 0x7f00_0001);
    assert_eq!(read(c"0x7f000001"), 0x7f00_0001);
    assert_eq!(read(c"10.010.1"), 0x0a08_0001);
    assert_eq!(read(c"256.1.1.1"), !0);
}

#[test]
fn a_device_is_on_no_drive() {
    unsafe {
        let mut text = [0; PATH_MAX as usize];
        assert!(!realpath(c"/dev/null".as_ptr(), text.as_mut_ptr()).is_null());
        assert_eq!(CStr::from_ptr(text.as_ptr()), c"/dev/null");
        assert_eq!(access(c"/dev/null".as_ptr(), R_OK | W_OK), 0);
        assert_eq!((unlink(c"/dev/null".as_ptr()), errno()), (-1, EACCES));
        assert_eq!((mkdir(c"/dev/none".as_ptr(), 0o700), errno()), (-1, ENOENT));
        assert!(realpath(c"/dev/none".as_ptr(), text.as_mut_ptr()).is_null());
    }
}

#[test]
fn a_file_removed_while_open_has_no_names() {
    unsafe {
        let (path, other) = (scratch("removed"), scratch("removed-other"));
        let fd = OwnedFd::from_raw_fd(open(path.as_ptr(), O_CREAT | O_RDWR, 0o600));
        let links = || {
            let mut info: stat = std::mem::zeroed();
            assert_eq!(fstat(fd.as_raw_fd(), &mut info), 0);
            info.st_nlink
        };
        assert_eq!(link(path.as_ptr(), other.as_ptr()), 0);
        assert_eq!(links(), 2);
        assert_eq!(unlink(path.as_ptr()), 0);
        assert_eq!(links(), 1);
        assert_eq!(unlink(other.as_ptr()), 0);
        assert_eq!(links(), 0);
    }
}

#[test]
fn a_path_through_a_file_is_not_a_directory() {
    unsafe {
        let path = scratch("plain");
        drop(OwnedFd::from_raw_fd(open(
            path.as_ptr(),
            O_CREAT | O_RDWR,
            0o600,
        )));
        let child = CString::new([path.to_bytes(), b"/child"].concat()).unwrap();
        let mut info: stat = std::mem::zeroed();
        assert_eq!((stat(child.as_ptr(), &mut info), errno()), (-1, ENOTDIR));
        assert_eq!((open(child.as_ptr(), O_RDONLY), errno()), (-1, ENOTDIR));
        let slashed = CString::new([path.to_bytes(), b"/"].concat()).unwrap();
        assert!(opendir(slashed.as_ptr()).is_null());
        assert_eq!(errno(), ENOTDIR);
        let absent = scratch("absent/child");
        assert_eq!((open(absent.as_ptr(), O_RDONLY), errno()), (-1, ENOENT));
    }
}

#[test]
fn a_borrowed_file_leaves_its_descriptor_open() {
    use std::io::{Read, Write};
    let [reader, writer] = pipe_pair();
    let borrowed = |fd: &OwnedFd| unsafe { posix::os::fs::borrowed(fd.as_raw_fd()) };
    (&*borrowed(&writer)).write_all(b"first").unwrap();
    (&*borrowed(&writer)).write_all(b" second").unwrap();
    drop(writer);
    let mut text = String::new();
    (&*borrowed(&reader)).read_to_string(&mut text).unwrap();
    assert_eq!(text, "first second");
}

#[test]
fn a_named_socket_is_connected_to_before_it_is_accepted() {
    use posix::os::net::{UnixListener, UnixStream};
    use std::io::{Read, Write};
    let path = std::path::PathBuf::from(scratch("unaccepted").to_str().unwrap());
    let listener = UnixListener::bind(&path).unwrap();
    let mut client = UnixStream::connect(&path).unwrap();
    client.write_all(b"early").unwrap();
    assert_eq!(ready(client.as_raw_fd(), POLLIN, 0), 0);
    let (mut server, _) = listener.accept().unwrap();
    // Nor has the peer said anything yet.
    assert_eq!(ready(client.as_raw_fd(), POLLIN, 50), 0);
    let mut text = [0; 5];
    server.read_exact(&mut text).unwrap();
    assert_eq!(&text, b"early");
    server.write_all(b"reply").unwrap();
    assert_eq!(ready(client.as_raw_fd(), POLLIN, 1000), POLLIN);
    client.read_exact(&mut text).unwrap();
    assert_eq!(&text, b"reply");
}

#[test]
fn the_home_directory_is_the_profile_when_no_home_is_named() {
    // Another test may not see the variable missing, so a child process looks.
    const CHILD: &str = "POSIX_TEST_HOME";
    if std::env::var_os(CHILD).is_some() {
        let home = posix::os::fs::home().unwrap();
        assert_eq!(home, "C:/Users/someone");
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_home_directory_is_the_profile_when_no_home_is_named",
        ])
        .env(CHILD, "1")
        .env_remove("HOME")
        .env("USERPROFILE", r"C:\Users\someone")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn what_a_socket_wrote_before_closing_is_there_to_read_once_accepted() {
    use posix::os::net::{UnixListener, UnixStream};
    use std::io::{Read, Write};
    let path = std::path::PathBuf::from(scratch("gone").to_str().unwrap());
    let listener = UnixListener::bind(&path).unwrap();
    // More than once: a reset races with what it would destroy.
    for _ in 0..50 {
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"parting").unwrap();
        drop(client);
        let (mut server, _) = listener.accept().unwrap();
        let mut text = String::new();
        server.read_to_string(&mut text).unwrap();
        assert_eq!(text, "parting");
    }
}
