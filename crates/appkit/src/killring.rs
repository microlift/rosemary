//! The kill ring: what the Emacs-style deletions of a text view cut, and yank
//! puts back. WebKit's editor shares it with AppKit's own.
//!
//! FIXME (ACCURACY): one entry, where macOS keeps as many as the user's
//! `NSTextKillRingSize` says; one is its default.
#![allow(non_snake_case)]

use std::sync::{Mutex, MutexGuard};

use objc::object::Id;

#[derive(Default)]
struct Ring {
    text: String,
    /// Whether the next deletion replaces the entry rather than extending it.
    fresh: bool,
}

fn ring() -> MutexGuard<'static, Ring> {
    static RING: Mutex<Ring> = Mutex::new(Ring {
        text: String::new(),
        fresh: true,
    });
    RING.lock().unwrap_or_else(|e| e.into_inner())
}

extern "C" fn initialize() {}

extern "C" fn new_sequence() {
    ring().fresh = true;
}

/// # Safety
///
/// `text` is an NSString or nil.
unsafe extern "C" fn append(text: Id) {
    if text.is_null() {
        return;
    }
    // SAFETY: the caller's string.
    let text = unsafe { foundation::string::bytes(text) };
    let mut ring = ring();
    if std::mem::take(&mut ring.fresh) {
        ring.text.clear();
    }
    ring.text.push_str(&String::from_utf8_lossy(&text));
}

extern "C" fn yank() -> Id {
    let text = ring().text.clone();
    objc::arc::autorelease(foundation::string::from_str(&text))
}

/// A yank ends the run of deletions.
extern "C" fn set_yanked() {
    ring().fresh = true;
}

exports::exports! {
    functions {
        "_NSInitializeKillRing" => initialize,
        "_NSNewKillRingSequence" => new_sequence,
        "_NSAppendToKillRing" => append,
        "_NSYankFromKillRing" => yank,
        "_NSSetKillRingToYankedState" => set_yanked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletions_in_a_row_are_yanked_together() {
        foundation::bootstrap();
        let cut = |text| {
            let text = foundation::string::from_str(text);
            // SAFETY: a live string.
            unsafe { append(text) };
            objc::arc::release(text);
        };
        // SAFETY: a live string.
        let yanked = || unsafe { foundation::string::bytes(yank()) };
        objc::arc::pool_push();
        new_sequence();
        cut("one");
        cut(" two");
        assert_eq!(yanked(), b"one two");
        set_yanked();
        cut("three");
        assert_eq!(yanked(), b"three");
    }
}
