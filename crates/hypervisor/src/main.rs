//! `rosemary-hv [--tso] [--trace] <mach-o> [args...]`: run an arm64 Mach-O under
//! the thin kernel. The binary must be signed with `hypervisor.entitlements`.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    use hypervisor::kernel::{Kernel, Options, Stop};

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

    let mut kernel = match Kernel::boot(options) {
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
    let image = match hypervisor::exec::exec(&mut kernel.space(), &path, &argv, &envp) {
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
    match kernel.run() {
        Stop::Exited(code) => std::process::exit(code),
        // Other guest threads may still be running, as after pthread_exit in main.
        Stop::ThreadExited => loop {
            std::thread::park();
        },
        Stop::Crashed(why) => {
            eprintln!("rosemary-hv: {why}");
            std::process::exit(134);
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("rosemary-hv needs Hypervisor.framework on an arm64 macOS host");
    std::process::exit(1);
}
