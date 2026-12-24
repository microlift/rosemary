//! `AF_UNIX` sockets, which not every Windows has and none has whole.
//!
//! A pair made by `socketpair` is two queues in this process, through which
//! descriptors can be passed. A socket with a path is a loopback Internet one, and its
//! path a file that says which: the port, and a secret only someone who can read the
//! file knows, which each side of a connection shows the other with its process id.
//! Datagrams within the process go through a queue instead, as a pair's do.
//!
//! FIXME (ACCURACY): no descriptor can be passed to another process, and a pair cannot
//! be inherited by one. A datagram to another process is lost if that has no room.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

use super::copy::fill;
use super::errno::{Res, from_io};
use super::fd::{Changes, Description, Object};
use super::lock::{Held, Mutex};
use super::poll::{Watchers, block_on};
use super::socket::{Arrival, Endpoint, Received, Socket, family_of, from_raw, raw};
use super::*;

/// What Linux gives a Unix socket's buffer by default.
const CAPACITY: usize = 212_992;

struct Message {
    data: Vec<u8>,
    descriptors: Vec<Arc<Description>>,
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Message>,
    bytes: usize,
    /// Nothing more will be written.
    ended: bool,
    /// Nothing more will be read.
    abandoned: bool,
    /// Something had no room, and its sender is owed word of there being some.
    refused: bool,
}

/// One direction of a pair.
#[derive(Default)]
struct Channel {
    queue: Mutex<Queue>,
}

impl Channel {
    fn lock(&self) -> Held<std::sync::MutexGuard<'_, Queue>> {
        self.queue.lock()
    }
}

/// One end of a pair.
struct End {
    incoming: Arc<Channel>,
    outgoing: Arc<Channel>,
    /// Both ends' waiters.
    watchers: Arc<Watchers>,
}

impl End {
    fn finish(&self, reading: bool, writing: bool) {
        if reading {
            self.incoming.lock().abandoned = true;
        }
        if writing {
            self.outgoing.lock().ended = true;
        }
        self.watchers.notify();
    }

    fn put(
        &self,
        data: &[u8],
        descriptors: &mut Vec<Arc<Description>>,
        stream: bool,
    ) -> Res<usize> {
        let mut queue = self.outgoing.lock();
        if queue.ended || queue.abandoned {
            return Err(EPIPE);
        }
        let room = CAPACITY.saturating_sub(queue.bytes);
        let len = match stream {
            true => data.len().min(room),
            false if data.len() > CAPACITY => return Err(EMSGSIZE),
            false => data.len(),
        };
        if room == 0 || len > room {
            queue.refused = true;
            return Err(EAGAIN);
        }
        // An empty write to a stream is nothing at all.
        if stream && len == 0 {
            return Ok(0);
        }
        queue.bytes += len;
        match queue.messages.back_mut() {
            Some(last) if stream && descriptors.is_empty() && last.descriptors.is_empty() => {
                last.data.extend_from_slice(&data[..len]);
            }
            _ => queue.messages.push_back(Message {
                data: data[..len].to_vec(),
                descriptors: std::mem::take(descriptors),
            }),
        }
        drop(queue);
        self.watchers.notify_of(POLLIN);
        Ok(len)
    }

    fn take(&self, out: &mut [u8], peek: bool, stream: bool) -> Res<Received> {
        let mut queue = self.incoming.lock();
        let mut received = Received::default();
        if queue.messages.is_empty() {
            return match queue.ended || queue.abandoned {
                true => Ok(received),
                false => Err(EAGAIN),
            };
        }
        let mut at = 0;
        let was_full = queue.bytes >= CAPACITY || std::mem::take(&mut queue.refused);
        while let Some(message) = queue.messages.get_mut(at) {
            // Descriptors mark a boundary: they arrive with the bytes sent with them.
            if received.len != 0 && !message.descriptors.is_empty() {
                break;
            }
            let len = message.data.len().min(out.len() - received.len);
            match fill(&mut out[received.len..], &message.data[..len]) {
                // What fitted before it is a success of its own.
                Err(_) if received.len != 0 => break,
                filled => filled?,
            }
            received.len += len;
            let whole = len == message.data.len();
            if peek {
                received
                    .descriptors
                    .extend(message.descriptors.iter().cloned());
                at += 1;
            } else {
                received.descriptors.append(&mut message.descriptors);
                if whole || !stream {
                    let size = message.data.len();
                    queue.messages.pop_front();
                    queue.bytes -= size;
                } else {
                    message.data.drain(..len);
                    queue.bytes -= len;
                }
            }
            if !stream {
                if !whole {
                    received.flags |= MSG_TRUNC;
                }
                break;
            }
            if received.len == out.len() || !received.descriptors.is_empty() {
                break;
            }
        }
        drop(queue);
        if was_full {
            self.watchers.notify_of(POLLOUT);
        }
        Ok(received)
    }

    fn readiness(&self) -> c_short {
        let mut ready = 0;
        let incoming = self.incoming.lock();
        let finished = incoming.ended;
        if !incoming.messages.is_empty() || incoming.ended || incoming.abandoned {
            ready |= POLLIN | POLLRDNORM;
        }
        if incoming.ended {
            ready |= POLLRDHUP;
        }
        drop(incoming);
        let outgoing = self.outgoing.lock();
        if outgoing.bytes < CAPACITY || outgoing.ended || outgoing.abandoned {
            ready |= POLLOUT | POLLWRNORM;
        }
        if finished && (outgoing.ended || outgoing.abandoned) {
            ready |= POLLHUP;
        }
        ready
    }
}

impl Drop for End {
    fn drop(&mut self) {
        self.finish(true, true);
    }
}

/// What a socket's file says.
#[derive(Clone, Copy, PartialEq)]
struct Card {
    port: u16,
    secret: u128,
    owner: pid_t,
}

const CARD: &str = "!<posix-socket>";

impl Card {
    /// The card at `path`, if the socket it was written for is still open.
    fn of_live(path: &Path) -> Res<Card> {
        use std::os::windows::fs::OpenOptionsExt;
        let card = Self::read(path)?;
        // The owner keeps its file open and lets nobody else write to it.
        let abandoned = std::fs::OpenOptions::new()
            .write(true)
            .share_mode(super::file::SHARE_ALL)
            .open(path);
        match abandoned {
            Ok(_) => Err(ECONNREFUSED),
            Err(_) => Ok(card),
        }
    }

    fn read(path: &Path) -> Res<Card> {
        let text = std::fs::read(path).map_err(|e| from_io(&e))?;
        let parse = || {
            let mut words = str::from_utf8(&text).ok()?.split(' ');
            if words.next()? != CARD {
                return None;
            }
            Some(Card {
                port: words.next()?.parse().ok()?,
                secret: u128::from_str_radix(words.next()?, 16).ok()?,
                owner: words.next()?.trim_end().parse().ok()?,
            })
        };
        parse().ok_or(ECONNREFUSED)
    }

    /// Makes the file at `path`, which [`Self::of_live`] finds in use until the one
    /// returned is closed.
    fn write(&self, path: &Path) -> Res<File> {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| match from_io(&e) {
                EEXIST => EADDRINUSE,
                errno => errno,
            })?;
        writeln!(
            file,
            "{CARD} {} {:032x} {}",
            self.port, self.secret, self.owner
        )
        .map_err(|e| from_io(&e))?;
        drop(file);
        super::file::mark_socket(path)?;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)
            .map_err(|e| from_io(&e))
    }

    fn address(&self) -> Vec<u8> {
        // SAFETY: all integers, for which zero is a value.
        let mut address: sockaddr_in = unsafe { std::mem::zeroed() };
        address.sin_family = AF_INET as sa_family_t;
        address.sin_port = self.port.to_be();
        address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        raw(&address)
    }
}

/// The bytes of a card's secret.
const SECRET: usize = 16;

/// What whoever connects sends first.
///
/// Whoever accepts sends nothing: the card has already told who that is, and a peer
/// that has closed by then would answer with a reset, which loses what it wrote.
const GREETING: usize = 20;

/// How long a peer has to say who it is.
const GREETING_TIME: Duration = Duration::from_secs(5);

fn greeting(card: &Card) -> [u8; GREETING] {
    let mut out = [0; GREETING];
    out[..16].copy_from_slice(&card.secret.to_be_bytes());
    out[16..].copy_from_slice(&std::process::id().to_be_bytes());
    out
}

/// Someone who has connected and not yet said who it is.
struct Caller {
    arrival: Arrival,
    since: Instant,
    said: [u8; GREETING],
    len: usize,
}

impl Caller {
    /// Reads on, and gives its process id once all is said and the secret is right.
    fn listen(&mut self, card: &Card) -> Res<Option<pid_t>> {
        while self.len < GREETING {
            match self.arrival.read(&mut self.said[self.len..]) {
                Ok(0) => return Err(ECONNRESET),
                Ok(more) => self.len += more,
                Err(EAGAIN) if self.since.elapsed() < GREETING_TIME => return Ok(None),
                Err(errno) => return Err(errno),
            }
        }
        let (secret, peer) = self.said.split_at(SECRET);
        match (secret == card.secret.to_be_bytes(), peer.try_into()) {
            (true, Ok(peer)) => Ok(Some(pid_t::from_be_bytes(peer))),
            // Someone who found the port and not the file.
            _ => Err(ECONNRESET),
        }
    }
}

/// Who has connected to a listener and has not been accepted.
#[derive(Default)]
struct Callers {
    unknown: VecDeque<Caller>,
    known: VecDeque<(Arrival, pid_t)>,
}

impl Callers {
    /// Anyone may connect to a port, so those who say nothing are only kept until so
    /// many others have come.
    const UNKNOWN: usize = 128;
    /// How many may wait to be accepted before the rest are left in the port's backlog.
    const KNOWN: usize = 128;

    /// Takes in whoever has connected, and says whether more of them are known now.
    fn look(&mut self, listener: &Socket, card: &Card) -> bool {
        let before = self.known.len();
        while self.known.len() < Self::KNOWN
            && let Ok(arrival) = listener.arrival()
        {
            self.unknown.push_back(Caller {
                arrival,
                since: Instant::now(),
                said: [0; GREETING],
                len: 0,
            });
            self.hear(card);
            if self.unknown.len() > Self::UNKNOWN {
                self.unknown.pop_front();
            }
        }
        self.hear(card);
        self.known.len() > before
    }

    fn hear(&mut self, card: &Card) {
        for mut caller in std::mem::take(&mut self.unknown) {
            match caller.listen(card) {
                Ok(None) => self.unknown.push_back(caller),
                Ok(Some(peer)) => self.known.push_back((caller.arrival, peer)),
                Err(_) => {}
            }
        }
    }
}

/// The datagrams a named socket was sent from within its process.
struct Inbox {
    channel: Channel,
    /// The loopback socket's too, so that one wait is for both.
    watchers: Arc<Watchers>,
    /// Whoever waits for room.
    senders: Watchers,
    /// The socket's file, open for as long as the socket is; see [`Card::of_live`].
    file: OnceLock<File>,
}

impl Inbox {
    fn put(&self, data: &[u8], descriptors: &mut Vec<Arc<Description>>) -> Res<()> {
        let mut queue = self.channel.lock();
        if queue.abandoned {
            return Err(ECONNREFUSED);
        }
        if data.len() > CAPACITY {
            return Err(EMSGSIZE);
        }
        if queue.bytes + data.len() > CAPACITY || queue.messages.len() >= INBOX_MESSAGES {
            queue.refused = true;
            return Err(EAGAIN);
        }
        queue.bytes += data.len();
        queue.messages.push_back(Message {
            data: data.to_vec(),
            descriptors: std::mem::take(descriptors),
        });
        drop(queue);
        self.watchers.notify_of(POLLIN);
        Ok(())
    }

    fn take(&self, out: &mut [u8], peek: bool) -> Res<Option<Received>> {
        let mut queue = self.channel.lock();
        let Some(message) = queue.messages.front_mut() else {
            return Ok(None);
        };
        let size = message.data.len();
        let len = size.min(out.len());
        fill(out, &message.data[..len])?;
        let received = Received {
            len,
            flags: if len < size { MSG_TRUNC } else { 0 },
            descriptors: match peek {
                true => message.descriptors.clone(),
                false => std::mem::take(&mut message.descriptors),
            },
            ..Default::default()
        };
        if !peek {
            queue.messages.pop_front();
            queue.bytes -= size;
            if std::mem::take(&mut queue.refused) {
                drop(queue);
                self.senders.notify();
            }
        }
        Ok(Some(received))
    }

    /// Lets nobody send any more, and gives up what was not received.
    fn abandon(&self) {
        let mut queue = self.channel.lock();
        queue.abandoned = true;
        let unread = std::mem::take(&mut queue.messages);
        drop(queue);
        self.senders.notify();
        // Closing a descriptor in one may close another socket.
        drop(unread);
    }
}

/// Waited on by senders, for room.
impl Object for Inbox {
    fn readiness(&self) -> c_short {
        let queue = self.channel.lock();
        match queue.refused && !queue.abandoned {
            true => 0,
            false => POLLOUT,
        }
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.senders),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFSOCK | 0o777))
    }
}

/// The datagram sockets of this process by the path they were bound to, which saves
/// their senders the reading of a file.
///
/// FIXME (ACCURACY): one whose file another program has renamed is still found by its
/// old name.
fn with_paths<R>(f: impl FnOnce(&mut HashMap<PathBuf, Weak<Inbox>>) -> R) -> R {
    static PATHS: OnceLock<Mutex<HashMap<PathBuf, Weak<Inbox>>>> = OnceLock::new();
    f(&mut PATHS.get_or_init(Default::default).lock())
}

/// Forgets which socket `path` leads to: its file is being moved or removed.
pub(crate) fn forget_path(path: &Path) {
    with_paths(|paths| paths.remove(path));
}

/// How many datagrams wait to be received before their senders do. Linux's own limit
/// is `net.unix.max_dgram_qlen`, which most systems raise to this.
const INBOX_MESSAGES: usize = 512;

/// The datagram sockets of this process, by their secret.
fn with_inboxes<R>(f: impl FnOnce(&mut HashMap<u128, Weak<Inbox>>) -> R) -> R {
    static INBOXES: OnceLock<Mutex<HashMap<u128, Weak<Inbox>>>> = OnceLock::new();
    f(&mut INBOXES.get_or_init(Default::default).lock())
}

/// Where datagrams go.
#[derive(Clone)]
enum Recipient {
    /// A socket of this process.
    Here(Weak<Inbox>),
    /// Another's, with the path that says whether it is still there.
    Elsewhere(Card, PathBuf),
}

impl Recipient {
    fn at(path: PathBuf) -> Res<Self> {
        if let Some(inbox) = with_paths(|paths| paths.get(&path).cloned()) {
            let named = inbox.upgrade().is_some_and(|inbox| {
                let file = inbox.file.get();
                file.is_some_and(|file| super::file::links_of(file).is_ok_and(|n| n != 0))
            });
            if named {
                return Ok(Recipient::Here(inbox));
            }
            forget_path(&path);
        }
        let card = Card::of_live(&path)?;
        Ok(
            match with_inboxes(|inboxes| inboxes.get(&card.secret).cloned()) {
                Some(inbox) => Recipient::Here(inbox),
                None => Recipient::Elsewhere(card, path),
            },
        )
    }
}

/// What a socket with a path of its own has.
struct Bound {
    card: Card,
    /// As [`Inbox::file`], for a socket without one.
    _file: Option<File>,
    inbox: Option<Arc<Inbox>>,
    path: PathBuf,
}

/// A connection or listener on the loopback, and who is on the other end.
struct Named {
    socket: Socket,
    bound: OnceLock<Bound>,
    peer: Option<pid_t>,
    /// Whom a datagram socket is connected to.
    to: Mutex<Option<Recipient>>,
    callers: Mutex<Callers>,
}

impl Named {
    fn new(socket: Socket, peer: Option<pid_t>) -> Self {
        Named {
            socket,
            bound: OnceLock::new(),
            peer,
            to: Mutex::new(None),
            callers: Mutex::default(),
        }
    }

    /// The next to be accepted, if `take`, and whether there is one.
    fn caller(&self, take: bool) -> (Option<(Arrival, pid_t)>, bool) {
        let Some(bound) = self.bound.get() else {
            return (None, false);
        };
        let mut callers = self.callers.lock();
        let more = callers.look(&self.socket, &bound.card);
        let any = !callers.known.is_empty();
        let next = if take {
            callers.known.pop_front()
        } else {
            None
        };
        drop(callers);
        if more {
            self.socket.watchers().notify_of(POLLIN);
        }
        (next, any)
    }

    fn inbox(&self) -> Option<&Arc<Inbox>> {
        self.bound.get()?.inbox.as_ref()
    }

    fn send_datagram(
        &self,
        data: &[u8],
        to: Option<Recipient>,
        mut descriptors: Vec<Arc<Description>>,
        nonblocking: bool,
        deadline: Option<Instant>,
    ) -> Res<usize> {
        let connected = to.is_none();
        let to = to.or_else(|| self.to.lock().clone()).ok_or(ENOTCONN)?;
        let inbox = match to {
            Recipient::Here(inbox) => inbox,
            Recipient::Elsewhere(..) if !descriptors.is_empty() => return Err(EINVAL),
            Recipient::Elsewhere(card, path) => {
                if connected && Card::of_live(&path) != Ok(card) {
                    return Err(ECONNREFUSED);
                }
                // The secret, since anyone may send to a port.
                let sealed = [&card.secret.to_be_bytes(), data].concat();
                let address = card.address();
                return self
                    .socket
                    .send(&sealed, Some(&address), Vec::new(), 0, nonblocking)
                    .map(|_| data.len());
            }
        };
        let inbox = inbox.upgrade().ok_or(ECONNREFUSED)?;
        loop {
            match inbox.put(data, &mut descriptors) {
                Ok(()) => return Ok(data.len()),
                Err(EAGAIN) if !nonblocking => block_on(&*inbox, POLLOUT, deadline)?,
                Err(errno) => return Err(errno),
            }
        }
    }

    fn receive_datagram(
        &self,
        out: &mut [u8],
        flags: c_int,
        nonblocking: bool,
        deadline: Option<Instant>,
    ) -> Res<Received> {
        loop {
            let peek = flags & MSG_PEEK != 0;
            if let Some(inbox) = self.inbox()
                && let Some(received) = inbox.take(out, peek)?
            {
                return Ok(received);
            }
            let mut sealed = vec![0; SECRET + out.len()];
            match self.socket.receive(&mut sealed, flags, true) {
                Err(EAGAIN) if !nonblocking => block_on(self, POLLIN, deadline)?,
                Err(errno) => return Err(errno),
                Ok(mut received) => {
                    let secret = self.bound.get().map(|bound| bound.card.secret);
                    let (theirs, data) = sealed[..received.len].split_at(SECRET.min(received.len));
                    if secret.is_some_and(|secret| secret.to_be_bytes() == theirs) {
                        fill(out, data)?;
                        received.len = data.len();
                        return Ok(received);
                    }
                    if peek {
                        // Out of the way of whatever is behind it.
                        self.socket.receive(&mut sealed, flags & !MSG_PEEK, true)?;
                    }
                }
            }
        }
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        let Some(bound) = self.bound.get() else {
            return;
        };
        if let Some(inbox) = &bound.inbox {
            with_inboxes(|inboxes| inboxes.remove(&bound.card.secret));
            with_paths(|paths| {
                // Unless another socket has the name by now.
                if paths
                    .get(&bound.path)
                    .is_some_and(|p| p.ptr_eq(&Arc::downgrade(inbox)))
                {
                    paths.remove(&bound.path);
                }
            });
            inbox.abandon();
        }
    }
}

impl Object for Named {
    fn readiness(&self) -> c_short {
        if self.socket.is_listening() {
            // First, as it resets the event that whoever comes sets again.
            let other = self.socket.readiness() & !(POLLIN | POLLRDNORM);
            let (_, any) = self.caller(false);
            return other | if any { POLLIN | POLLRDNORM } else { 0 };
        }
        let waiting = self
            .inbox()
            .is_some_and(|inbox| !inbox.channel.lock().messages.is_empty());
        let waiting = if waiting { POLLIN | POLLRDNORM } else { 0 };
        self.socket.readiness() | waiting
    }

    fn changes(&self) -> Changes<'_> {
        self.socket.changes()
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFSOCK | 0o777))
    }

    fn waiting(&self) -> Res<usize> {
        let first = self
            .inbox()
            .and_then(|inbox| Some(inbox.channel.lock().messages.front()?.data.len()));
        first.map_or_else(|| self.socket.waiting(), Ok)
    }
}

/// The state a socket goes through once.
enum State {
    Pair(End),
    Named(Named),
}

pub(crate) struct Local {
    kind: c_int,
    state: OnceLock<State>,
    /// The paths of this end and the other, as given.
    names: Mutex<[Vec<u8>; 2]>,
    listening: AtomicBool,
    timeouts: [AtomicI64; 2],
    unconnected: Watchers,
}

fn path_of(address: &[u8]) -> Res<(PathBuf, Vec<u8>)> {
    const PATH: usize = std::mem::offset_of!(sockaddr_un, sun_path);
    if family_of(address)? != AF_UNIX {
        return Err(EINVAL);
    }
    let path = address.get(PATH..).ok_or(EINVAL)?;
    let path = path.split(|&byte| byte == 0).next().unwrap_or_default();
    // An empty name is Linux's abstract namespace, which needs no file and has no
    // counterpart here.
    if path.is_empty() {
        return Err(EINVAL);
    }
    let path = std::ffi::CString::new(path).map_err(|_| EINVAL)?;
    // SAFETY: a NUL-terminated string.
    let host = unsafe { super::path::from_c(path.as_ptr()) }?;
    Ok((host, path.into_bytes()))
}

fn name_of(path: &[u8]) -> Vec<u8> {
    let mut out = raw(&(AF_UNIX as sa_family_t));
    if !path.is_empty() {
        out.extend_from_slice(path);
        out.push(0);
    }
    out
}

impl Local {
    fn with(kind: c_int, state: Option<State>) -> Self {
        let cell = OnceLock::new();
        if let Some(state) = state {
            let _ = cell.set(state);
        }
        Local {
            kind,
            state: cell,
            names: Default::default(),
            listening: AtomicBool::new(false),
            timeouts: Default::default(),
            unconnected: Watchers::new(),
        }
    }

    pub fn new(kind: c_int) -> Res<Self> {
        match kind {
            SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET => Ok(Self::with(kind, None)),
            _ => Err(ESOCKTNOSUPPORT),
        }
    }

    pub fn pair(kind: c_int) -> Res<(Self, Self)> {
        Self::new(kind)?;
        let (one, other) = (Arc::<Channel>::default(), Arc::<Channel>::default());
        let watchers = Arc::new(Watchers::new());
        let end = |incoming: &Arc<Channel>, outgoing: &Arc<Channel>| {
            Self::with(
                kind,
                Some(State::Pair(End {
                    incoming: Arc::clone(incoming),
                    outgoing: Arc::clone(outgoing),
                    watchers: Arc::clone(&watchers),
                })),
            )
        };
        Ok((end(&one, &other), end(&other, &one)))
    }

    fn stream(&self) -> bool {
        self.kind == SOCK_STREAM
    }

    fn names(&self) -> Held<std::sync::MutexGuard<'_, [Vec<u8>; 2]>> {
        self.names.lock()
    }

    fn named(&self) -> Option<&Named> {
        match self.state.get()? {
            State::Named(named) => Some(named),
            State::Pair(_) => None,
        }
    }

    fn deadline(&self, which: usize) -> Option<Instant> {
        match self.timeouts[which].load(Ordering::Relaxed) {
            0 => None,
            micros => Some(Instant::now() + Duration::from_micros(micros as u64)),
        }
    }

    /// Becomes a loopback socket, unless another thread just made it one.
    fn become_named(&self, named: Named) -> Res<&Named> {
        let _ = self.state.set(State::Named(named));
        self.unconnected.notify();
        self.named().ok_or(EINVAL)
    }

    /// A loopback socket of this one's kind. Boundaries survive a datagram only.
    fn loopback(&self) -> Res<Socket> {
        match self.kind {
            SOCK_SEQPACKET => Err(EPROTONOSUPPORT),
            kind => Socket::new(AF_INET, kind, 0),
        }
    }
}

impl Object for Local {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        self.receive(out, 0, nonblocking).map(|r| r.len)
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Res<usize> {
        self.send(data, None, Vec::new(), 0, nonblocking)
    }

    fn readiness(&self) -> c_short {
        match self.state.get() {
            Some(State::Pair(end)) => end.readiness(),
            Some(State::Named(named)) => named.readiness(),
            None => POLLOUT | POLLHUP,
        }
    }

    fn changes(&self) -> Changes<'_> {
        match self.state.get() {
            Some(State::Named(named)) => named.socket.changes(),
            Some(State::Pair(end)) => Changes {
                watchers: Some(&end.watchers),
                ..Default::default()
            },
            None => Changes {
                watchers: Some(&self.unconnected),
                ..Default::default()
            },
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFSOCK | 0o777))
    }

    fn as_endpoint(&self) -> Option<&dyn Endpoint> {
        Some(self)
    }

    fn waiting(&self) -> Res<usize> {
        match self.state.get() {
            Some(State::Pair(end)) => Ok(end.incoming.lock().bytes),
            Some(State::Named(named)) => named.waiting(),
            None => Ok(0),
        }
    }
}

impl Endpoint for Local {
    fn bind(&self, address: &[u8]) -> Res<()> {
        let (path, name) = path_of(address)?;
        let named = match self.state.get() {
            // One that has sent or connected already may still be given a name.
            Some(State::Named(named)) if self.kind == SOCK_DGRAM => named,
            Some(_) => return Err(EINVAL),
            None => self.become_named(Named::new(self.loopback()?, None))?,
        };
        if named.bound.get().is_some() {
            return Err(EINVAL);
        }
        let socket = &named.socket;
        let any = Card {
            port: 0,
            secret: 0,
            // SAFETY: it asks nothing of its caller.
            owner: unsafe { getpid() },
        };
        if self.kind == SOCK_DGRAM {
            // Windows discards what does not fit, where a Unix socket's sender waits.
            const ROOM: c_int = 4 << 20;
            socket.set_option(SOL_SOCKET, SO_RCVBUF, &raw(&ROOM))?;
        }
        // A name that was taken leaves the port, for the next to use.
        if from_raw::<sockaddr_in>(&socket.name()?).is_ok_and(|a| a.sin_port == 0) {
            socket.bind(&any.address())?;
        }
        let bound: sockaddr_in = from_raw(&socket.name()?)?;
        let mut secret = [0; 16];
        super::file::random_bytes(&mut secret)?;
        let card = Card {
            port: u16::from_be(bound.sin_port),
            secret: u128::from_ne_bytes(secret),
            ..any
        };
        let inbox = (self.kind == SOCK_DGRAM).then(|| {
            Arc::new(Inbox {
                channel: Channel::default(),
                watchers: Arc::clone(socket.watchers()),
                senders: Watchers::new(),
                file: OnceLock::new(),
            })
        });
        if let Some(inbox) = &inbox {
            with_inboxes(|inboxes| inboxes.insert(card.secret, Arc::downgrade(inbox)));
        }
        let file = card.write(&path).inspect_err(|_| {
            with_inboxes(|inboxes| inboxes.remove(&card.secret));
        })?;
        self.names()[0] = name;
        let file = match &inbox {
            None => Some(file),
            Some(inbox) => {
                let _ = inbox.file.set(file);
                if path.is_absolute() {
                    with_paths(|paths| paths.insert(path.clone(), Arc::downgrade(inbox)));
                }
                None
            }
        };
        let bound = Bound {
            card,
            _file: file,
            inbox,
            path,
        };
        named.bound.set(bound).map_err(|_| EINVAL)
    }

    fn connect(&self, address: &[u8], _nonblocking: bool) -> Res<()> {
        let (path, name) = path_of(address)?;
        if self.kind == SOCK_DGRAM {
            let to = Recipient::at(path)?;
            let named = match self.named() {
                Some(named) => named,
                None => self.become_named(Named::new(self.loopback()?, None))?,
            };
            *named.to.lock() = Some(to);
        } else {
            if self.state.get().is_some() {
                return Err(EISCONN);
            }
            let card = Card::of_live(&path)?;
            let socket = self.loopback()?;
            socket.set_option(super::socket::IPPROTO_TCP, TCP_NODELAY, &raw(&1))?;
            // Loopback connects at once or not at all, as a Unix socket does.
            socket.connect(&card.address(), false)?;
            socket
                .send(&greeting(&card), None, Vec::new(), MSG_NOSIGNAL, false)
                .map_err(|_| ECONNREFUSED)?;
            self.become_named(Named::new(socket, Some(card.owner)))?;
        }
        self.names()[1] = name;
        Ok(())
    }

    fn listen(&self, backlog: c_int) -> Res<()> {
        if self.kind == SOCK_DGRAM {
            return Err(EOPNOTSUPP);
        }
        let named = self.named().ok_or(EINVAL)?;
        named.socket.listen(backlog)?;
        self.listening.store(true, Ordering::Release);
        Ok(())
    }

    fn accept(&self, nonblocking: bool) -> Res<(Box<dyn Object>, Vec<u8>)> {
        let named = self.named().ok_or(EINVAL)?;
        if !named.socket.is_listening() {
            return Err(EINVAL);
        }
        let deadline = self.deadline(0);
        let (arrival, peer) = loop {
            match named.caller(true) {
                (Some(caller), _) => break caller,
                _ if nonblocking => return Err(EAGAIN),
                _ => block_on(self, POLLIN, deadline)?,
            }
        };
        let socket = named.socket.welcome(arrival)?;
        // Only a hint, which a peer that has closed may make fail.
        let _ = socket.set_option(super::socket::IPPROTO_TCP, TCP_NODELAY, &raw(&1));
        let accepted = Self::with(
            self.kind,
            Some(State::Named(Named::new(socket, Some(peer)))),
        );
        accepted.names()[0] = self.names()[0].clone();
        Ok((Box::new(accepted), name_of(&[])))
    }

    fn send(
        &self,
        data: &[u8],
        to: Option<&[u8]>,
        mut descriptors: Vec<Arc<Description>>,
        flags: c_int,
        nonblocking: bool,
    ) -> Res<usize> {
        let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
        let end = match self.state.get() {
            Some(State::Pair(end)) => end,
            state if self.kind == SOCK_DGRAM => {
                let to = to.map(|to| Recipient::at(path_of(to)?.0)).transpose()?;
                let named = match state {
                    Some(State::Named(named)) => named,
                    // An unbound datagram socket may still send.
                    _ if to.is_some() => self.become_named(Named::new(self.loopback()?, None))?,
                    _ => return Err(ENOTCONN),
                };
                return named.send_datagram(data, to, descriptors, nonblocking, self.deadline(1));
            }
            Some(State::Named(_)) if !descriptors.is_empty() => return Err(EINVAL),
            Some(State::Named(named)) => {
                return named
                    .socket
                    .send(data, None, Vec::new(), flags, nonblocking);
            }
            None => return Err(ENOTCONN),
        };
        let deadline = self.deadline(1);
        let mut done = 0;
        loop {
            match end.put(&data[done..], &mut descriptors, self.stream()) {
                Ok(len) => done += len,
                Err(EAGAIN) if done == 0 && nonblocking => return Err(EAGAIN),
                Err(EAGAIN) if nonblocking => return Ok(done),
                Err(EAGAIN) => match block_on(self, POLLOUT, deadline) {
                    Err(_) if done != 0 => return Ok(done),
                    waited => waited?,
                },
                Err(_) if done != 0 => return Ok(done),
                Err(errno) => {
                    if errno == EPIPE && flags & MSG_NOSIGNAL == 0 {
                        super::signal::raise_here(SIGPIPE);
                    }
                    return Err(errno);
                }
            }
            if done >= data.len() {
                return Ok(done);
            }
        }
    }

    fn receive(&self, out: &mut [u8], flags: c_int, nonblocking: bool) -> Res<Received> {
        let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
        let end = match self.state.get() {
            Some(State::Pair(end)) => end,
            Some(State::Named(named)) => {
                let mut received = match self.kind {
                    SOCK_DGRAM => {
                        named.receive_datagram(out, flags, nonblocking, self.deadline(0))?
                    }
                    _ => named.socket.receive(out, flags, nonblocking)?,
                };
                received.from = name_of(&[]);
                return Ok(received);
            }
            None if self.kind == SOCK_DGRAM && nonblocking => return Err(EAGAIN),
            None => return Err(EINVAL),
        };
        let deadline = self.deadline(0);
        let peek = flags & MSG_PEEK != 0;
        let mut received = Received::default();
        loop {
            match end.take(&mut out[received.len..], peek, self.stream()) {
                Ok(more) => {
                    let ended = more.len == 0;
                    received.len += more.len;
                    received.descriptors.extend(more.descriptors);
                    received.flags |= more.flags;
                    let whole = flags & MSG_WAITALL != 0 && !peek && self.stream();
                    if ended || !whole || received.len == out.len() {
                        return Ok(received);
                    }
                }
                Err(EAGAIN) if received.len == 0 && nonblocking => return Err(EAGAIN),
                Err(EAGAIN) if !nonblocking => match block_on(self, POLLIN, deadline) {
                    Err(_) if received.len != 0 => return Ok(received),
                    waited => waited?,
                },
                Err(_) if received.len != 0 => return Ok(received),
                Err(errno) => return Err(errno),
            }
        }
    }

    fn shutdown(&self, how: c_int) -> Res<()> {
        match self.state.get() {
            Some(State::Pair(end)) => {
                end.finish(how != SHUT_WR, how != super::socket::SHUT_RD);
                Ok(())
            }
            Some(State::Named(named)) => named.socket.shutdown(how),
            None => Err(ENOTCONN),
        }
    }

    fn name(&self) -> Res<Vec<u8>> {
        Ok(name_of(&self.names()[0]))
    }

    fn peer(&self) -> Res<Vec<u8>> {
        match self.state.get() {
            Some(State::Named(named)) if named.peer.is_none() && self.names()[1].is_empty() => {
                Err(ENOTCONN)
            }
            Some(_) => Ok(name_of(&self.names()[1])),
            None => Err(ENOTCONN),
        }
    }

    fn option(&self, level: c_int, name: c_int) -> Res<Vec<u8>> {
        if level != SOL_SOCKET {
            return Err(EOPNOTSUPP);
        }
        let value = match name {
            SO_TYPE => self.kind,
            SO_DOMAIN => AF_UNIX,
            SO_PROTOCOL | SO_ERROR | SO_PASSCRED | SO_BROADCAST | SO_KEEPALIVE | SO_OOBINLINE
            | SO_REUSEADDR | SO_REUSEPORT => 0,
            SO_ACCEPTCONN => c_int::from(self.listening.load(Ordering::Relaxed)),
            SO_SNDBUF | SO_RCVBUF => CAPACITY as c_int,
            SO_RCVLOWAT | SO_SNDLOWAT => 1,
            SO_LINGER => return Ok(raw(&[0, 0])),
            SO_PEERNAME => return self.peer(),
            SO_RCVTIMEO | SO_SNDTIMEO => {
                let which = usize::from(name == SO_SNDTIMEO);
                let micros = self.timeouts[which].load(Ordering::Relaxed);
                return Ok(raw(&timeval {
                    tv_sec: micros / 1_000_000,
                    tv_usec: micros % 1_000_000,
                }));
            }
            SO_PEERCRED => {
                let pid = match self.state.get() {
                    // SAFETY: it asks nothing of its caller.
                    Some(State::Pair(_)) => unsafe { getpid() },
                    Some(State::Named(named)) => named.peer.unwrap_or(0),
                    None => 0,
                };
                return Ok(raw(&ucred {
                    pid,
                    // SAFETY: it asks nothing of its caller.
                    uid: unsafe { getuid() },
                    gid: unsafe { getgid() },
                }));
            }
            _ => return Err(ENOPROTOOPT),
        };
        Ok(raw(&value))
    }

    fn set_option(&self, level: c_int, name: c_int, value: &[u8]) -> Res<()> {
        if level != SOL_SOCKET {
            return Err(EOPNOTSUPP);
        }
        match name {
            SO_RCVTIMEO | SO_SNDTIMEO => {
                let which = usize::from(name == SO_SNDTIMEO);
                let micros = super::socket::micros_of(value)?;
                self.timeouts[which].store(micros, Ordering::Relaxed);
                if let Some(named) = self.named() {
                    named.socket.set_option(level, name, value)?;
                }
                Ok(())
            }
            // None of these changes how a local socket behaves.
            SO_SNDBUF | SO_RCVBUF | SO_PASSCRED | SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE
            | SO_BROADCAST | SO_LINGER | SO_RCVLOWAT | SO_OOBINLINE | SO_TIMESTAMP => Ok(()),
            _ => Err(ENOPROTOOPT),
        }
    }
}
