//! Tier-up reaching a thread that never returns to the run loop. Its own binary, since it
//! reads the process-wide exit counters.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rosemary::{Program, Vm};

const WAIT: Duration = Duration::from_secs(30);

fn wait_until(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > WAIT {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn superseded_exits() -> u64 {
    rosemary::stats::snapshot()
        .exits
        .iter()
        .find(|&&(label, _)| label == "superseded")
        .map_or(0, |&(_, n)| n)
}

#[test]
fn a_loop_that_only_links_reaches_its_upgrade() {
    let Some(path) = common::spin_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    if !rosemary::jit::tiered() {
        skip!("tiered compilation is off in this environment")
    }
    rosemary::stats::set_enabled(true);
    let program = Program::load_executable(&path, &[]).expect("the fixture links");
    let args = [std::ffi::OsString::from(&path)];
    let vm: &'static Vm = Box::leak(Box::new(Vm::new(program, &path, &args).unwrap()));
    vm.start_tiering();
    let main = vm.program.entry().expect("an entry point");
    // `[stop, count]`, read by the guest through `argv`.
    let shared: &'static [AtomicU64; 2] =
        Box::leak(Box::new([AtomicU64::new(0), AtomicU64::new(0)]));
    let count = || shared[1].load(Ordering::Relaxed);

    let watcher = std::thread::spawn(move || {
        let checked = (|| {
            wait_until("the loop to start", || count() > 1000)?;
            if !vm.is_provisional(main) {
                return Err("the loop runs code that needs no upgrade".to_string());
            }
            vm.upgrade(main);
            if vm.is_provisional(main) {
                return Err("the upgrade did not replace the loop".to_string());
            }
            // Its next return to `main` leaves the old code, once.
            wait_until("a superseded exit", || superseded_exits() > 0)?;
            // The entry that follows it is counted before the loop runs again.
            let left = count();
            wait_until("the loop to run its upgrade", || count() > left + 1000)?;
            let entries = rosemary::stats::snapshot().entries;
            let from = count();
            wait_until("more iterations", || count() > from + 100_000)?;
            let more = rosemary::stats::snapshot().entries - entries;
            match more {
                0 => Ok(()),
                n => Err(format!("{n} run-loop entries after the upgrade landed")),
            }
        })();
        shared[0].store(1, Ordering::Relaxed);
        checked
    });

    let returned = vm.call(main, &[1, shared.as_ptr() as u64]);
    let checked = watcher.join().expect("the watcher ran");
    assert_eq!(returned.expect("main runs"), 0);
    checked.unwrap();
}
