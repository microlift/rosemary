#![allow(dead_code)]

use std::path::PathBuf;
use std::process::Command;

pub fn system_binary(path: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    is_mach_o(&bytes).then_some(bytes)
}

/// Whether `bytes` begins with a Mach-O or universal-binary magic.
pub fn is_mach_o(bytes: &[u8]) -> bool {
    let Some(magic) = bytes.get(..4) else {
        return false;
    };
    let magic = u32::from_be_bytes([magic[0], magic[1], magic[2], magic[3]]);
    matches!(
        magic,
        // Thin, 32- and 64-bit, either endianness...
        0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe
        // ...and fat, likewise.
        | 0xcafe_babe | 0xbeba_feca | 0xcafe_babf | 0xbfba_feca
    )
}

/// Compile `source` into an x86_64 Mach-O called `name` and return its bytes.
///
/// In a directory of its own: tests run at once, and two that share a fixture
/// would otherwise write and read the same file.
fn compile(name: &str, extension: &str, source: &str, flags: &[&str]) -> Option<Vec<u8>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "fixture-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    let src = dir.join(format!("{name}.{extension}"));
    let out = dir.join(name);
    let built = std::fs::write(&src, source).is_ok()
        && Command::new("cc")
            .args(["-arch", "x86_64"])
            .args(flags)
            .arg("-o")
            .arg(&out)
            .arg(&src)
            .status()
            .is_ok_and(|status| status.success());
    let bytes = built.then(|| std::fs::read(&out).ok()).flatten();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

/// Whether this host can build x86_64 Mach-O binaries.
pub fn can_build_x86_64() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| compile("probe", "c", "int main(void){return 0;}", &[]).is_some())
}

pub fn build_x86_64(name: &str, source: &str, extra: &[&str]) -> Option<Vec<u8>> {
    if !can_build_x86_64() {
        return None;
    }
    compile(name, "c", source, extra)
}

pub fn can_build_objc_x86_64() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| build_objc_x86_64("objc_probe", "int main(void){return 0;}").is_some())
}

pub fn build_objc_x86_64(name: &str, source: &str) -> Option<Vec<u8>> {
    build_objc_x86_64_flags(name, source, &[])
}

/// [`build_objc_x86_64`] with extra flags - `-Wl,-no_fixup_chains` above all,
/// which is how a modern toolchain is made to emit `LC_DYLD_INFO_ONLY`.
pub fn build_objc_x86_64_flags(name: &str, source: &str, extra: &[&str]) -> Option<Vec<u8>> {
    if !can_build_x86_64() {
        return None;
    }
    let flags = [&["-framework", "Foundation"], extra].concat();
    compile(name, "m", source, &flags)
}

/// Skip the calling test with an explanatory note.
#[macro_export]
macro_rules! skip {
    ($($arg:tt)*) => {{
        eprintln!("skipping {}: {}", module_path!(), format!($($arg)*));
        return;
    }};
}
