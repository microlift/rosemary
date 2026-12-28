//! `epoll`: descriptors watched together, for being ready or for becoming so.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use super::errno::{Res, returning, status};
use super::fd::{Changes, Description, Object, get, open_object};
use super::lock::{Deferred, Mutex};
use super::poll::{News, UNASKED, Watchers, Woken, news_of, sleep_on};
use super::*;

const EPOLLONESHOT: u32 = 1 << 30;

/// Linux's, packed as it is on x86-64.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, packed)]
pub struct epoll_event {
    pub events: u32,
    pub u64: u64,
}

struct Entry {
    /// Closing the last descriptor of it ends the watch.
    description: Weak<Description>,
    events: u32,
    data: u64,
    /// What held when this was last looked at, and what there was news of, to tell an
    /// edge by.
    held: c_short,
    seen: News,
}

impl Entry {
    /// What to report of `object` now, and what to remember if it is reported.
    ///
    /// FIXME (ACCURACY): an edge is also reported for news the other direction of a
    /// socket pair had while this one was ready.
    fn look(&self, object: &dyn Object) -> (c_short, c_short, News) {
        if self.events & !(EPOLLET as u32 | EPOLLONESHOT) == 0 {
            return (0, self.held, self.seen);
        }
        if object.as_endpoint().is_some() {
            // Finds what Windows has to say, and so counts it before it is compared.
            object.readiness();
        }
        // Before `readiness`, so that news since is reported again and not lost.
        let news = object.changes().watchers.map_or([0; 2], Watchers::news);
        let holds = object.readiness() & (self.events as c_short | UNASKED);
        let report = match self.events & EPOLLET as u32 {
            0 => holds,
            _ => holds & !self.held | news_of(holds, self.seen, news),
        };
        (report, holds, news)
    }
}

/// An entry is one descriptor of one description, by its address.
type Key = (c_int, usize);

#[derive(Default)]
struct Entries {
    of: BTreeMap<Key, Entry>,
    /// The entry last reported, after which the next look starts: with more ready than
    /// a caller takes, each gets its turn.
    last: Option<Key>,
}

#[derive(Default)]
pub(crate) struct Poller {
    entries: Mutex<Entries>,
    watchers: Watchers,
}

fn key(fd: c_int, description: &Arc<Description>) -> Key {
    (fd, Arc::as_ptr(description).addr())
}

impl Poller {
    fn control(&self, operation: c_int, fd: c_int, event: Option<epoll_event>) -> Res<()> {
        let description = get(fd)?;
        if description
            .object
            .as_poller()
            .is_some_and(|p| std::ptr::eq(p, self))
        {
            return Err(EINVAL);
        }
        let key = key(fd, &description);
        let mut entries = self.entries.lock();
        let exists = entries.of.contains_key(&key);
        match (operation, exists) {
            (EPOLL_CTL_ADD, true) => return Err(EEXIST),
            (EPOLL_CTL_MOD | EPOLL_CTL_DEL, false) => return Err(ENOENT),
            (EPOLL_CTL_DEL, true) => {
                entries.of.remove(&key);
            }
            (EPOLL_CTL_ADD | EPOLL_CTL_MOD, _) => {
                let regular = |s: stat| matches!(s.st_mode & S_IFMT, S_IFREG | S_IFDIR);
                if description.object.as_file().is_some()
                    && description.object.stat().is_ok_and(regular)
                {
                    return Err(EPERM);
                }
                let event = event.ok_or(EFAULT)?;
                entries.of.insert(
                    key,
                    Entry {
                        description: Arc::downgrade(&description),
                        events: event.events,
                        data: event.u64,
                        held: 0,
                        seen: [0; 2],
                    },
                );
            }
            _ => return Err(EINVAL),
        }
        drop(entries);
        self.watchers.notify_of(POLLIN);
        Ok(())
    }

    /// The descriptions still open, forgetting the rest.
    fn open(&self) -> Vec<Arc<Description>> {
        let mut open = Vec::new();
        self.entries.lock().of.retain(|_, entry| {
            let description = entry.description.upgrade();
            let keep = description.is_some();
            open.extend(description);
            keep
        });
        open
    }

    /// Up to `room` events, which are then no longer news.
    fn take(&self, room: usize) -> Vec<epoll_event> {
        let mut entries = self.entries.lock();
        let Entries { of, last } = &mut *entries;
        let after = last.unwrap_or((c_int::MIN, 0));
        let order: Vec<Key> = of
            .keys()
            .filter(|&&key| key > after)
            .chain(of.keys().filter(|&&key| key <= after))
            .copied()
            .collect();
        let mut out = Vec::new();
        for key in order {
            if out.len() == room {
                break;
            }
            let entry = of.get_mut(&key).expect("a key just listed");
            let Some(description) = entry.description.upgrade() else {
                continue;
            };
            let (report, held, seen) = entry.look(&*description.object);
            entry.held = held;
            if report == 0 {
                continue;
            }
            entry.seen = seen;
            out.push(epoll_event {
                events: report as u16 as u32,
                u64: entry.data,
            });
            if entry.events & EPOLLONESHOT != 0 {
                entry.events = EPOLLONESHOT;
            }
            *last = Some(key);
        }
        out
    }

    fn wait(&self, room: usize, deadline: Option<Instant>) -> Res<Vec<epoll_event>> {
        let _deferred = Deferred::new();
        let look = || Some(self.take(room)).filter(|found| !found.is_empty());
        loop {
            // `sleep_on` holds the descriptions only for as long as nothing changes, so
            // that one closed meanwhile is let go.
            let this = std::iter::once(self as &dyn Object);
            match sleep_on(this, deadline, false, look)? {
                Woken::Found(found) => return Ok(found),
                Woken::Changed => {}
                Woken::TimedOut => return Ok(Vec::new()),
            }
        }
    }
}

impl Object for Poller {
    fn readiness(&self) -> c_short {
        let ready = self.entries.lock().of.values().any(|entry| {
            let description = entry.description.upgrade();
            description.is_some_and(|d| entry.look(&*d.object).0 != 0)
        });
        if ready { POLLIN | POLLRDNORM } else { 0 }
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.watchers),
            ..Default::default()
        }
    }

    fn parts(&self) -> Vec<Arc<Description>> {
        let mut out = Vec::new();
        for description in self.open() {
            out.extend(description.object.parts());
            out.push(description);
        }
        out
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(0o600))
    }

    fn as_poller(&self) -> Option<&Poller> {
        Some(self)
    }
}

pub unsafe extern "C" fn epoll_create1(flags: c_int) -> c_int {
    returning(
        match flags & !EPOLL_CLOEXEC {
            0 => open_object(Poller::default(), O_RDWR | flags),
            _ => Err(EINVAL),
        },
        -1,
    )
}

pub unsafe extern "C" fn epoll_ctl(
    epoll: c_int,
    operation: c_int,
    fd: c_int,
    event: *mut epoll_event,
) -> c_int {
    status(get(epoll).and_then(|d| {
        let poller = d.object.as_poller().ok_or(EINVAL)?;
        // SAFETY: the caller's object, or null.
        let event = (!event.is_null()).then(|| unsafe { event.read() });
        poller.control(operation, fd, event)
    }))
}

pub unsafe extern "C" fn epoll_wait(
    epoll: c_int,
    out: *mut epoll_event,
    room: c_int,
    timeout: c_int,
) -> c_int {
    let deadline = u64::try_from(timeout)
        .ok()
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let result = get(epoll).and_then(|d| {
        let poller = d.object.as_poller().ok_or(EINVAL)?;
        let room = usize::try_from(room)
            .ok()
            .filter(|&n| n > 0)
            .ok_or(EINVAL)?;
        let found = poller.wait(room, deadline)?;
        // SAFETY: the caller's array of `room`.
        unsafe { std::ptr::copy_nonoverlapping(found.as_ptr(), out, found.len()) };
        Ok(found.len() as c_int)
    });
    returning(result, -1)
}
