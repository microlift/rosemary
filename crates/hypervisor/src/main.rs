//! `rosemary-hv [--tso] [--trace] <mach-o> [args...]`: run an arm64 Mach-O under
//! the thin kernel. The binary must be signed with `hypervisor.entitlements`.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    use std::os::unix::ffi::OsStringExt;

    use hypervisor::kernel::{Kernel, Options};

    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == hypervisor::stub::STUB_FLAG)
    {
        hypervisor::stub::main();
    }
    // Before the VM or anything else opens a descriptor of the companion's own.
    let fds = hypervisor::fd::FdTable::inherited();
    hypervisor::fd::raise_host_limit();

    let mut options = Options {
        tso: false,
        trace_syscalls: false,
    };
    let mut args = std::env::args_os().skip(1).peekable();
    while let Some(flag) = args.peek() {
        match flag.to_str() {
            Some("--tso") => options.tso = true,
            Some("--trace") => options.trace_syscalls = true,
            _ => break,
        }
        args.next();
    }
    let argv: Vec<Vec<u8>> = args.map(OsStringExt::into_vec).collect();
    let Some(path) = argv.first() else {
        eprintln!("usage: rosemary-hv [--tso] [--trace] <mach-o> [args...]");
        std::process::exit(2);
    };

    let path = std::str::from_utf8(path).unwrap_or_else(|_| {
        eprintln!("rosemary-hv: executable path must be UTF-8");
        std::process::exit(1);
    });

    let mut kernel = match Kernel::boot(options, fds) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("rosemary-hv: could not create the VM: {e}");
            eprintln!(
                "rosemary-hv: is the binary signed with crates/hypervisor/hypervisor.entitlements?"
            );
            std::process::exit(1);
        }
    };
    if kernel.options().tso {
        eprintln!(
            "rosemary-hv: TSO {}",
            if hypervisor::kernel::tso_enabled(&kernel) {
                "on"
            } else {
                "refused"
            }
        );
    }
    let envp: Vec<Vec<u8>> = std::env::vars_os()
        .map(|(key, value)| {
            let mut entry = key.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            entry
        })
        .collect();
    let image = match hypervisor::exec::Program::open(path, &argv).and_then(|program| {
        let image = hypervisor::exec::exec(&mut kernel.space(), &program, &envp)?;
        kernel.process.record_exec(&program, &image);
        Ok(image)
    }) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("rosemary-hv: exec failed: {e}");
            std::process::exit(1);
        }
    };
    if kernel.options().trace_syscalls {
        eprintln!(
            "[hv] exec {path}: header {:#x}, dyld {:x?}, pc {:#x}, sp {:#x}",
            image.main_header, image.dyld, image.pc, image.sp
        );
    }
    kernel.enter_user(image.pc, image.sp, &[]);
    let stop = kernel.run();
    hypervisor::process::end_thread(&mut kernel, stop);
    drop(kernel);
    // Other guest threads and processes may still be running, as after
    // pthread_exit in main; the companion exits with the last of them.
    loop {
        std::thread::park();
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("rosemary-hv needs Hypervisor.framework on an arm64 macOS host");
    std::process::exit(1);
}
