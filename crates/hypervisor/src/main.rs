//! `rosemary-hv [--tso] [--trace] <mach-o> [args...]`: run an arm64 Mach-O under
//! the thin kernel. The binary must be signed with `hypervisor.entitlements`.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    use hypervisor::kernel::{Kernel, Options};

    if std::env::args().nth(1).as_deref() == Some(hypervisor::stub::STUB_FLAG) {
        hypervisor::stub::main();
    }
    // Before the VM or anything else opens a descriptor of the companion's own.
    let fds = hypervisor::fd::FdTable::inherited();
    hypervisor::fd::raise_host_limit();

    let mut options = Options {
        tso: false,
        trace_syscalls: false,
    };
    let mut args = std::env::args().skip(1).peekable();
    while let Some(flag) = args.peek() {
        match flag.as_str() {
            "--tso" => options.tso = true,
            "--trace" => options.trace_syscalls = true,
            _ => break,
        }
        args.next();
    }
    let argv: Vec<String> = args.collect();
    let Some(path) = argv.first().cloned() else {
        eprintln!("usage: rosemary-hv [--tso] [--trace] <mach-o> [args...]");
        std::process::exit(2);
    };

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
    let envp: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    let image = match hypervisor::exec::Program::open(&path, &argv)
        .and_then(|program| hypervisor::exec::exec(&mut kernel.space(), &program, &envp))
    {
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
