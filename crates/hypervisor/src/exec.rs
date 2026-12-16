//! `execve` as xnu performs it: map the executable and its dynamic linker with
//! `machish`, build the initial stack, and report where EL0 starts.

use machish::image::{LoadCommand, MachObject, map_segments, protect_segments};
use machish::memory::{AddressSpace, Placement, Prot, ProtectionPolicy};
use machish::raw::Word;
use machish::spec::NativelyExecutable;
use machish::spec::arch::Arm64;
use machish::spec::constants::{MH_DYLINKER, MH_EXECUTE};

use crate::space::{Backing, GuestSpace};

type Spec = NativelyExecutable<Arm64>;

/// Top of the main thread's stack, where xnu puts it for arm64 processes.
pub const USER_STACK_TOP: u64 = 0x5_fe00_0000;
const USER_STACK_SIZE: u64 = 8 << 20;
/// An unmapped page below the stack so overflow faults.
const STACK_GUARD: u64 = 0x4000;
const STACK_ALIGN: u64 = 16;

#[derive(Debug)]
pub enum ExecError {
    Io(String, std::io::Error),
    Macho(String, machish::Error),
    /// Neither a Mach-O nor a script with an interpreter.
    BadScript(String),
    /// An `LC_MAIN` image with no dynamic linker to call `main`.
    NoDynamicLinker,
    NoEntryPoint,
    Stack,
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecError::Io(p, e) => write!(f, "{p}: {e}"),
            ExecError::Macho(p, e) => write!(f, "{p}: {e:?}"),
            ExecError::BadScript(p) => write!(f, "{p}: names no usable interpreter"),
            ExecError::NoDynamicLinker => {
                f.write_str("LC_MAIN executable without LC_LOAD_DYLINKER")
            }
            ExecError::NoEntryPoint => f.write_str("image has no entry point"),
            ExecError::Stack => f.write_str("could not build the initial stack"),
        }
    }
}

pub struct Exec {
    pub pc: u64,
    pub sp: u64,
    pub main_header: u64,
    pub dyld: Option<(String, u64)>,
    /// Where debuggers and `TASK_DYLD_INFO` find the process's image list.
    pub all_image_info: crate::kernel::DyldImageInfo,
}

struct Loaded {
    base: u64,
    entry: Option<machish::image::EntryPoint>,
    entry_address: Option<u64>,
    /// The image's `__all_image_info` section, slid, if it has one.
    all_image_info: Option<crate::kernel::DyldImageInfo>,
}

/// Places an image where the kernel chooses rather than where it prefers: the
/// dynamic linker, which xnu always slides, and a `MH_PIE` executable, whose
/// preferred address is among those left to the guest's fixed mappings.
/// machish places every later segment run relative to the first, so making
/// only the first reservation movable slides the whole image.
struct SlideFirst<'a> {
    inner: &'a mut GuestSpace,
    first: bool,
}

impl AddressSpace for SlideFirst<'_> {
    fn reserve(
        &mut self,
        size: usize,
        align: usize,
        placement: Placement,
    ) -> machish::Result<Word> {
        let placement = if core::mem::take(&mut self.first) {
            Placement::Anywhere
        } else {
            placement
        };
        self.inner.reserve(size, align, placement)
    }

    fn write(&mut self, addr: Word, data: &[u8]) -> machish::Result<()> {
        self.inner.write(addr, data)
    }

    fn read(&self, addr: Word, out: &mut [u8]) -> machish::Result<()> {
        self.inner.read(addr, out)
    }

    fn protect(&mut self, addr: Word, len: usize, prot: Prot) -> machish::Result<()> {
        AddressSpace::protect(self.inner, addr, len, prot)
    }

    fn protect_granularity(&self) -> u64 {
        self.inner.protect_granularity()
    }
}

/// An executable file this kernel has read, and can run as far as its headers say.
struct Image {
    path: String,
    file: Vec<u8>,
}

impl Image {
    fn new(path: &str, file: Vec<u8>, expected: u32) -> Result<Self, ExecError> {
        let image = Image {
            path: path.into(),
            file,
        };
        let obj = image.parse()?;
        if obj.filetype != expected {
            return Err(ExecError::Macho(
                path.into(),
                machish::Error::UnsupportedFiletype(obj.filetype),
            ));
        }
        match obj.entry() {
            None => return Err(ExecError::NoEntryPoint),
            Some(machish::image::EntryPoint::Main { .. }) if expected == MH_DYLINKER => {
                return Err(ExecError::NoDynamicLinker);
            }
            _ => {}
        }
        Ok(image)
    }

    /// What AMFI decides from in the image's code signature, if it has one this reads.
    fn code_identity(&self) -> Option<crate::amfi::CodeIdentity> {
        crate::amfi::CodeIdentity::of_executable(&self.file)
    }

    fn parse(&self) -> Result<MachObject<'_, Spec>, ExecError> {
        let spec = NativelyExecutable(Arm64);
        machish::fat::select(&self.file, &spec)
            .and_then(|bytes| MachObject::parse(bytes, spec))
            .map_err(|e| ExecError::Macho(self.path.clone(), e))
    }
}

/// What to run for an `execve`, read and checked while the caller's old image can
/// still take an error.
pub struct Program {
    main: Image,
    dylinker: Option<Image>,
    argv: Vec<Vec<u8>>,
}

impl Program {
    /// The code identity the process has once it runs this program.
    pub fn code_identity(&self) -> Option<crate::amfi::CodeIdentity> {
        self.main.code_identity()
    }

    /// Read the executable at `path`, or the interpreter it names if it is a script.
    pub fn open(path: &str, argv: &[Vec<u8>]) -> Result<Self, ExecError> {
        let file = read_executable(path)?;
        let (main, argv) = if file.starts_with(SCRIPT_MAGIC) {
            let args = interpreter(&file).ok_or_else(|| ExecError::BadScript(path.to_string()))?;
            let interpreter = args[0].clone();
            let file = read_executable(&interpreter)?;
            // As in xnu, a script cannot be another's interpreter.
            if file.starts_with(SCRIPT_MAGIC) {
                return Err(ExecError::BadScript(interpreter));
            }
            // The script's path takes the place of the caller's argv[0].
            let mut args: Vec<Vec<u8>> = args.into_iter().map(String::into_bytes).collect();
            args.push(path.as_bytes().to_vec());
            args.extend(argv.iter().skip(1).cloned());
            (Image::new(&interpreter, file, MH_EXECUTE)?, args)
        } else {
            (Image::new(path, file, MH_EXECUTE)?, argv.to_vec())
        };
        let obj = main.parse()?;
        let named = obj.commands.iter().rev().find_map(|cmd| match cmd {
            LoadCommand::Dylinker(p) => Some((*p).to_string()),
            _ => None,
        });
        let dylinker = match named {
            Some(p) => Some(Image::new(&p, read_executable(&p)?, MH_DYLINKER)?),
            None if matches!(obj.entry(), Some(machish::image::EntryPoint::Main { .. })) => {
                return Err(ExecError::NoDynamicLinker);
            }
            None => None,
        };
        Ok(Program {
            main,
            dylinker,
            argv,
        })
    }
}

/// Read a regular file the caller may execute.
fn read_executable(path: &str) -> Result<Vec<u8>, ExecError> {
    let err = |e| ExecError::Io(path.into(), e);
    let c_path = std::ffi::CString::new(path).map_err(|e| err(e.into()))?;
    // SAFETY: a NUL-terminated path.
    if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
        return Err(err(std::io::Error::last_os_error()));
    }
    if !std::path::Path::new(path).is_file() {
        return Err(err(std::io::Error::from_raw_os_error(libc::EACCES)));
    }
    std::fs::read(path).map_err(err)
}

const SCRIPT_MAGIC: &[u8] = b"#!";
/// `IMG_SHSIZE`: how far into a script its first line must end.
const SCRIPT_LINE_MAX: usize = 512;

/// The interpreter a script's first line names and the arguments it gives it, as
/// `exec_shell_imgact` reads them: a `#` ends the line as a newline does.
fn interpreter(script: &[u8]) -> Option<Vec<String>> {
    let head = &script[SCRIPT_MAGIC.len()..script.len().min(SCRIPT_LINE_MAX)];
    let end = head.iter().position(|&b| matches!(b, b'#' | b'\n'))?;
    let words: Vec<String> = std::str::from_utf8(&head[..end])
        .ok()?
        .split([' ', '\t'])
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect();
    (!words.is_empty()).then_some(words)
}

fn load(space: &mut GuestSpace, image: &Image) -> Result<Loaded, ExecError> {
    let obj = image.parse()?;
    let err = |e| ExecError::Macho(image.path.clone(), e);

    let mapped = if obj.is_pie() || obj.filetype == MH_DYLINKER {
        map_segments(
            &obj,
            &mut SlideFirst {
                inner: space,
                first: true,
            },
        )
    } else {
        map_segments(&obj, space)
    }
    .map_err(err)?;
    protect_segments(&obj, space, mapped.slide, ProtectionPolicy::Strict).map_err(err)?;

    // Page zero stays unmapped, so low addresses fault: the kernel chooses no
    // address there. FIXME (ACCURACY): xnu also refuses fixed mappings there.
    let all_image_info = ["__DATA", "__DATA_DIRTY"]
        .into_iter()
        .find_map(|segment| obj.section(segment, "__all_image_info"))
        .map(|s| crate::kernel::DyldImageInfo {
            addr: s.addr.wrapping_add(mapped.slide),
            size: s.size,
        });
    Ok(Loaded {
        base: mapped.base,
        entry: mapped.entry_command,
        entry_address: mapped.entry,
        all_image_info,
    })
}

unsafe extern "C" {
    fn mach_thread_self() -> u32;
}

fn random_word() -> u64 {
    let mut b = [0u8; 8];
    // SAFETY: `b` is a valid 8-byte buffer.
    let r = unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) };
    assert_eq!(r, 0, "getentropy cannot fail for 8 bytes");
    u64::from_le_bytes(b)
}

/// Load `program` and its dynamic linker and build the stack xnu would.
pub fn exec(
    space: &mut GuestSpace,
    program: &Program,
    envp: &[Vec<u8>],
) -> Result<Exec, ExecError> {
    let main = load(space, &program.main)?;
    // As xnu, the dynamic linker's image list over the executable's.
    let mut all_image_info = main.all_image_info;
    let (pc, dyld) = match &program.dylinker {
        Some(image) => {
            let dyld = load(space, image)?;
            all_image_info = dyld.all_image_info;
            (
                dyld.entry_address.ok_or(ExecError::NoEntryPoint)?,
                Some((image.path.clone(), dyld.base)),
            )
        }
        None => match main.entry {
            Some(machish::image::EntryPoint::UnixThread { .. }) => {
                (main.entry_address.unwrap(), None)
            }
            Some(_) => return Err(ExecError::NoDynamicLinker),
            None => return Err(ExecError::NoEntryPoint),
        },
    };

    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    if !space.is_free(stack_bottom - STACK_GUARD, USER_STACK_SIZE + STACK_GUARD) {
        return Err(ExecError::Stack);
    }
    space.insert(stack_bottom, USER_STACK_SIZE, Prot::RW, Backing::Anon);

    let mut apple = vec![format!("executable_path={}", program.main.path)];
    apple.push(format!(
        "main_stack=0x{USER_STACK_TOP:x},0x{USER_STACK_SIZE:x},0x0,0x0"
    ));
    // Per-process secrets libpthread and libmalloc refuse to run without.
    apple.push(format!("ptr_munge=0x{:x}", random_word()));
    apple.push(format!("stack_guard=0x{:x}", random_word()));
    apple.push(format!(
        "malloc_entropy=0x{:x},0x{:x}",
        random_word(),
        random_word()
    ));
    // The guest shares the host process's port names, and its main thread
    // runs on this host thread.
    // SAFETY: returns a send right to the calling thread.
    apple.push(format!("th_port=0x{:x}", unsafe { mach_thread_self() }));
    let sp = build_stack(
        space,
        main.base,
        dyld.is_some(),
        &program.argv,
        envp,
        &apple,
    )
    .ok_or(ExecError::Stack)?;
    Ok(Exec {
        pc,
        sp,
        main_header: main.base,
        dyld,
        all_image_info: all_image_info.unwrap_or_default(),
    })
}

/// Lay out strings at the top of the stack and the pointer vectors below
/// them: `[mh] argc argv.. 0 envp.. 0 apple.. 0`, `sp` at the lowest word.
/// The main executable's header is pushed only when dyld will start the
/// process, as xnu does.
fn build_stack(
    space: &mut GuestSpace,
    main_header: u64,
    with_header: bool,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    apple: &[String],
) -> Option<u64> {
    let mut top = USER_STACK_TOP;
    let mut push_str = |space: &mut GuestSpace, s: &[u8]| -> Option<u64> {
        top -= s.len() as u64 + 1;
        space.copy_out(top, s, crate::space::Access::Write).ok()?;
        space
            .copy_out(top + s.len() as u64, &[0], crate::space::Access::Write)
            .ok()?;
        Some(top)
    };
    let argv_ptrs: Vec<u64> = argv
        .iter()
        .map(|s| push_str(space, s))
        .collect::<Option<_>>()?;
    let envp_ptrs: Vec<u64> = envp
        .iter()
        .map(|s| push_str(space, s))
        .collect::<Option<_>>()?;
    let apple_ptrs: Vec<u64> = apple
        .iter()
        .map(|s| push_str(space, s.as_bytes()))
        .collect::<Option<_>>()?;

    let mut words = Vec::new();
    if with_header {
        words.push(main_header);
    }
    words.push(argv.len() as u64);
    words.extend(&argv_ptrs);
    words.push(0);
    words.extend(&envp_ptrs);
    words.push(0);
    words.extend(&apple_ptrs);
    words.push(0);

    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let sp = (top - bytes.len() as u64) & !(STACK_ALIGN - 1);
    space
        .copy_out(sp, &bytes, crate::space::Access::Write)
        .ok()?;
    Some(sp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_script_line_as_macos_does() {
        let want = |w: &[&str]| Some(w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            interpreter(b"#! /bin/sh  a b\t c  \nx"),
            want(&["/bin/sh", "a", "b", "c"])
        );
        assert_eq!(interpreter(b"#!/bin/sh a#b c\n"), want(&["/bin/sh", "a"]));
        assert_eq!(interpreter(b"#!/bin/sh"), None);
        assert_eq!(interpreter(b"#!  \n"), None);
        let mut long = vec![b'a'; SCRIPT_LINE_MAX];
        long[..2].copy_from_slice(SCRIPT_MAGIC);
        long.push(b'\n');
        assert_eq!(interpreter(&long), None);
    }

    #[test]
    fn runs_a_script_through_its_interpreter() {
        let dir = std::env::temp_dir().join(format!("rosemary-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, text: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_str().unwrap().to_string()
        };
        let argv = [b"zero".to_vec(), b"one\xff".to_vec()];
        let good = script("good", "#!/bin/sh -e\n");
        let program = Program::open(&good, &argv).unwrap();
        assert_eq!(program.main.path, "/bin/sh");
        assert_eq!(
            program.argv,
            [b"/bin/sh".as_slice(), b"-e", good.as_bytes(), b"one\xff"]
        );
        let nested = script("nested", &format!("#!{good}\n"));
        assert!(matches!(
            Program::open(&nested, &argv),
            Err(ExecError::BadScript(_))
        ));
        let text = script("text", "echo hi\n");
        assert!(matches!(
            Program::open(&text, &argv),
            Err(ExecError::Macho(..))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
