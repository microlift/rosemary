//! Quartz event-source values and ownership, separate from delivered events.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use corefoundation::base::{self, CFTypeRef};
use objc::class::Class;

const PRIVATE_STATE: i32 = -1;
const COMBINED_STATE: i32 = 0;
const HID_STATE: i32 = 1;
const DEFAULT_INTERVAL: f64 = 0.25;
static PRIVATE_STATES: Mutex<BTreeMap<i32, u32>> = Mutex::new(BTreeMap::new());

#[repr(C)]
struct Source {
    isa: *const Class,
    state: i32,
    interval: AtomicU64,
}

fn class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLASS.get_or_init(|| {
        objc::class::ptr(base::register(
            c"__NSCFType_CGEventSource",
            None,
            size_of::<Source>(),
            true,
        )) as usize
    });
    // SAFETY: the registered class lives for the process.
    unsafe { objc::class::from_ptr(ptr as *const Class).expect("event source class") }
}

unsafe fn body<'a>(source: CFTypeRef) -> Option<&'a Source> {
    // SAFETY: the caller supplies null or a live CoreFoundation object.
    unsafe { base::is_kind_of(source, class()) }.then(|| {
        // SAFETY: instances of this class have the declared Source layout.
        unsafe { &*source.cast::<Source>() }
    })
}

/// `CGEventSourceRef CGEventSourceCreate(CGEventSourceStateID)`.
#[allow(non_snake_case)]
pub extern "C" fn CGEventSourceCreate(state: i32) -> CFTypeRef {
    let pid = std::process::id();
    let state = match state {
        COMBINED_STATE | HID_STATE => state,
        PRIVATE_STATE => {
            let mut states = PRIVATE_STATES.lock().unwrap_or_else(|e| e.into_inner());
            let Some(id) = states
                .last_key_value()
                .map_or(Some(HID_STATE + 1), |(&id, _)| id.checked_add(1))
            else {
                return std::ptr::null();
            };
            // FIXME (ACCURACY): private input state has no WindowServer backend.
            states.insert(id, pid);
            id
        }
        id => {
            if PRIVATE_STATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                != Some(&pid)
            {
                return std::ptr::null();
            }
            id
        }
    };
    // SAFETY: class() registers Source's layout; allocate initializes isa.
    let source: *mut Source = unsafe { base::allocate(class()) };
    if source.is_null() {
        return std::ptr::null();
    }
    // SAFETY: the remaining fields are uninitialized, privately owned storage.
    unsafe {
        std::ptr::addr_of_mut!((*source).state).write(state);
        std::ptr::addr_of_mut!((*source).interval)
            .write(AtomicU64::new(DEFAULT_INTERVAL.to_bits()));
    }
    source.cast()
}

/// `void CGEventSourceSetLocalEventsSuppressionInterval(CGEventSourceRef, double)`.
#[allow(non_snake_case)]
pub unsafe extern "C" fn CGEventSourceSetLocalEventsSuppressionInterval(
    source: CFTypeRef,
    interval: f64,
) {
    let source = unsafe { body(source) };
    if source.is_none_or(|s| s.state == COMBINED_STATE) {
        // SAFETY: the legacy API takes only a time interval.
        unsafe { crate::screen::CGSetLocalEventsSuppressionInterval(interval) };
    }
    if let Some(source) = source {
        // SkyLight's MAXSD preserves the input's NaN and signed zero.
        let interval = if interval < 0.0 { 0.0 } else { interval };
        source.interval.store(interval.to_bits(), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_sources_own_independent_suppression_intervals() {
        let first = CGEventSourceCreate(HID_STATE);
        let other = CGEventSourceCreate(HID_STATE);
        assert!(!first.is_null());
        assert!(!other.is_null());
        assert_ne!(first, other);
        // SAFETY: both sources are owned by this test.
        unsafe {
            CGEventSourceSetLocalEventsSuppressionInterval(first, -1.0);
            let first_interval = body(first).unwrap().interval.load(Ordering::Relaxed);
            let other_interval = body(other).unwrap().interval.load(Ordering::Relaxed);
            assert_eq!(f64::from_bits(first_interval), 0.0);
            assert_eq!(f64::from_bits(other_interval), DEFAULT_INTERVAL);
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(other);
        }
        assert!(CGEventSourceCreate(-2).is_null());
    }
}
