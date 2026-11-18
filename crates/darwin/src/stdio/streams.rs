//! Stable FILE slots: closing releases a slot, not its public storage.

use std::sync::Mutex;

use super::{Extra, File, Locked, SF, Sbuf, State};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Reserved,
    Live,
}

struct Slot {
    file: usize,
    state: SlotState,
}

struct Registry {
    standard: [SlotState; 3],
    dynamic: Vec<Slot>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    standard: [SlotState::Live; 3],
    dynamic: Vec::new(),
});

fn standard(index: usize) -> *mut File {
    SF.0.get().cast::<File>().wrapping_add(index)
}

impl Registry {
    fn state(&mut self, file: *mut File) -> &mut SlotState {
        if let Some(index) = (0..3).find(|&i| standard(i) == file) {
            return &mut self.standard[index];
        }
        &mut self
            .dynamic
            .iter_mut()
            .find(|slot| slot.file == file as usize)
            .expect("stdio slot belongs to the registry")
            .state
    }

    fn reserve(&mut self) -> Option<*mut File> {
        if let Some(index) = self
            .standard
            .iter()
            .position(|state| *state == SlotState::Free)
        {
            self.standard[index] = SlotState::Reserved;
            return Some(standard(index));
        }
        let slot = self
            .dynamic
            .iter_mut()
            .find(|slot| slot.state == SlotState::Free)?;
        slot.state = SlotState::Reserved;
        Some(slot.file as *mut File)
    }
}

fn new_slot() -> *mut File {
    let extra = Box::into_raw(Box::new(Extra::new()));
    Box::into_raw(Box::new(File {
        p: std::ptr::null_mut(),
        r: 0,
        w: 0,
        flags: 0,
        file: -1,
        bf: Sbuf::EMPTY,
        lbfsize: 0,
        cookie: std::ptr::null_mut(),
        close: None,
        read: None,
        seek: None,
        write: None,
        ub: Sbuf::EMPTY,
        extra,
        ur: 0,
        ubuf: [0; 3],
        nbuf: [0; 1],
        lb: Sbuf::EMPTY,
        blksize: 0,
        offset: 0,
    }))
}

/// Reserve and lock a reset slot. The constructor publishes it when ready.
pub(crate) fn allocate() -> (*mut File, Locked) {
    let found = REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).reserve();
    let file = found.unwrap_or_else(|| {
        let file = new_slot();
        REGISTRY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dynamic
            .push(Slot {
                file: file as usize,
                state: SlotState::Reserved,
            });
        file
    });
    // SAFETY: slots and their extra state live for the process; reuse is locked.
    unsafe {
        let guard = Locked::new(file);
        // Keep the extra pointer fixed so old snapshots can always take its lock.
        let offset = std::mem::offset_of!(File, extra);
        std::ptr::write_bytes(file.cast::<u8>(), 0, offset);
        let after = offset + size_of::<*mut Extra>();
        std::ptr::write_bytes(file.cast::<u8>().add(after), 0, size_of::<File>() - after);
        (*file).file = -1;
        *(*(*file).extra).state.get() = State::new();
        (file, guard)
    }
}

pub(crate) fn publish(file: *mut File) {
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let state = registry.state(file);
    assert!(*state == SlotState::Reserved);
    *state = SlotState::Live;
}

/// # Safety
///
/// The stream was closed and its lock retired before returning the slot.
pub(crate) unsafe fn release(file: *mut File) {
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    *registry.state(file) = SlotState::Free;
}

pub(crate) fn every_stream() -> Vec<*mut File> {
    let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut files: Vec<_> = registry
        .standard
        .iter()
        .enumerate()
        .filter(|(_, state)| **state == SlotState::Live)
        .map(|(index, _)| standard(index))
        .collect();
    files.extend(
        registry
            .dynamic
            .iter()
            .filter(|slot| slot.state == SlotState::Live)
            .map(|slot| slot.file as *mut File),
    );
    files
}
