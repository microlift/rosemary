mod common;

use common::{run_guest, run_guest_env};

fn expect(out: &str, err: &str) {
    assert!(out.contains("slot len=6\n"), "{out:?} (stderr: {err})");
    assert!(
        out.contains("dlsym len=8 same=1\n"),
        "two routes to one symbol gave two pointers: {out:?} (stderr: {err})"
    );
    // The seventh argument is on the stack, and it is what decides whether the
    // address is rendered numerically or looked up. A stub that shifted the
    // stack arguments by a slot loses the flags word and gets a reverse DNS
    // answer, which is exactly what `tests/tailcall.rs` catches from the other
    // side.
    assert!(
        out.contains("gni rc=0 host=127.0.0.1 serv=80\n"),
        "a stack argument did not survive the call: {out:?} (stderr: {err})"
    );
}

#[test]
fn a_host_call_through_a_pointer_gets_the_right_answer() {
    let Some(path) = common::trampoline_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
    expect(&out, &err);
}

/// The same program with the substitution off, which is what makes the claim
/// "an optimisation, and nothing else" falsifiable.
#[test]
fn the_answer_is_the_same_without_trampolines() {
    let Some(path) = common::trampoline_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest_env(&[("ROSEMARY_TRAMPOLINES", "0")], &path, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
    expect(&out, &err);
}

#[test]
fn the_stubs_are_the_path_the_guest_took() {
    let Some(path) = common::trampoline_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (_, _, err) = run_guest_env(&[("ROSEMARY_STATS", "1")], &path, &[]);
    let line = err
        .lines()
        .find(|l| l.contains("trampoline(s)"))
        .unwrap_or_else(|| panic!("no trampoline stats in: {err}"));
    let reached: u64 = line
        .split_whitespace()
        .zip(line.split_whitespace().skip(1))
        .find(|(_, word)| *word == "reached")
        .and_then(|(n, _)| n.parse().ok())
        .unwrap_or_else(|| panic!("unreadable stats line: {line:?}"));
    // `strlen` and `getnameinfo`: two symbols, however many times each is
    // called.
    assert!(reached >= 2, "the guest entered no stubs: {line:?}");
}

/// A library that calls `atoi` directly, then patches it in place to jump to a
/// function of its own, as CrossOver's Wine does `localtime`, then restores it.
const PATCHING_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

static int (*volatile pointer)(const char *) = atoi;
static int replacement(const char *s) { return -(s[0] - '0'); }
__attribute__((noinline)) static int direct(const char *s) { return atoi(s) + 0 * puts(""); }

void run(void) {
    unsigned char original[16];
    uint64_t patch[2] = { 0xcccc0000000225ffull, (uint64_t)replacement }; /* jmp *2(%rip) */
    volatile uint64_t *function = (volatile uint64_t *)atoi;
    void *page = (void *)((uintptr_t)function & ~0xfffull);

    printf("before %d %d\n", direct("7"), pointer("7"));
    memcpy(original, (void *)function, sizeof original);
    if (mprotect(page, 0x2000, PROT_READ | PROT_WRITE | PROT_EXEC)) { perror("mprotect"); return; }
    function[0] = patch[0];
    function[1] = patch[1];
    printf("patched %d %d\n", direct("7"), pointer("7"));
    memcpy((void *)function, original, sizeof original);
    printf("restored %d %d\n", direct("7"), pointer("7"));
}
"#;

const LOADER_C: &str = r#"
#include <dlfcn.h>
#include <stdio.h>
int main(int argc, char **argv) {
    void *library = dlopen(argv[1], RTLD_NOW);
    void (*run)(void) = library ? (void (*)(void))dlsym(library, "run") : 0;
    if (!run) { puts(dlerror()); return 1; }
    run();
    return 0;
}
"#;

#[test]
fn a_function_patched_in_place_is_the_guests_until_restored() {
    let flags = ["-O1", "-fno-builtin", "-dynamiclib"];
    let Some(library) = common::build_x86_64("patching.dylib", PATCHING_C, &flags) else {
        skip!("cannot build x86_64 fixtures")
    };
    let Some(loader) = common::build_x86_64("patching_loader", LOADER_C, &["-O1"]) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&loader, &[&library]);
    assert_eq!(status, Some(0), "stderr: {err}");
    let lines: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines,
        ["before 7 7", "patched -7 -7", "restored 7 7"],
        "stderr: {err}"
    );
}
