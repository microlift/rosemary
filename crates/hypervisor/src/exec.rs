//! `execve` as xnu performs it: map the executable and its dynamic linker with
//! `machish`, build the initial stack, and report where EL0 starts.

use machish::image::{LoadCommand, MachObject, map_segments, protect_segments};
use machish::memory::{AddressSpace, Placement, Prot, ProtectionPolicy};
use machish::raw::Word;
use machish::spec::NativelyExecutable;
use machish::spec::arch::Arm64;

use crate::space::{Backing, GuestSpace};

type Spec = NativelyExecutable<Arm64>;

/// Top of the main thread's stack, where xnu puts it for arm64 processes.
pub const USER_STACK_TOP: u64 = 0x1_6fe0_0000;
const USER_STACK_SIZE: u64 = 8 << 20;
/// An unmapped page below the stack so overflow faults.
const STACK_GUARD: u64 = 0x4000;
const STACK_ALIGN: u64 = 16;

#[derive(Debug)]
pub enum ExecError {
    Io(String, std::io::Error),
    Macho(String, machish::Error),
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
}

struct Loaded {
    base: u64,
    entry: Option<machish::image::EntryPoint>,
    entry_address: Option<u64>,
    dylinker: Option<String>,
}

/// xnu always slides the dynamic linker, whether or not it is `MH_PIE`.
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

fn load(space: &mut GuestSpace, path: &str, slide: bool) -> Result<Loaded, ExecError> {
    let file = std::fs::read(path).map_err(|e| ExecError::Io(path.into(), e))?;
    let spec = NativelyExecutable(Arm64);
    let err = |e| ExecError::Macho(path.into(), e);
    let bytes = machish::fat::select(&file, &spec).map_err(err)?;
    let obj = MachObject::<Spec>::parse(bytes, spec).map_err(err)?;

    let mapped = if slide {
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

    let mut dylinker = None;
    for cmd in &obj.commands {
        match cmd {
            // machish leaves page zero unmapped; here it must exist so low
            // addresses fault rather than becoming available to mmap.
            LoadCommand::Segment(seg) if seg.is_page_zero() && seg.vmsize > 0 => {
                let start = seg.vmaddr.wrapping_add(mapped.slide);
                if space.is_free(start, seg.vmsize) {
                    space.insert(start, seg.vmsize, Prot::NONE, Backing::Anon);
                }
            }
            LoadCommand::Dylinker(p) => dylinker = Some((*p).to_string()),
            _ => {}
        }
    }
    Ok(Loaded {
        base: mapped.base,
        entry: mapped.entry_command,
        entry_address: mapped.entry,
        dylinker,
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

/// Load `path` and its dynamic linker and build the stack xnu would.
pub fn exec(
    space: &mut GuestSpace,
    path: &str,
    argv: &[String],
    envp: &[String],
) -> Result<Exec, ExecError> {
    let main = load(space, path, false)?;
    let (pc, dyld) = match &main.dylinker {
        Some(dyld_path) => {
            let dyld = load(space, dyld_path, true)?;
            (
                dyld.entry_address.ok_or(ExecError::NoEntryPoint)?,
                Some((dyld_path.clone(), dyld.base)),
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

    let mut apple = vec![format!("executable_path={path}")];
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
    let sp = build_stack(space, main.base, dyld.is_some(), argv, envp, &apple)
        .ok_or(ExecError::Stack)?;
    Ok(Exec {
        pc,
        sp,
        main_header: main.base,
        dyld,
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
    argv: &[String],
    envp: &[String],
    apple: &[String],
) -> Option<u64> {
    let mut top = USER_STACK_TOP;
    let mut push_str = |space: &mut GuestSpace, s: &str| -> Option<u64> {
        top -= s.len() as u64 + 1;
        space
            .copy_out(top, s.as_bytes(), crate::space::Access::Write)
            .ok()?;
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
        .map(|s| push_str(space, s))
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
