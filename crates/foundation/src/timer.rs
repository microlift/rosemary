use std::ffi::c_void;
use std::sync::Arc;

use corefoundation::runloop::{self, RunLoop};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};

/// Seconds between Apple's epoch, 2001-01-01, and the Unix one.
pub(crate) const UNIX_TO_REFERENCE: f64 = 978_307_200.0;

#[repr(C)]
pub struct Date {
    isa: *const c_void,
    /// Seconds since Apple's reference date.
    interval: f64,
}

#[repr(C)]
pub struct Timer {
    isa: *const c_void,
    /// Unretained, as Apple's is *not* - a scheduled timer retains its target.
    /// Retained here for the same reason: a target released while the timer is
    /// still scheduled would be messaged after it had gone.
    target: Id,
    user_info: Id,
    /// The run loop timer this one drives, kept as a raw `Arc` so the object can
    /// own it across the C boundary.
    timer: *const c_void,
    selector: Sel,
    interval: f64,
    repeats: usize,
    passes_timer: usize,
    /// A copied `void (^)(NSTimer *)`, which fires in place of the selector;
    /// held for the timer's life, as its target is.
    block: Id,
    /// The loops and modes it is on, a boxed [`Places`], or null for none.
    places: *mut Places,
}

type Places = Vec<(Arc<RunLoop>, String)>;

pub const DATE_INSTANCE_SIZE: usize = size_of::<Date>();
pub const TIMER_INSTANCE_SIZE: usize = size_of::<Timer>();

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
        - UNIX_TO_REFERENCE
}

/// A date object for `interval` seconds since the reference date, autoreleased.
pub fn date(interval: f64) -> Id {
    objc::arc::autorelease(make_date(interval))
}

/// A date object for `interval` seconds since the reference date, retained.
fn make_date(interval: f64) -> Id {
    let class = objc::class::lookup(c"NSDate").expect("registered by this module");
    // SAFETY: `Date` is the layout the class was registered with.
    let object = unsafe { corefoundation::base::allocate::<Date>(class) };
    // SAFETY: freshly allocated.
    unsafe { (*object).interval = interval };
    object as Id
}

/// A date object for a Unix timestamp, autoreleased.
pub fn date_since_1970(seconds: f64) -> Id {
    date(seconds - UNIX_TO_REFERENCE)
}

/// The Unix timestamp of an `NSDate`, or `None` for anything else.
///
/// Type-checked, because the caller is reading a value a guest put in a
/// dictionary: reading another class's second word as an interval is a date
/// with no relation to the one that was stored.
pub fn interval_since_1970(object: Id) -> Option<f64> {
    let class = objc::class::lookup(c"NSDate")?;
    // SAFETY: null or an object this runtime allocated.
    unsafe { corefoundation::base::is_kind_of(object as corefoundation::base::CFTypeRef, class) }
        .then(|| date_of(object) + UNIX_TO_REFERENCE)
}

fn date_of(receiver: Id) -> f64 {
    // SAFETY: a date of this module's.
    unsafe { (*(receiver as *const Date)).interval }
}

/// Immutable, so a copy is the same date.
unsafe extern "C" fn date_copy_with_zone(receiver: Id, _sel: Sel, _zone: *const ()) -> Id {
    objc::arc::retain(receiver)
}

unsafe extern "C" fn date_now(_class: Id, _sel: Sel) -> Id {
    date(now())
}

unsafe extern "C" fn distant_future(_class: Id, _sel: Sel) -> Id {
    // Apple's is about ten thousand years out. The exact value is not the
    // interface; being past every deadline a program computes is.
    date(now() + 3600.0 * 24.0 * 365.0 * 10_000.0)
}

unsafe extern "C" fn distant_past(_class: Id, _sel: Sel) -> Id {
    date(now() - 3600.0 * 24.0 * 365.0 * 10_000.0)
}

unsafe extern "C" fn date_with_interval_since_now(_class: Id, _sel: Sel, seconds: f64) -> Id {
    date(now() + seconds)
}

/// `+dateWithTimeIntervalSince1970:`, which is the one a program building a
/// date out of a server timestamp uses.
unsafe extern "C" fn date_with_interval_since_1970(_class: Id, _sel: Sel, seconds: f64) -> Id {
    date_since_1970(seconds)
}

/// `+dateWithTimeIntervalSinceReferenceDate:`, the same constructor in Apple's
/// own epoch.
unsafe extern "C" fn date_with_interval_since_reference(_class: Id, _sel: Sel, seconds: f64) -> Id {
    date(seconds)
}

/// `-dateByAddingTimeInterval:`, the one arithmetic method on a date.
///
/// A new object rather than a mutation: `NSDate` is immutable, and a caller
/// that got its own receiver back with a moved interval would find every date
/// it had kept a reference to had moved with it.
unsafe extern "C" fn date_by_adding_interval(receiver: Id, _sel: Sel, seconds: f64) -> Id {
    date(date_of(receiver) + seconds)
}

/// `-compare:`, which answers `NSComparisonResult`: -1, 0 or 1, in that
/// numbering and no other. A caller sorts with it and branches on the sign.
///
/// Two dates that are equal to the microsecond are equal here, because a date
/// *is* its interval - there is nothing else to break a tie with.
unsafe extern "C" fn compare(receiver: Id, _sel: Sel, other: Id) -> isize {
    let (mine, theirs) = (date_of(receiver), date_of(other));
    match mine.partial_cmp(&theirs) {
        Some(std::cmp::Ordering::Less) => -1,
        Some(std::cmp::Ordering::Greater) => 1,
        // Equal, and also the answer for a NaN interval: `NSOrderedSame` is the
        // only one of the three that does not claim an order that is not there.
        _ => 0,
    }
}

unsafe extern "C" fn is_equal_to_date(receiver: Id, _sel: Sel, other: Id) -> u8 {
    u8::from(date_of(receiver) == date_of(other))
}

/// `-earlierDate:` and `-laterDate:`, which answer with *one of the two
/// receivers* rather than a new date - a caller compares the answer against its
/// own pointer.
unsafe extern "C" fn earlier_date(receiver: Id, _sel: Sel, other: Id) -> Id {
    match date_of(receiver) <= date_of(other) {
        true => receiver,
        false => other,
    }
}

unsafe extern "C" fn later_date(receiver: Id, _sel: Sel, other: Id) -> Id {
    match date_of(receiver) >= date_of(other) {
        true => receiver,
        false => other,
    }
}

/// `+[NSDate timeIntervalSinceReferenceDate]`: the current time, no object.
unsafe extern "C" fn class_time_interval_since_reference(_class: Id, _sel: Sel) -> f64 {
    now()
}

unsafe extern "C" fn time_interval_since_reference(receiver: Id, _sel: Sel) -> f64 {
    date_of(receiver)
}

unsafe extern "C" fn time_interval_since_now(receiver: Id, _sel: Sel) -> f64 {
    date_of(receiver) - now()
}

unsafe extern "C" fn time_interval_since_date(receiver: Id, _sel: Sel, other: Id) -> f64 {
    date_of(receiver) - date_of(other)
}

unsafe extern "C" fn time_interval_since_1970(receiver: Id, _sel: Sel) -> f64 {
    date_of(receiver) + UNIX_TO_REFERENCE
}

fn timer_of<'a>(receiver: Id) -> &'a mut Timer {
    // SAFETY: a timer of this module's.
    unsafe { &mut *(receiver as *mut Timer) }
}

/// Every scheduled timer, so the run loop's `info` word can find its object.
///
/// The `info` is the timer object's address, and the entry keeps the object
/// alive: a program is entitled to schedule a timer and drop its own reference,
/// which is why `-invalidate` is the documented way to stop one.
static SCHEDULED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// One turn of a timer, holding it throughout: the action may invalidate it,
/// which drops what may be the last reference before this is done with it.
unsafe extern "C" fn fire(_timer: *const c_void, info: *mut c_void) {
    let object = objc::arc::retain(info as Id);
    // SAFETY: a timer, retained above.
    unsafe { fire_held(object) };
    objc::arc::release(object);
}

/// Send the selector to the target, or call the block.
///
/// # Safety
///
/// `object` is a live timer of this module's.
unsafe fn fire_held(object: Id) {
    let (target, selector, repeats, user_info, passes_timer, block) = {
        let timer = timer_of(object);
        (
            timer.target,
            timer.selector,
            timer.repeats,
            timer.user_info,
            timer.passes_timer,
            timer.block,
        )
    };
    if !block.is_null() {
        // SAFETY: a copied `void (^)(NSTimer *)`.
        unsafe { crate::block::call_with(block, object) };
        if repeats == 0 {
            // SAFETY: `-invalidate` is `void (id, SEL)`.
            unsafe { invalidate(object, objc::sel::get("invalidate")) };
        }
        return;
    }
    if target.is_null() || selector.is_null() {
        return;
    }
    // SAFETY: a live object this runtime allocated.
    let method = unsafe { objc::object::class_of(target) }.and_then(|c| c.method(selector));
    let Some(method) = method else {
        // A target that does not answer is the program's error, and Apple
        // raises. Named rather than silent: a timer that fires into nothing is
        // a frame loop that does not run, which is what this whole module
        // exists to stop happening quietly.
        objc::fail!(
            "-[NSTimer fire]: the target does not respond to the selector it was scheduled with"
        );
    };
    // SAFETY: a timer action takes the timer, while delayed performing takes
    // the object supplied by its caller. Both are `void (id, SEL, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) = std::mem::transmute(method.implementation());
        f(
            target,
            selector,
            if passes_timer != 0 { object } else { user_info },
        );
    }
    if repeats == 0 {
        // SAFETY: `-invalidate` is `void (id, SEL)`.
        unsafe { invalidate(object, objc::sel::get("invalidate")) };
    }
}

/// Build a timer object, scheduling it on the calling thread's loop if asked.
fn make(
    interval: f64,
    target: Id,
    selector: Sel,
    user_info: Id,
    repeats: bool,
    schedule: bool,
    passes_timer: bool,
) -> Id {
    let class = objc::class::lookup(c"NSTimer").expect("registered by this module");
    // SAFETY: `Timer` is the layout the class was registered with.
    let object = unsafe { corefoundation::base::allocate::<Timer>(class) };
    // A zero or negative interval is Apple's "as soon as possible", and a run
    // loop timer with one would fire in a tight loop; a tenth of a millisecond
    // is the smallest this tree will ask the loop for.
    let interval = interval.max(0.0001);
    // SAFETY: freshly allocated; every field is written before it is read.
    unsafe {
        (*object).target = objc::arc::retain(target);
        (*object).user_info = objc::arc::retain(user_info);
        (*object).selector = selector;
        (*object).interval = interval;
        (*object).repeats = repeats as usize;
        (*object).passes_timer = passes_timer as usize;
        (*object).block = std::ptr::null_mut();
        (*object).timer = std::ptr::null();
        (*object).places = std::ptr::null_mut();
    }
    let object = object as Id;
    if schedule {
        schedule_on(object, &runloop::current(), runloop::DEFAULT_MODE);
    }
    objc::arc::autorelease(object)
}

/// Put a timer on `run_loop` in `mode`, beside any place it is already on.
fn schedule_on(object: Id, run_loop: &Arc<RunLoop>, mode: &str) {
    let timer = timer_of(object);
    if timer.timer.is_null() {
        let interval = std::time::Duration::from_secs_f64(timer.interval);
        let repeat = (timer.repeats != 0).then_some(interval);
        let made = runloop::new_timer(interval, repeat, Some(fire), object as usize);
        timer.timer = Arc::into_raw(made) as *const c_void;
        timer.places = Box::into_raw(Box::default());
        // Kept alive by the table: a scheduled timer outlives the reference
        // the program holds.
        objc::arc::retain(object);
        SCHEDULED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(object as usize);
    }
    // SAFETY: an `Arc` this module leaked into the object, borrowed here, and
    // the list made with it.
    let (run_loop_timer, places) = unsafe {
        let held = Arc::from_raw(timer.timer as *const runloop::Timer);
        (std::mem::ManuallyDrop::new(held), &mut *timer.places)
    };
    run_loop.add_timer(&run_loop_timer, mode);
    places.push((Arc::clone(run_loop), mode.to_string()));
}

unsafe extern "C" fn scheduled_timer(
    _class: Id,
    _sel: Sel,
    interval: f64,
    target: Id,
    selector: Sel,
    user_info: Id,
    repeats: u8,
) -> Id {
    make(
        interval,
        target,
        selector,
        user_info,
        repeats != 0,
        true,
        true,
    )
}

unsafe extern "C" fn unscheduled_timer(
    _class: Id,
    _sel: Sel,
    interval: f64,
    target: Id,
    selector: Sel,
    user_info: Id,
    repeats: u8,
) -> Id {
    make(
        interval,
        target,
        selector,
        user_info,
        repeats != 0,
        false,
        true,
    )
}

/// A timer that calls `block` with itself, scheduled on the calling
/// thread's loop if asked.
fn make_with_block(interval: f64, repeats: bool, block: Id, schedule: bool) -> Id {
    let object = make(
        interval,
        std::ptr::null_mut(),
        std::ptr::null(),
        std::ptr::null_mut(),
        repeats,
        false,
        true,
    );
    timer_of(object).block = objc::block::copy(block);
    if schedule {
        schedule_on(object, &runloop::current(), runloop::DEFAULT_MODE);
    }
    object
}

unsafe extern "C" fn scheduled_block_timer(
    _class: Id,
    _sel: Sel,
    interval: f64,
    repeats: u8,
    block: Id,
) -> Id {
    make_with_block(interval, repeats != 0, block, true)
}

unsafe extern "C" fn unscheduled_block_timer(
    _class: Id,
    _sel: Sel,
    interval: f64,
    repeats: u8,
    block: Id,
) -> Id {
    make_with_block(interval, repeats != 0, block, false)
}

unsafe extern "C" fn perform_after_delay(
    receiver: Id,
    _sel: Sel,
    selector: Sel,
    object: Id,
    delay: f64,
) {
    let _ = make(delay, receiver, selector, object, false, true, false);
}

/// Invalidate every pending `-performSelector:withObject:afterDelay:` on
/// `target` that `matches` accepts.
fn cancel_delayed_performs(target: Id, matches: impl Fn(&Timer) -> bool) {
    // Retained and matched outside the lock: `matches` may send `-isEqual:`,
    // and `-invalidate` takes the lock itself.
    let pending: Vec<Id> = SCHEDULED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|&object| object as Id)
        .filter(|&object| {
            let timer = timer_of(object);
            timer.passes_timer == 0 && timer.target == target
        })
        .map(objc::arc::retain)
        .collect();
    for object in pending {
        if matches(timer_of(object)) {
            // SAFETY: `-invalidate` is `void (id, SEL)`; a no-op on a timer
            // that fired or was cancelled since the table was read.
            unsafe { invalidate(object, objc::sel::get("invalidate")) };
        }
        objc::arc::release(object);
    }
}

unsafe extern "C" fn cancel_previous_performs(_class: Id, _sel: Sel, target: Id) {
    cancel_delayed_performs(target, |_| true);
}

/// The argument is matched with `-isEqual:`, as Apple documents, so a nil
/// argument matches only requests made with nil.
unsafe extern "C" fn cancel_previous_performs_matching(
    _class: Id,
    _sel: Sel,
    target: Id,
    selector: Sel,
    argument: Id,
) {
    cancel_delayed_performs(target, |timer| {
        timer.selector == selector
            && (timer.user_info == argument
                || (!argument.is_null()
                    && !timer.user_info.is_null()
                    // SAFETY: `-isEqual:` is `BOOL (id, SEL, id)`, sent to a
                    // live argument the request retained.
                    && unsafe {
                        let f: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                            std::mem::transmute(objc::msg::entry());
                        f(argument, objc::sel::get("isEqual:"), timer.user_info) != 0
                    }))
    });
}

unsafe extern "C" fn invalidate(receiver: Id, _sel: Sel) {
    let timer = timer_of(receiver);
    if timer.timer.is_null() {
        return;
    }
    // SAFETY: an `Arc` this module leaked into the object; taken back exactly
    // once, because the pointer is cleared below.
    let (run_loop_timer, places) = unsafe {
        (
            Arc::from_raw(timer.timer as *const runloop::Timer),
            Box::from_raw(timer.places),
        )
    };
    timer.timer = std::ptr::null();
    timer.places = std::ptr::null_mut();
    for (run_loop, mode) in *places {
        run_loop.remove_timer(&run_loop_timer, &mode);
    }
    run_loop_timer.invalidate();
    SCHEDULED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|t| *t != receiver as usize);
    objc::arc::release(receiver);
}

/// `-dealloc`: what the timer held for its life. A scheduled timer is never
/// reached here, since the run loop's table holds it.
unsafe extern "C" fn timer_dealloc(receiver: Id, _sel: Sel) {
    let timer = timer_of(receiver);
    objc::arc::release(std::mem::replace(&mut timer.target, std::ptr::null_mut()));
    objc::arc::release(std::mem::replace(
        &mut timer.user_info,
        std::ptr::null_mut(),
    ));
    objc::block::release(std::mem::replace(&mut timer.block, std::ptr::null_mut()));
    objc::arc::finalize(receiver);
}

unsafe extern "C" fn is_valid(receiver: Id, _sel: Sel) -> u8 {
    !timer_of(receiver).timer.is_null() as u8
}

unsafe extern "C" fn timer_fire(receiver: Id, _sel: Sel) {
    // SAFETY: the run loop's own callback, with this object as its `info`.
    unsafe { fire(std::ptr::null(), receiver as *mut c_void) };
}

unsafe extern "C" fn user_info(receiver: Id, _sel: Sel) -> Id {
    timer_of(receiver).user_info
}

unsafe extern "C" fn time_interval(receiver: Id, _sel: Sel) -> f64 {
    timer_of(receiver).interval
}

unsafe extern "C" fn fire_date(receiver: Id, _sel: Sel) -> Id {
    date(now() + timer_of(receiver).interval)
}

/// The object for `loop_`, at +1.
fn run_loop_object(loop_: Arc<RunLoop>) -> Id {
    let class = objc::class::lookup(c"NSRunLoop").expect("registered by this module");
    crate::boxed::make(class, loop_)
}

fn run_loop_of<'a>(receiver: Id) -> &'a Arc<RunLoop> {
    let class = objc::class::lookup(c"NSRunLoop").expect("registered by this module");
    // SAFETY: an `NSRunLoop` this module made, which holds its loop for life.
    unsafe { crate::boxed::contents(receiver, class) }.expect("a run loop")
}

/// `+mainRunLoop`: one object for the life of the process.
unsafe extern "C" fn main_run_loop(_class: Id, _sel: Sel) -> Id {
    static MAIN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAIN.get_or_init(|| run_loop_object(runloop::main()) as usize) as Id
}

/// `+currentRunLoop`: the calling thread's, whose object goes with the thread.
unsafe extern "C" fn current_run_loop(class: Id, sel: Sel) -> Id {
    struct Owned(Id);
    impl Drop for Owned {
        fn drop(&mut self) {
            objc::arc::release(self.0);
        }
    }
    thread_local! {
        static CURRENT: std::cell::OnceCell<Owned> = const { std::cell::OnceCell::new() };
    }
    let current = runloop::current();
    if Arc::ptr_eq(&current, &runloop::main()) {
        // SAFETY: the class method's own prototype.
        return unsafe { main_run_loop(class, sel) };
    }
    CURRENT
        .try_with(|cell| {
            cell.get_or_init(|| Owned(run_loop_object(Arc::clone(&current))))
                .0
        })
        // Asked from a destructor as the thread exits.
        .unwrap_or_else(|_| objc::arc::autorelease(run_loop_object(current)))
}

/// The mode a string names, or the default one for nil.
///
/// # Safety
///
/// `mode` is null or an `NSString`.
unsafe fn mode_named(mode: Id) -> String {
    if mode.is_null() {
        return runloop::DEFAULT_MODE.to_string();
    }
    // SAFETY: the caller's guarantee.
    String::from_utf8_lossy(&unsafe { crate::string::bytes(mode) }).into_owned()
}

unsafe extern "C" fn add_timer_for_mode(receiver: Id, _sel: Sel, timer: Id, mode: Id) {
    if !timer.is_null() {
        // SAFETY: an `NSString`, or nil.
        schedule_on(timer, run_loop_of(receiver), &unsafe { mode_named(mode) });
    }
}

/// `-getCFRunLoop`: borrowed, as Apple's.
unsafe extern "C" fn get_cf_run_loop(receiver: Id, _sel: Sel) -> Id {
    Arc::as_ptr(run_loop_of(receiver)) as Id
}

/// `-currentMode`: nil when the loop is not running.
unsafe extern "C" fn current_mode(receiver: Id, _sel: Sel) -> Id {
    match run_loop_of(receiver).current_mode() {
        Some(mode) => objc::arc::autorelease(crate::string::from_str(&mode)),
        None => std::ptr::null_mut(),
    }
}

/// How long from now until `limit`; a nil one has passed.
fn seconds_until(limit: Id) -> f64 {
    match limit.is_null() {
        true => 0.0,
        false => (date_of(limit) - now()).max(0.0),
    }
}

/// `-runMode:beforeDate:`: one pass, which ends once a source is handled.
unsafe extern "C" fn run_mode_before_date(receiver: Id, _sel: Sel, mode: Id, limit: Id) -> u8 {
    // SAFETY: an `NSString`, or nil.
    let mode = unsafe { mode_named(mode) };
    let result = run_loop_of(receiver).run_in_mode(&mode, seconds_until(limit), true);
    (result != runloop::result::FINISHED) as u8
}

unsafe extern "C" fn run_until_date(receiver: Id, _sel: Sel, limit: Id) {
    run_loop_of(receiver).run_in_mode(runloop::DEFAULT_MODE, seconds_until(limit), false);
}

/// `-run`: until the loop has nothing left to service.
unsafe extern "C" fn run(receiver: Id, _sel: Sel) {
    while run_loop_of(receiver).run_in_mode(runloop::DEFAULT_MODE, f64::INFINITY, false)
        != runloop::result::FINISHED
    {}
}

unsafe extern "C" fn perform_block(receiver: Id, _sel: Sel, block: Id) {
    let modes = [runloop::DEFAULT_MODE.to_string()];
    run_loop_of(receiver).perform_block(&modes, objc::block::copy(block) as usize);
}

pub(crate) fn install() {
    let nsobject = objc::class::lookup(c"NSObject").expect("the runtime's own NSObject");
    methods!(nsobject, {
        "performSelector:withObject:afterDelay:" => perform_after_delay,
            c"v40@0:8:16@24d32";
    });
    class_methods!(nsobject, {
        "cancelPreviousPerformRequestsWithTarget:" => cancel_previous_performs, c"v24@0:8@16";
        "cancelPreviousPerformRequestsWithTarget:selector:object:"
            => cancel_previous_performs_matching, c"v40@0:8@16:24@32";
    });

    let date_class = corefoundation::base::register(c"NSDate", None, DATE_INSTANCE_SIZE, false);
    corefoundation::base::note_type_class(date_class);
    class_methods!(date_class, {
        "date" => date_now, c"@16@0:8";
        "distantFuture" => distant_future, c"@16@0:8";
        "distantPast" => distant_past, c"@16@0:8";
        "dateWithTimeIntervalSinceNow:" => date_with_interval_since_now, c"@24@0:8d16";
        "dateWithTimeIntervalSince1970:" => date_with_interval_since_1970, c"@24@0:8d16";
        "dateWithTimeIntervalSinceReferenceDate:" => date_with_interval_since_reference,
            c"@24@0:8d16";
        "timeIntervalSinceReferenceDate" => class_time_interval_since_reference, c"d16@0:8";
    });
    methods!(date_class, {
        "timeIntervalSinceReferenceDate" => time_interval_since_reference, c"d16@0:8";
        "copyWithZone:" => date_copy_with_zone, c"@24@0:8^v16";
        "timeIntervalSinceNow" => time_interval_since_now, c"d16@0:8";
        "timeIntervalSince1970" => time_interval_since_1970, c"d16@0:8";
        "timeIntervalSinceDate:" => time_interval_since_date, c"d24@0:8@16";
        "dateByAddingTimeInterval:" => date_by_adding_interval, c"@24@0:8d16";
        "compare:" => compare, c"q24@0:8@16";
        "isEqualToDate:" => is_equal_to_date, c"c24@0:8@16";
        "earlierDate:" => earlier_date, c"@24@0:8@16";
        "laterDate:" => later_date, c"@24@0:8@16";
    });

    let timer_class = corefoundation::base::register(c"NSTimer", None, TIMER_INSTANCE_SIZE, false);
    class_methods!(timer_class, {
        "scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:"
            => scheduled_timer, c"@48@0:8d16@24:32@40c48";
        "timerWithTimeInterval:target:selector:userInfo:repeats:"
            => unscheduled_timer, c"@48@0:8d16@24:32@40c48";
        "scheduledTimerWithTimeInterval:repeats:block:"
            => scheduled_block_timer, c"@36@0:8d16c24@?28";
        "timerWithTimeInterval:repeats:block:"
            => unscheduled_block_timer, c"@36@0:8d16c24@?28";
    });
    methods!(timer_class, {
        "dealloc" => timer_dealloc, c"v16@0:8";
        "invalidate" => invalidate, c"v16@0:8";
        "isValid" => is_valid, c"B16@0:8";
        "fire" => timer_fire, c"v16@0:8";
        "userInfo" => user_info, c"@16@0:8";
        "timeInterval" => time_interval, c"d16@0:8";
        "fireDate" => fire_date, c"@16@0:8";
    });

    let run_loop = crate::boxed::register::<Arc<RunLoop>>(c"NSRunLoop", None);
    class_methods!(run_loop, {
        "currentRunLoop" => current_run_loop, c"@16@0:8";
        "mainRunLoop" => main_run_loop, c"@16@0:8";
    });
    methods!(run_loop, {
        "addTimer:forMode:" => add_timer_for_mode, c"v32@0:8@16@24";
        "runMode:beforeDate:" => run_mode_before_date, c"B32@0:8@16@24";
        "runUntilDate:" => run_until_date, c"v24@0:8@16";
        "run" => run, c"v16@0:8";
        "performBlock:" => perform_block, c"v24@0:8@?16";
        "getCFRunLoop" => get_cf_run_loop, c"^v16@0:8";
        "currentMode" => current_mode, c"@16@0:8";
    });
}

/// Core Foundation's toll-free bridge to `NSDate`.
pub mod cf {
    #![allow(non_snake_case)]

    use corefoundation::base::{CFTypeID, CFTypeRef};
    use objc::object::Id;

    unsafe extern "C" fn CFDateGetTypeID() -> CFTypeID {
        let class = objc::class::lookup(c"NSDate").expect("registered by timer::install");
        corefoundation::base::type_id(class)
    }

    unsafe extern "C" fn CFDateCreate(_allocator: CFTypeRef, interval: f64) -> Id {
        super::make_date(interval)
    }

    unsafe extern "C" fn CFDateGetAbsoluteTime(date: Id) -> f64 {
        super::date_of(date)
    }

    exports::exports! {
        functions {
            "CFDateGetTypeID" => CFDateGetTypeID,
            "CFDateCreate" => CFDateCreate,
            "CFDateGetAbsoluteTime" => CFDateGetAbsoluteTime,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static REPEATED: AtomicUsize = AtomicUsize::new(0);
    static ONCE: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn repeated(_receiver: Id, _sel: Sel, _timer: Id) {
        REPEATED.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn once(_receiver: Id, _sel: Sel, _timer: Id) {
        ONCE.fetch_add(1, Ordering::SeqCst);
    }

    static CANCEL_ARGUMENTS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    static CANCEL_ALL: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn record_argument(_receiver: Id, _sel: Sel, object: Id) {
        CANCEL_ARGUMENTS.lock().unwrap().push(object as usize);
    }

    unsafe extern "C" fn count_cancel_all(_receiver: Id, _sel: Sel, _object: Id) {
        CANCEL_ALL.fetch_add(1, Ordering::SeqCst);
    }

    /// A target of this test's own.
    ///
    /// Two, one per test, because the tests share a process *and* the one run
    /// loop: a timer another test scheduled fires while this one is turning the
    /// loop, and a shared counter would count both.
    fn target(name: &std::ffi::CStr, imp: unsafe extern "C" fn(Id, Sel, Id)) -> Id {
        crate::bootstrap();
        let class = corefoundation::base::register(name, None, std::mem::size_of::<usize>(), false);
        methods!(class, {
            "tick:" => imp, c"v24@0:8@16";
        });
        objc::object::create_instance(class, 0)
    }

    /// A thread that runs its `NSRunLoop` services its own timers, not the main
    /// thread's.
    #[test]
    fn each_thread_has_a_run_loop_of_its_own() {
        crate::bootstrap();
        let current = || {
            let sel = objc::sel::get("currentRunLoop");
            // SAFETY: the class method's prototype; the class goes unread.
            let object = unsafe { current_run_loop(std::ptr::null_mut(), sel) };
            object as usize
        };
        let mine = current();
        assert_eq!(mine, current());
        let theirs = std::thread::spawn(move || {
            let theirs = current();
            assert!(Arc::ptr_eq(
                run_loop_of(theirs as Id),
                &corefoundation::runloop::current()
            ));
            theirs
        });
        assert_ne!(mine, theirs.join().unwrap());
    }

    /// A scheduled repeating timer fires from the run loop, and stops when it is
    /// invalidated.
    #[test]
    fn a_scheduled_timer_fires_until_it_is_invalidated() {
        let target = target(c"RosemaryTestRepeatingTarget", repeated);
        REPEATED.store(0, Ordering::SeqCst);
        // SAFETY: the prototype is the class method's.
        let timer = unsafe {
            scheduled_timer(
                std::ptr::null_mut(),
                objc::sel::get("scheduledTimerWithTimeInterval:"),
                0.005,
                target,
                objc::sel::get("tick:"),
                std::ptr::null_mut(),
                1,
            )
        };
        // SAFETY: `-isValid` is `BOOL (id, SEL)`.
        assert_eq!(unsafe { is_valid(timer, objc::sel::get("isValid")) }, 1);

        for _ in 0..100 {
            if REPEATED.load(Ordering::SeqCst) >= 2 {
                break;
            }
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert!(
            REPEATED.load(Ordering::SeqCst) >= 2,
            "the timer did not repeat"
        );

        // SAFETY: `-invalidate` is `void (id, SEL)`.
        unsafe { invalidate(timer, objc::sel::get("invalidate")) };
        assert_eq!(unsafe { is_valid(timer, objc::sel::get("isValid")) }, 0);
        let after = REPEATED.load(Ordering::SeqCst);
        for _ in 0..5 {
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert_eq!(
            REPEATED.load(Ordering::SeqCst),
            after,
            "it fired after invalidation"
        );
    }

    /// A non-repeating timer invalidates itself, which is what stops a
    /// one-shot from becoming a frame loop.
    #[test]
    fn a_one_shot_timer_stops_itself() {
        let target = target(c"RosemaryTestOneShotTarget", once);
        ONCE.store(0, Ordering::SeqCst);
        // SAFETY: the prototype is the class method's.
        let timer = unsafe {
            scheduled_timer(
                std::ptr::null_mut(),
                objc::sel::get("scheduledTimerWithTimeInterval:"),
                0.005,
                target,
                objc::sel::get("tick:"),
                std::ptr::null_mut(),
                0,
            )
        };
        for _ in 0..100 {
            if ONCE.load(Ordering::SeqCst) >= 1 {
                break;
            }
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert_eq!(
            ONCE.load(Ordering::SeqCst),
            1,
            "a one-shot fired more than once"
        );
        // SAFETY: `-isValid` is `BOOL (id, SEL)`.
        assert_eq!(unsafe { is_valid(timer, objc::sel::get("isValid")) }, 0);
    }

    static BLOCK_FIRED: AtomicUsize = AtomicUsize::new(0);
    static BLOCK_TIMER: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn block_body(_block: Id, timer: Id) {
        BLOCK_FIRED.fetch_add(1, Ordering::SeqCst);
        BLOCK_TIMER.store(timer as usize, Ordering::SeqCst);
    }

    /// A block timer calls its block with the timer, and a one-shot stops
    /// itself as the selector form does.
    #[test]
    fn a_block_timer_passes_itself_to_its_block() {
        crate::bootstrap();
        let block = crate::block::fake::block(block_body as *const c_void);
        BLOCK_FIRED.store(0, Ordering::SeqCst);
        // SAFETY: the prototype is the class method's.
        let timer = unsafe {
            scheduled_block_timer(
                std::ptr::null_mut(),
                objc::sel::get("scheduledTimerWithTimeInterval:repeats:block:"),
                0.005,
                0,
                block.id(),
            )
        };
        for _ in 0..100 {
            if BLOCK_FIRED.load(Ordering::SeqCst) >= 1 {
                break;
            }
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert_eq!(BLOCK_FIRED.load(Ordering::SeqCst), 1);
        assert_eq!(BLOCK_TIMER.load(Ordering::SeqCst), timer as usize);
        // SAFETY: `-isValid` is `BOOL (id, SEL)`.
        assert_eq!(unsafe { is_valid(timer, objc::sel::get("isValid")) }, 0);
    }

    /// Cancelling by selector and argument removes only the request made with
    /// that argument; the target's other delayed performs still run.
    #[test]
    fn cancelling_a_delayed_perform_spares_other_arguments() {
        let receiver = target(c"RosemaryTestCancelledPerformTarget", record_argument);
        let kept = target(c"RosemaryTestCancelledPerformKept", once);
        let cancelled = target(c"RosemaryTestCancelledPerformDropped", once);
        CANCEL_ARGUMENTS.lock().unwrap().clear();
        let tick = objc::sel::get("tick:");
        // SAFETY: live objects; `tick:` takes one object.
        unsafe {
            for argument in [cancelled, kept] {
                perform_after_delay(receiver, std::ptr::null(), tick, argument, 0.005);
            }
            cancel_previous_performs_matching(
                std::ptr::null_mut(),
                std::ptr::null(),
                receiver,
                tick,
                cancelled,
            );
        }
        for _ in 0..100 {
            if !CANCEL_ARGUMENTS.lock().unwrap().is_empty() {
                break;
            }
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert_eq!(*CANCEL_ARGUMENTS.lock().unwrap(), [kept as usize]);
    }

    /// Cancelling by target alone removes every delayed perform on it.
    #[test]
    fn cancelling_by_target_removes_every_delayed_perform() {
        let receiver = target(c"RosemaryTestCancelAllTarget", count_cancel_all);
        CANCEL_ALL.store(0, Ordering::SeqCst);
        // SAFETY: a live object; `tick:` takes one object.
        unsafe {
            for _ in 0..2 {
                perform_after_delay(
                    receiver,
                    std::ptr::null(),
                    objc::sel::get("tick:"),
                    std::ptr::null_mut(),
                    0.005,
                );
            }
            cancel_previous_performs(std::ptr::null_mut(), std::ptr::null(), receiver);
        }
        for _ in 0..5 {
            corefoundation::runloop::current().run_in_mode(
                corefoundation::runloop::DEFAULT_MODE,
                0.01,
                false,
            );
        }
        assert_eq!(CANCEL_ALL.load(Ordering::SeqCst), 0);
    }

    /// A date is seconds since Apple's epoch, and the Unix conversion is the
    /// difference between the two - which is the one number here that can be
    /// wrong by thirty years without looking wrong.
    #[test]
    fn a_date_agrees_with_the_unix_epoch() {
        crate::bootstrap();
        let d = date(0.0);
        // SAFETY: both are `double (id, SEL)`.
        unsafe {
            assert_eq!(
                time_interval_since_1970(d, objc::sel::get("timeIntervalSince1970")),
                UNIX_TO_REFERENCE
            );
            assert_eq!(
                time_interval_since_reference(d, objc::sel::get("timeIntervalSinceReferenceDate")),
                0.0
            );
        }
    }
}
