//! `CATransaction`: nested groups of layer changes, one stack per thread.
//!
//! Layer changes here apply as they are made and nothing animates implicitly,
//! so a transaction only keeps its settings and the blocks it runs at commit.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;

use corefoundation::base::CFTypeRef;
use objc::object::Id;
use objc::sel::Sel;

use crate::define::class_methods;

/// `+animationDuration`'s default.
const DEFAULT_DURATION: f64 = 0.25;

/// One level of the stack. A setting left unset is the enclosing level's, as
/// Core Animation looks a key up from the innermost transaction outwards.
#[derive(Default)]
struct Transaction {
    /// Opened by a setter with nothing begun, rather than by `+begin`.
    implicit: bool,
    disable_actions: Option<bool>,
    duration: Option<f64>,
    /// A copied `void (^)(void)`, run when the transaction commits.
    completion: Option<Id>,
    /// Copied `void (^)(void)`s by [`Phase`], kept by the outermost level: a
    /// nested commit only hands its changes to the level around it.
    handlers: [VecDeque<Id>; PHASES],
    /// Its handlers are running, so a `+flush` from one leaves it alone.
    committing: bool,
}

/// `CATransactionPhase`: where in a commit a handler runs.
#[derive(Clone, Copy)]
enum Phase {
    PreLayout,
    PreCommit,
    PostCommit,
}

const PHASES: usize = 3;

/// Core Animation's place among the observers of a run loop.
const COMMIT_ORDER: i32 = 2_000_000;

thread_local! {
    /// Whether this thread's run loop commits its implicit transaction yet.
    static COMMITS_WITH_LOOP: Cell<bool> = const { Cell::new(false) };
    /// The innermost transaction last.
    static STACK: RefCell<Vec<Transaction>> = const { RefCell::new(Vec::new()) };
}

/// The innermost transaction, opening the implicit one if nothing is begun.
fn with_current<T>(f: impl FnOnce(&mut Transaction) -> T) -> T {
    if STACK.with(|stack| stack.borrow().is_empty()) {
        commit_with_the_run_loop();
    }
    STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        if stack.is_empty() {
            stack.push(Transaction {
                implicit: true,
                ..Transaction::default()
            });
        }
        f(stack.last_mut().expect("just pushed"))
    })
}

/// The innermost value of a setting, or `default` if no level set it.
fn lookup<T>(setting: impl Fn(&Transaction) -> Option<T>, default: T) -> T {
    STACK.with(|stack| {
        stack
            .borrow()
            .iter()
            .rev()
            .find_map(setting)
            .unwrap_or(default)
    })
}

unsafe extern "C" fn begin(_class: Id, _sel: Sel) {
    STACK.with(|stack| stack.borrow_mut().push(Transaction::default()));
}

/// Have this thread's run loop commit the implicit transaction each time it
/// is about to wait or return.
fn commit_with_the_run_loop() {
    use corefoundation::runloop;

    unsafe extern "C" fn observe(_observer: CFTypeRef, _activity: u32, _info: *mut c_void) {
        commit_implicit();
    }
    if COMMITS_WITH_LOOP.replace(true) {
        return;
    }
    let activities = runloop::activity::BEFORE_WAITING | runloop::activity::EXIT;
    let observer = runloop::new_observer(activities, true, COMMIT_ORDER, Some(observe), 0);
    runloop::current().add_observer(&observer, runloop::COMMON_MODES);
}

/// Call a copied `void (^)(void)` and release it.
fn run_block(block: Id) {
    // SAFETY: a block copied by the setter that took it, whose `invoke` takes
    // the block alone.
    unsafe {
        if let Some(invoke) = objc::block::invoke(block) {
            let f: unsafe extern "C" fn(Id) = std::mem::transmute(invoke);
            darwin::call_as_darwin!(f(block));
        }
    }
    objc::block::release(block);
}

/// Run the outermost transaction's handlers for `phase`, those one adds for
/// the same phase included.
fn run_handlers(phase: Phase) {
    let next = || {
        STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            stack.first_mut()?.handlers[phase as usize].pop_front()
        })
    };
    while let Some(block) = next() {
        run_block(block);
    }
}

/// Pop the innermost transaction and run its completion block, and around an
/// outermost one its commit handlers.
///
/// FIXME (ACCURACY): Core Animation runs a completion block once the
/// animations added inside its transaction finish; this runs it at commit.
fn commit_innermost() {
    let outermost = STACK.with(|stack| match stack.borrow_mut().as_mut_slice() {
        [only] => !std::mem::replace(&mut only.committing, true),
        _ => false,
    });
    if outermost {
        run_handlers(Phase::PreLayout);
        run_handlers(Phase::PreCommit);
    }
    let Some(mut done) = STACK.with(|stack| stack.borrow_mut().pop()) else {
        return;
    };
    let after = std::mem::take(&mut done.handlers[Phase::PostCommit as usize]);
    after.into_iter().chain(done.completion).for_each(run_block);
}

unsafe extern "C" fn commit(_class: Id, _sel: Sel) {
    commit_innermost();
}

/// `+flush`: commit the implicit transaction, unless an explicit one is open.
unsafe extern "C" fn flush(_class: Id, _sel: Sel) {
    commit_implicit();
}

/// `+addCommitHandler:forPhase:`. A phase there is not is ignored.
unsafe extern "C" fn add_commit_handler(_class: Id, _sel: Sel, block: Id, phase: u32) {
    let block = objc::block::copy(block);
    if block.is_null() {
        return;
    }
    // Opens the implicit transaction where there is none.
    with_current(|_| ());
    let refused =
        STACK.with(
            |stack| match stack.borrow_mut()[0].handlers.get_mut(phase as usize) {
                Some(handlers) => {
                    handlers.push_back(block);
                    None
                }
                None => Some(block),
            },
        );
    if let Some(block) = refused {
        objc::block::release(block);
    }
}

fn commit_implicit() {
    let only_implicit = STACK.with(
        |stack| matches!(stack.borrow().as_slice(), [only] if only.implicit && !only.committing),
    );
    if only_implicit {
        commit_innermost();
    }
}

unsafe extern "C" fn disable_actions(_class: Id, _sel: Sel) -> u8 {
    u8::from(lookup(|t| t.disable_actions, false))
}

unsafe extern "C" fn set_disable_actions(_class: Id, _sel: Sel, flag: u8) {
    with_current(|t| t.disable_actions = Some(flag != 0));
}

unsafe extern "C" fn animation_duration(_class: Id, _sel: Sel) -> f64 {
    lookup(|t| t.duration, DEFAULT_DURATION)
}

unsafe extern "C" fn set_animation_duration(_class: Id, _sel: Sel, duration: f64) {
    with_current(|t| t.duration = Some(duration));
}

/// `+setCompletionBlock:` replaces the transaction's block; nil clears it.
unsafe extern "C" fn set_completion_block(_class: Id, _sel: Sel, block: Id) {
    let block = Some(objc::block::copy(block)).filter(|block| !block.is_null());
    let replaced = with_current(|t| std::mem::replace(&mut t.completion, block));
    if let Some(replaced) = replaced {
        objc::block::release(replaced);
    }
}

pub(crate) fn install() {
    let class = objc::class::lookup(c"CATransaction").expect("declared before its methods");
    class_methods!(class, {
        "begin" => begin, c"v16@0:8";
        "commit" => commit, c"v16@0:8";
        "flush" => flush, c"v16@0:8";
        "disableActions" => disable_actions, c"c16@0:8";
        "setDisableActions:" => set_disable_actions, c"v20@0:8c16";
        "animationDuration" => animation_duration, c"d16@0:8";
        "setAnimationDuration:" => set_animation_duration, c"v24@0:8d16";
        "setCompletionBlock:" => set_completion_block, c"v24@0:8@?16";
        "addCommitHandler:forPhase:" => add_commit_handler, c"v28@0:8@?16I24";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nested_transaction_inherits_settings_until_it_sets_its_own() {
        // SAFETY: class methods that ignore their receiver.
        unsafe {
            let none = std::ptr::null_mut();
            let sel = objc::sel::get("t");
            begin(none, sel);
            set_disable_actions(none, sel, 1);
            begin(none, sel);
            assert_eq!(disable_actions(none, sel), 1);
            assert_eq!(animation_duration(none, sel), DEFAULT_DURATION);
            set_disable_actions(none, sel, 0);
            assert_eq!(disable_actions(none, sel), 0);
            commit(none, sel);
            assert_eq!(disable_actions(none, sel), 1);
            commit(none, sel);
            assert_eq!(disable_actions(none, sel), 0);
        }
    }

    #[test]
    fn flush_leaves_an_explicit_transaction_open() {
        // SAFETY: class methods that ignore their receiver.
        unsafe {
            let none = std::ptr::null_mut();
            let sel = objc::sel::get("t");
            begin(none, sel);
            set_disable_actions(none, sel, 1);
            flush(none, sel);
            assert_eq!(disable_actions(none, sel), 1);
            commit(none, sel);
            set_disable_actions(none, sel, 1);
            flush(none, sel);
            assert_eq!(disable_actions(none, sel), 0);
        }
    }

    /// A block with nothing captured, as the compiler lays a global one out.
    #[repr(C)]
    struct Block {
        isa: u64,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(*const Block),
        descriptor: *const [usize; 2],
    }

    #[test]
    fn commit_handlers_run_in_phase_order_when_the_outermost_level_commits() {
        const GLOBAL: i32 = 1 << 28;
        static DESCRIPTOR: [usize; 2] = [0, size_of::<Block>()];
        thread_local! {
            static RAN: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        }
        fn ran(name: &'static str) {
            RAN.with(|ran| ran.borrow_mut().push(name));
        }
        unsafe extern "C" fn layout(_: *const Block) {
            ran("layout");
        }
        unsafe extern "C" fn before(_: *const Block) {
            ran("before");
        }
        unsafe extern "C" fn after(_: *const Block) {
            ran("after");
        }
        objc::bootstrap();
        let isa = objc::class::lookup(c"__NSGlobalBlock__")
            .map(|class| objc::class::ptr(class) as u64)
            .expect("registered by `objc::block`");
        let block = |invoke| Block {
            isa,
            flags: GLOBAL,
            reserved: 0,
            invoke,
            descriptor: &raw const DESCRIPTOR,
        };
        let (layout, before, after) = (block(layout), block(before), block(after));
        // SAFETY: class methods that ignore their receiver, and blocks that
        // outlive the commit.
        unsafe {
            let none = std::ptr::null_mut();
            let sel = objc::sel::get("t");
            begin(none, sel);
            begin(none, sel);
            for (block, phase) in [
                (&after, Phase::PostCommit),
                (&before, Phase::PreCommit),
                (&layout, Phase::PreLayout),
            ] {
                add_commit_handler(none, sel, (&raw const *block) as Id, phase as u32);
            }
            commit(none, sel);
            assert!(RAN.with(|ran| ran.borrow().is_empty()), "a nested commit");
            commit(none, sel);
        }
        assert_eq!(RAN.take(), ["layout", "before", "after"]);
    }
}
