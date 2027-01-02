//! Which guest code each translation is, for a profiler outside the process.

use std::io::Write as _;

/// Emit the host-address-to-guest-address map an external profiler needs.
///
/// ```text
/// R 0x10a4c0000 0x10a4c1a8 0x100002340 0x1000023f0 Mac_Runner+0x2340
/// I 0x10a4c0000 0x10a4c018 0x100002340 Mac_Runner+0x2340
/// ```
pub fn write_map(path: &str) -> std::io::Result<()> {
    let instructions = std::env::var("ROSEMARY_PROFILE_MAP_INSTRUCTIONS").is_ok_and(|v| v != "0");
    let vm = crate::thunk::current();
    let locate = |va: u64| {
        vm.and_then(|vm| vm.program.locate(va))
            .unwrap_or_else(|| "-".to_string())
    };

    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(out, "# rosemary jit map, pid {}", std::process::id())?;
    writeln!(
        out,
        "# R host_start host_end guest_start guest_end image+offset"
    )?;
    writeln!(out, "# I host_start host_end guest_va image+offset")?;

    let mut error = None;
    crate::fault::for_each_placed(|region, ranges| {
        if error.is_some() {
            return;
        }
        let mut write = || -> std::io::Result<()> {
            writeln!(
                out,
                "R {:#x} {:#x} {:#x} {:#x} {}",
                region.code,
                region.code_end,
                region.guest.0,
                region.guest.1,
                locate(region.guest.0),
            )?;
            if instructions {
                for r in ranges {
                    writeln!(
                        out,
                        "I {:#x} {:#x} {:#x} {}",
                        region.code + u64::from(r.start),
                        region.code + u64::from(r.end),
                        r.guest_va,
                        locate(r.guest_va),
                    )?;
                }
            }
            Ok(())
        };
        error = write().err();
    });
    match error {
        Some(e) => Err(e),
        None => out.flush(),
    }
}

/// Seconds between the maps [`keep_writing`] writes.
#[cfg(not(target_os = "macos"))]
const INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

/// Rewrite the map, at `ROSEMARY_PROFILE_MAP` with this process's id after it, for as long
/// as the program runs. Programs the guest starts inherit the variable. On macOS the sampler
/// writes the map with each of its reports.
#[cfg(not(target_os = "macos"))]
pub fn keep_writing() {
    let Ok(path) = std::env::var("ROSEMARY_PROFILE_MAP") else {
        return;
    };
    let path = format!("{path}.{}", std::process::id());
    let partial = format!("{path}.partial");
    let write = move || loop {
        std::thread::sleep(INTERVAL);
        let written = write_map(&partial).and_then(|()| std::fs::rename(&partial, &path));
        if let Err(e) = written {
            eprintln!("rosemary: could not write {path}: {e}");
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("rosemary-codemap".into())
        .spawn(write);
    if let Err(e) = spawned {
        eprintln!("rosemary: no code map: {e}");
    }
}
