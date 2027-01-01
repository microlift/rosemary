mod common;

use common::run_guest_env;

fn run_builtin(path: &str) -> (Option<i32>, String, String) {
    run_guest_env(&[("ROSEMARY_OBJC", "builtin")], path, &[])
}

#[test]
fn a_guest_copies_a_block_and_it_still_works() {
    let Some(path) = common::block_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_builtin(&path);
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("captured 42\n"),
        "the copy did not bring the capture with it: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("byref 3\n"),
        "the stack block and its copy did not share one __block variable: \
         {out}\nstderr: {err}"
    );
    assert!(
        out.contains("global same 1\n"),
        "a global block was copied rather than left alone: {out}\nstderr: {err}"
    );
    assert!(out.contains("global ran\n"), "stdout: {out}\nstderr: {err}");
}

#[test]
fn copying_a_block_copies_the_blocks_it_captured() {
    let Some(path) = common::block_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_builtin(&path);
    assert_eq!(status, Some(0), "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("nested 7\n"),
        "the captured block did not survive the copy: {out}\nstderr: {err}"
    );
    assert!(
        out.contains("held 9\n"),
        "the __block block variable did not survive the copy: {out}\nstderr: {err}"
    );
}

/// And it agrees with the same program built for the host, which is the only
/// specification of libclosure worth having.
#[test]
fn the_guest_agrees_with_the_same_program_built_for_the_host() {
    let Some(guest) = common::block_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let Some(native) = common::build_native_with("block_native", common::BLOCK_C, &[]) else {
        skip!("cannot build native fixtures")
    };
    let (_, guest_out, err) = run_builtin(&guest);
    let Some((_, native_out)) = common::run_native(&native) else {
        skip!("the native fixture would not run")
    };
    assert_eq!(guest_out, native_out, "stderr: {err}");
}

/// What an Objective-C program prints under the built-in runtime on each
/// backend this host can build a guest for.
fn objc_output(name: &str, source: &str, arc: &str) -> Vec<String> {
    let flags = ["-x", "objective-c", "-O0", arc, "-framework", "Foundation"];
    let native = format!("{name}_native");
    [
        ("--emulated", common::build_x86_64(name, source, &flags)),
        (
            "--native",
            common::build_native_with(&native, source, &flags),
        ),
    ]
    .into_iter()
    .filter_map(|(backend, guest)| Some((backend, guest?)))
    // Off macOS the host's own compiler does not build a Mach-O guest.
    .filter(|(backend, _)| cfg!(target_os = "macos") || *backend == "--emulated")
    .map(|(backend, guest)| {
        let out = common::driver_command()
            .env("ROSEMARY_OBJC", "builtin")
            .args(["run", backend, &guest])
            .output()
            .expect("running the driver");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{backend}: {err}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    })
    .collect()
}

#[test]
fn an_object_captured_by_a_block_argument_is_freed() {
    let source = include_str!("fixtures/block_argument.m");
    let outputs = objc_output("block_argument", source, "-fobjc-arc");
    if outputs.is_empty() {
        skip!("cannot build Objective-C fixtures")
    }
    for out in outputs {
        assert_eq!(out, "deallocated\nend\n");
    }
}

/// The expected answers are what the same program prints on macOS.
#[test]
fn only_an_owner_that_copies_moves_a_stack_block() {
    let source = include_str!("fixtures/block_owners.m");
    let outputs = objc_output("block_owners", source, "-fno-objc-arc");
    if outputs.is_empty() {
        skip!("cannot build Objective-C fixtures")
    }
    for out in outputs {
        assert_eq!(
            out,
            "array same\n\
             dictionary value same\n\
             dictionary key copy\n\
             retain property same\n\
             copy property copy\n\
             queued perform copy\n"
        );
    }
}
