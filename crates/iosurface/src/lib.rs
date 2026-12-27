//! IOSurface: a block of pixel memory with a size, a layout and a use count.
//!
//! On a Mac the memory is shared with the window server and the GPU. Here it is
//! a host shared-memory object, which another process maps through the Mach
//! port `IOSurfaceCreateMachPort` makes: a send right to a memory entry on the
//! object. The object starts with a header every mapping shares - the layout
//! and the counts the kernel keeps on a Mac - and the pixels follow it. What
//! has to be exact is the layout a program reads back and the use count, which
//! is how a program such as Qt's layer backing store decides whether a buffer
//! is still on screen and it must draw into another one.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use libc::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::any::Any;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use corefoundation::base::{CFTypeID, CFTypeRef};
use darwin::mach::local::{VM_PROT_READ, VM_PROT_WRITE};
use darwin::mach::space::{MACH_PORT_NULL, Name};
use darwin::wait_word::{self as wait, Scope, WakeCount};
use objc::class::Class;
use objc::object::Id;

/// `IOReturn` values.
const SUCCESS: i32 = 0;
/// `kIOReturnBadArgument`.
const BAD_ARGUMENT: i32 = 0xe00002c2_u32 as i32;
/// `kIOReturnNotLocked`.
const NOT_LOCKED: i32 = 0xe00002cd_u32 as i32;

/// `kIOSurfaceLockReadOnly`: an unlock of this kind leaves the seed alone.
pub const LOCK_READ_ONLY: u32 = 1;

/// `kCVPixelFormatType_32BGRA`: premultiplied B, G, R, A in memory order.
pub const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// `kCVPixelFormatType_32RGBA`: premultiplied R, G, B, A in memory order.
pub const PIXEL_FORMAT_RGBA: u32 = u32::from_be_bytes(*b"RGBA");

/// Row and allocation alignment. Any alignment is correct as long as
/// `IOSurfaceAlignProperty`, `IOSurfaceGetPropertyAlignment` and
/// `IOSurfaceCreate` agree on it; a cache line keeps rows friendly to SIMD
/// copies.
const ROW_ALIGNMENT: usize = 64;
const PAGE: usize = 4096;

/// The largest width or height `IOSurfaceGetPropertyMaximum` admits.
const MAX_EXTENT: usize = 16384;
const MAX_BYTES_PER_ELEMENT: usize = 16;

/// The most planes a surface here has. No CoreVideo pixel format has more:
/// luma, two of chroma and alpha.
pub const MAX_PLANES: usize = 4;

/// The property keys, as `(Mach-O name, text)`. The texts are Apple's: a
/// program may build a key with `CFSTR` instead of importing it, and the two
/// have to compare equal.
const KEYS: &[(&str, &str)] = &[
    ("_kIOSurfaceAllocSize", ALLOC_SIZE),
    ("_kIOSurfaceWidth", WIDTH),
    ("_kIOSurfaceHeight", HEIGHT),
    ("_kIOSurfaceBytesPerRow", BYTES_PER_ROW),
    ("_kIOSurfaceBytesPerElement", BYTES_PER_ELEMENT),
    ("_kIOSurfaceElementWidth", ELEMENT_WIDTH),
    ("_kIOSurfaceElementHeight", ELEMENT_HEIGHT),
    ("_kIOSurfaceOffset", OFFSET),
    ("_kIOSurfacePixelFormat", PIXEL_FORMAT),
    ("_kIOSurfacePlaneInfo", PLANE_INFO),
    ("_kIOSurfacePlaneWidth", PLANE_WIDTH),
    ("_kIOSurfacePlaneHeight", PLANE_HEIGHT),
    ("_kIOSurfacePlaneBytesPerElement", PLANE_BYTES_PER_ELEMENT),
    ("_kIOSurfacePlaneBytesPerRow", PLANE_BYTES_PER_ROW),
    ("_kIOSurfacePlaneElementWidth", PLANE_ELEMENT_WIDTH),
    ("_kIOSurfacePlaneElementHeight", PLANE_ELEMENT_HEIGHT),
    ("_kIOSurfacePlaneOffset", PLANE_OFFSET),
    ("_kIOSurfacePlaneSize", PLANE_SIZE),
    ("_kIOSurfaceCacheMode", "IOSurfaceCacheMode"),
    ("_kIOSurfaceIsGlobal", "IOSurfaceIsGlobal"),
    (
        "_kIOSurfacePixelSizeCastingAllowed",
        "IOSurfacePixelSizeCastingAllowed",
    ),
];

const ALLOC_SIZE: &str = "IOSurfaceAllocSize";
const WIDTH: &str = "IOSurfaceWidth";
const HEIGHT: &str = "IOSurfaceHeight";
const BYTES_PER_ROW: &str = "IOSurfaceBytesPerRow";
const BYTES_PER_ELEMENT: &str = "IOSurfaceBytesPerElement";
const ELEMENT_WIDTH: &str = "IOSurfaceElementWidth";
const ELEMENT_HEIGHT: &str = "IOSurfaceElementHeight";
const OFFSET: &str = "IOSurfaceOffset";
const PIXEL_FORMAT: &str = "IOSurfacePixelFormat";
const PLANE_INFO: &str = "IOSurfacePlaneInfo";
const PLANE_WIDTH: &str = "IOSurfacePlaneWidth";
const PLANE_HEIGHT: &str = "IOSurfacePlaneHeight";
const PLANE_BYTES_PER_ELEMENT: &str = "IOSurfacePlaneBytesPerElement";
const PLANE_BYTES_PER_ROW: &str = "IOSurfacePlaneBytesPerRow";
const PLANE_ELEMENT_WIDTH: &str = "IOSurfacePlaneElementWidth";
const PLANE_ELEMENT_HEIGHT: &str = "IOSurfacePlaneElementHeight";
const PLANE_OFFSET: &str = "IOSurfacePlaneOffset";
const PLANE_SIZE: &str = "IOSurfacePlaneSize";

/// The data symbols this crate publishes.
pub fn data_symbols() -> Vec<(String, u64)> {
    corefoundation::bootstrap();
    corefoundation::base::string_globals(KEYS)
}

#[repr(C)]
struct Surface {
    isa: *const c_void,
    state: State,
}

/// Marks a memory object as a surface this runtime made, so that a memory
/// entry on anything else is not taken for one.
const MAGIC: u64 = u64::from_be_bytes(*b"RMIOSurf");

/// The generation once it can no longer advance, after which publications
/// are no longer tracked.
const EXHAUSTED: u64 = u64::MAX;

/// One plane of a planar surface.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Plane {
    width: u64,
    height: u64,
    bytes_per_element: u64,
    bytes_per_row: u64,
    element_width: u64,
    element_height: u64,
    /// From the start of the allocation, whatever the surface's own offset.
    offset: u64,
}

impl Plane {
    /// The bytes one row of elements needs, or `None` for a plane no surface
    /// can have.
    fn row(&self) -> Option<u64> {
        let extent = 1..=MAX_EXTENT as u64;
        let element = 1..=MAX_BYTES_PER_ELEMENT as u64;
        (extent.contains(&self.width)
            && extent.contains(&self.height)
            && element.contains(&self.bytes_per_element)
            && self.element_width > 0
            && self.element_height > 0)
            .then(|| self.width.div_ceil(self.element_width) * self.bytes_per_element)
    }

    /// The bytes all its rows take, or `None` where they do not hold it.
    fn size(&self) -> Option<u64> {
        if self.bytes_per_row < self.row()? {
            return None;
        }
        self.bytes_per_row
            .checked_mul(self.height.div_ceil(self.element_height))
    }
}

/// The start of a surface's memory object, which every process mapping it
/// shares: the layout its creator made, and the counts a Mac's kernel keeps.
#[repr(C)]
struct Shared {
    magic: u64,
    /// The creator's host pid and the `IOSurfaceID` it gave the surface, which
    /// together name the surface in any process.
    origin: u32,
    id: u32,
    /// Where the pixel allocation starts in the object: a host page, as a
    /// mapping has to.
    header: u64,
    width: u64,
    height: u64,
    bytes_per_element: u64,
    bytes_per_row: u64,
    element_width: u64,
    element_height: u64,
    offset: u64,
    alloc_size: u64,
    pixel_format: u32,
    /// How many of `planes` there are: none for a surface that is not planar.
    plane_count: u32,
    planes: [Plane; MAX_PLANES],
    use_count: AtomicI32,
    seed: AtomicU32,
    /// Write locks held now in every process. Only a writer can leave a
    /// publication half done, so readers never hold a snapshot back.
    writers: AtomicU32,
    /// Advanced as each writer locks, after `writers`, so a copy made without
    /// any lock can tell whether a writer started while it ran.
    write_epoch: AtomicU64,
    /// Completed write publications, independent of the public 32-bit seed,
    /// which can wrap.
    generation: AtomicU64,
    /// Devices reading the pixels now, which a writer's lock waits out.
    gpu_readers: AtomicU32,
}

impl Shared {
    /// Sleep until no device reads the pixels. The caller counted itself as a
    /// writer first, so a read starting now backs out; the reader that drops
    /// the count to zero wakes this from whichever process it is in.
    fn wait_for_gpu_readers(&self) {
        let _host = darwin::syscall::ScopedHostSyscallContext::new();
        loop {
            let readers = self.gpu_readers.load(Ordering::SeqCst);
            if readers == 0 {
                return;
            }
            // SAFETY: the header lives in a mapping as long as `self`.
            let _ = unsafe { wait::wait_u32(&self.gpu_readers, readers, None, Scope::Shared) };
        }
    }

    /// Whether this is a surface's header whose layout fits in `size` bytes
    /// of object: another process wrote it, so it is checked like input.
    fn describes(&self, size: u64) -> bool {
        let in_range = self.magic == MAGIC && self.header >= size_of::<Shared>() as u64;
        let whole = Plane {
            width: self.width,
            height: self.height,
            bytes_per_element: self.bytes_per_element,
            bytes_per_row: self.bytes_per_row,
            element_width: self.element_width,
            element_height: self.element_height,
            offset: self.offset,
        };
        let fits = || {
            let end = |plane: &Plane| plane.offset.checked_add(plane.size()?);
            let planes = self.planes.get(..self.plane_count as usize)?;
            // A planar surface's own rows describe no memory.
            let held = match planes {
                [] => end(&whole)? <= self.alloc_size,
                _ => {
                    whole.size()?;
                    self.offset <= self.alloc_size
                        && planes
                            .iter()
                            .all(|plane| end(plane).is_some_and(|end| end <= self.alloc_size))
                }
            };
            Some(held && self.header.checked_add(self.alloc_size)? <= size)
        };
        in_range && fits() == Some(true)
    }
}

struct State {
    id: u32,
    width: usize,
    height: usize,
    bytes_per_element: usize,
    bytes_per_row: usize,
    element_width: usize,
    element_height: usize,
    pixel_format: u32,
    offset: usize,
    /// Empty for a surface that is not planar.
    planes: Vec<Plane>,
    alloc_size: usize,
    /// The pixel allocation, `Shared::header` bytes into `mapping`.
    memory: *mut u8,
    /// This process's mapping of the whole object, which starts with `Shared`.
    mapping: *mut u8,
    mapped: usize,
    object: OwnedFd,
    cpu_access: Mutex<CpuAccess>,
    /// What a device shows the pixels with, made the first time it is asked.
    gpu_picture: OnceLock<Option<Arc<dyn Any + Send + Sync>>>,
    /// `IOSurfaceSetValue`'s pairs, both retained.
    ///
    /// FIXME (ACCURACY): kept by each process, where a Mac keeps them with the
    /// surface, so another process's lookup does not see them.
    values: Mutex<Vec<(usize, usize)>>,
}

impl State {
    /// The state of the surface whose object is `object`, mapped `mapped`
    /// bytes long at `mapping` and holding a header that describes it.
    fn new(object: OwnedFd, mapping: *mut u8, mapped: usize) -> State {
        // SAFETY: the caller's mapping starts with a header.
        let shared = unsafe { &*mapping.cast::<Shared>() };
        State {
            id: shared.id,
            width: shared.width as usize,
            height: shared.height as usize,
            bytes_per_element: shared.bytes_per_element as usize,
            bytes_per_row: shared.bytes_per_row as usize,
            element_width: shared.element_width as usize,
            element_height: shared.element_height as usize,
            pixel_format: shared.pixel_format,
            offset: shared.offset as usize,
            planes: shared.planes[..shared.plane_count as usize].to_vec(),
            alloc_size: shared.alloc_size as usize,
            // SAFETY: the header says the allocation lies inside the mapping.
            memory: unsafe { mapping.add(shared.header as usize) },
            mapping,
            mapped,
            object,
            cpu_access: Mutex::new(CpuAccess {
                locks: 0,
                writers: 0,
                identity: Arc::new(()),
                cached: None,
            }),
            gpu_picture: OnceLock::new(),
            values: Mutex::new(Vec::new()),
        }
    }

    fn gpu_memory(&self) -> Option<GpuMemory> {
        packed_layout(self).ok()?;
        let dma_buf = starnix::memory::dma_buf(&self.object, self.mapped as u64).ok()?;
        let pages = Arc::new(Pages {
            at: map(&self.object, self.mapped)?,
            len: self.mapped,
        });
        Some(GpuMemory {
            dma_buf,
            offset: self.shared().header + self.offset as u64,
            bytes_per_row: self.bytes_per_row as u64,
            width: u32::try_from(self.width).ok()?,
            height: u32::try_from(self.height).ok()?,
            pixel_format: self.pixel_format,
            pages,
        })
    }

    fn shared(&self) -> &Shared {
        // SAFETY: the mapping starts with the header and outlives `self`.
        unsafe { &*self.mapping.cast::<Shared>() }
    }

    /// The publication generation, or `None` once it is exhausted.
    fn generation(&self) -> Option<u64> {
        Some(self.shared().generation.load(Ordering::Acquire)).filter(|g| *g != EXHAUSTED)
    }

    fn writing(&self) -> bool {
        self.shared().writers.load(Ordering::SeqCst) != 0
    }
}

struct CpuAccess {
    /// Locks this process holds, which its unlocks are checked against.
    locks: usize,
    /// How many of them are write locks, counted in `Shared::writers` too.
    writers: u32,
    /// Replaced when a revalidation finds bytes written without a lock, which
    /// leave the generation alone, so older snapshots stop matching.
    identity: Arc<()>,
    /// One immutable image per surface publication, shared across layers.
    cached: Option<CachedSnapshot>,
}

/// `len` bytes of `object`, shared and writable.
fn map(object: &OwnedFd, len: usize) -> Option<*mut u8> {
    // SAFETY: a new shared mapping at no fixed address displaces nothing.
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            object.as_raw_fd(),
            0,
        )
    };
    (at != libc::MAP_FAILED).then_some(at.cast())
}

fn unmap(at: *mut u8, len: usize) {
    // SAFETY: a mapping `map` made, which nothing uses any more.
    unsafe { libc::munmap(at.cast(), len) };
}

impl Drop for State {
    fn drop(&mut self) {
        unmap(self.mapping, self.mapped);
        for (key, value) in self
            .values
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            release(key as CFTypeRef);
            release(value as CFTypeRef);
        }
    }
}

fn class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let p = *CLASS.get_or_init(|| {
        corefoundation::bootstrap();
        // Apple's `IOSurfaceRef` is toll-free bridged to the `IOSurface` class.
        let class = corefoundation::base::register(c"IOSurface", None, size_of::<Surface>(), true);
        class.replace_method(
            objc::sel::get("dealloc"),
            dealloc as *const c_void,
            c"v16@0:8",
        );
        objc::class::ptr(class) as usize
    });
    // SAFETY: a leaked class registered above.
    unsafe { &*(p as *const Class) }
}

/// Every live surface in this process by its creator's pid and `IOSurfaceID`,
/// for `IOSurfaceLookup` and so a surface arriving twice is one object.
///
/// FIXME (ACCURACY): IDs are numbered by each process, where a Mac numbers
/// them across the system, so `IOSurfaceLookup` of an ID that two processes
/// both gave out answers whichever surface this process came across first.
static IDS: Mutex<Vec<(u32, u32, usize)>> = Mutex::new(Vec::new());

unsafe extern "C" fn dealloc(receiver: Id, _sel: objc::sel::Sel) {
    // SAFETY: `-dealloc` of an `IOSurface`, whose body is `Surface`.
    let surface = unsafe { &mut *(receiver as *mut Surface) };
    IDS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(_, _, object)| *object != receiver as usize);
    // SAFETY: initialized by `IOSurfaceCreate` and dropped only here.
    unsafe { std::ptr::drop_in_place(&mut surface.state) };
    objc::arc::finalize(receiver);
}

fn state<'a>(surface: CFTypeRef) -> Option<&'a State> {
    // SAFETY: null or an object a guest received from this runtime.
    let is_surface =
        !surface.is_null() && unsafe { corefoundation::base::is_kind_of(surface, class()) };
    // SAFETY: checked to be an `IOSurface`, whose body is `Surface`.
    is_surface.then(|| unsafe { &(*(surface as *const Surface)).state })
}

fn release(object: CFTypeRef) {
    if !object.is_null() {
        // SAFETY: an object this crate retained.
        unsafe { corefoundation::api::CFRelease(object) };
    }
}

fn retain(object: CFTypeRef) -> CFTypeRef {
    match object.is_null() {
        true => object,
        // SAFETY: a live CF object.
        false => unsafe { corefoundation::api::CFRetain(object) },
    }
}

fn key(text: &str) -> CFTypeRef {
    corefoundation::base::interned_name(text) as usize as CFTypeRef
}

/// An integer property of `properties`, or `None` where it is absent or not a
/// number.
fn number(properties: CFTypeRef, name: &str) -> Option<i64> {
    // SAFETY: a dictionary the caller passed, and a key this crate made.
    let value = unsafe { corefoundation::api::CFDictionaryGetValue(properties, key(name)) };
    // SAFETY: null or a CF object from the dictionary.
    unsafe { corefoundation::collections::number(value) }.map(|n| n.as_i64())
}

fn has(properties: CFTypeRef, name: &str) -> bool {
    // SAFETY: as in `number`.
    !unsafe { corefoundation::api::CFDictionaryGetValue(properties, key(name)) }.is_null()
}

fn alignment_of(name: &str) -> usize {
    match name {
        BYTES_PER_ROW | PLANE_BYTES_PER_ROW => ROW_ALIGNMENT,
        ALLOC_SIZE | PLANE_OFFSET => PAGE,
        _ => 1,
    }
}

/// The name of a property key, if it is one of Apple's.
fn key_name(key: CFTypeRef) -> Option<&'static str> {
    KEYS.iter().map(|(_, text)| *text).find(|text| {
        // SAFETY: null or a CF object the caller passed.
        unsafe { corefoundation::api::CFEqual(key, self::key(text)) != 0 }
    })
}

fn refuse(what: &str) -> CFTypeRef {
    eprintln!("rosemary: IOSurfaceCreate: {what}; no surface is made");
    std::ptr::null()
}

/// The planes `info`, a `kIOSurfacePlaneInfo` array, asks for, and where the
/// last of their memory ends. `None` where they are not a surface's.
fn planes(info: CFTypeRef) -> Option<(Vec<Plane>, u64)> {
    // SAFETY: an object from the caller's dictionary.
    let info = unsafe { corefoundation::collections::array(info) }?;
    let mut planes = Vec::new();
    let mut taken: Vec<std::ops::Range<u64>> = Vec::new();
    let mut end = 0;
    for &properties in info.values.iter() {
        // SAFETY: an element of a live array.
        unsafe { corefoundation::collections::dictionary(properties) }?;
        // Absent is fine; negative is not.
        let given = |name| match number(properties, name) {
            Some(value) => u64::try_from(value).ok().map(Some),
            None => Some(None),
        };
        let mut plane = Plane {
            width: given(PLANE_WIDTH)??,
            height: given(PLANE_HEIGHT)??,
            bytes_per_element: given(PLANE_BYTES_PER_ELEMENT)?.unwrap_or(1),
            bytes_per_row: 0,
            element_width: given(PLANE_ELEMENT_WIDTH)?.unwrap_or(1),
            element_height: given(PLANE_ELEMENT_HEIGHT)?.unwrap_or(1),
            offset: match given(PLANE_OFFSET)? {
                Some(offset) => offset,
                None => u64::checked_next_multiple_of(end, PAGE as u64)?,
            },
        };
        plane.bytes_per_row = match given(PLANE_BYTES_PER_ROW)? {
            Some(row) => row,
            None => plane.row()?.next_multiple_of(ROW_ALIGNMENT as u64),
        };
        let needed = plane.size()?;
        let size = given(PLANE_SIZE)?.unwrap_or(needed);
        let range = plane.offset..plane.offset.checked_add(size)?;
        let overlaps =
            |other: &std::ops::Range<u64>| other.start < range.end && range.start < other.end;
        if size < needed || taken.iter().any(overlaps) {
            return None;
        }
        end = end.max(range.end);
        taken.push(range);
        planes.push(plane);
    }
    (!planes.is_empty()).then_some((planes, end))
}

/// `IOSurfaceRef IOSurfaceCreate(CFDictionaryRef properties)`.
pub unsafe extern "C" fn IOSurfaceCreate(properties: CFTypeRef) -> CFTypeRef {
    if properties.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a dictionary the caller passed, and a key this crate made.
    let info = unsafe { corefoundation::api::CFDictionaryGetValue(properties, key(PLANE_INFO)) };
    let planar = match info.is_null() {
        true => None,
        false => match planes(info) {
            Some(planar) => Some(planar),
            None => return refuse("kIOSurfacePlaneInfo describes no planes a surface can have"),
        },
    };
    if let Some((planes, _)) = &planar
        && planes.len() > MAX_PLANES
    {
        return refuse(&format!(
            "{} planes are more than the {MAX_PLANES} supported",
            planes.len()
        ));
    }
    let positive = |name, default: i64| {
        let value = number(properties, name).unwrap_or(default);
        usize::try_from(value).ok().filter(|v| *v > 0)
    };
    let (Some(width), Some(height)) = (positive(WIDTH, 0), positive(HEIGHT, 0)) else {
        return std::ptr::null();
    };
    // Apple's documented defaults: one byte per element, one-by-one elements.
    let (Some(bytes_per_element), Some(element_width), Some(element_height)) = (
        positive(BYTES_PER_ELEMENT, 1),
        positive(ELEMENT_WIDTH, 1),
        positive(ELEMENT_HEIGHT, 1),
    ) else {
        return std::ptr::null();
    };
    if width > MAX_EXTENT || height > MAX_EXTENT || bytes_per_element > MAX_BYTES_PER_ELEMENT {
        return refuse(&format!(
            "{width}x{height} at {bytes_per_element} bytes per element is past the maximum"
        ));
    }
    let Some(minimum_row) = width.div_ceil(element_width).checked_mul(bytes_per_element) else {
        return std::ptr::null();
    };
    let requested_row = number(properties, BYTES_PER_ROW)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let Some(bytes_per_row) = requested_row
        .max(minimum_row)
        .checked_next_multiple_of(ROW_ALIGNMENT)
    else {
        return std::ptr::null();
    };
    let offset = number(properties, OFFSET)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let rows = height.div_ceil(element_height);
    let Some(needed) = bytes_per_row
        .checked_mul(rows)
        .and_then(|bytes| bytes.checked_add(offset))
    else {
        return std::ptr::null();
    };
    let requested_size = number(properties, ALLOC_SIZE)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let alloc_size = match &planar {
        None => requested_size.max(needed).checked_next_multiple_of(PAGE),
        // The planes are all of a planar surface's memory, and a size too
        // small for them is an error rather than a floor.
        Some((_, end)) => {
            usize::try_from(*end)
                .ok()
                .and_then(|end| match has(properties, ALLOC_SIZE) {
                    true => Some(requested_size).filter(|size| *size >= end),
                    false => end.checked_next_multiple_of(PAGE),
                })
        }
    };
    let Some(alloc_size) = alloc_size.filter(|size| offset <= *size) else {
        return std::ptr::null();
    };
    let header = starnix::system::page_size() as usize;
    // The guest's allocation keeps macOS's page size; a device takes the
    // memory in whole host pages, of which the header is one.
    let Some(total) = header
        .checked_add(alloc_size)
        .and_then(|total| total.checked_next_multiple_of(header))
    else {
        return std::ptr::null();
    };
    let Ok(object) = starnix::memory::object(total as u64) else {
        return refuse(&format!("{total} bytes of shared memory could not be made"));
    };
    let Some(mapping) = map(&object, total) else {
        return refuse(&format!(
            "{total} bytes of shared memory could not be mapped"
        ));
    };
    let pixel_format = number(properties, PIXEL_FORMAT).map_or(0, |v| v as u32);

    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let origin = std::process::id();
    let given = planar.map_or(Vec::new(), |(planes, _)| planes);
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[..given.len()].copy_from_slice(&given);
    // SAFETY: a fresh mapping of at least a page, which a header fits in.
    unsafe {
        mapping.cast::<Shared>().write(Shared {
            magic: MAGIC,
            origin,
            id,
            header: header as u64,
            width: width as u64,
            height: height as u64,
            bytes_per_element: bytes_per_element as u64,
            bytes_per_row: bytes_per_row as u64,
            element_width: element_width as u64,
            element_height: element_height as u64,
            offset: offset as u64,
            alloc_size: alloc_size as u64,
            pixel_format,
            plane_count: given.len() as u32,
            planes,
            use_count: AtomicI32::new(0),
            seed: AtomicU32::new(0),
            writers: AtomicU32::new(0),
            write_epoch: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            gpu_readers: AtomicU32::new(0),
        })
    };
    let surface = surface(State::new(object, mapping, total));
    IDS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((origin, id, surface as usize));
    surface
}

/// A new `IOSurface` object around `state`.
fn surface(state: State) -> CFTypeRef {
    // SAFETY: `Surface` is the registered layout.
    let surface = unsafe { corefoundation::base::allocate::<Surface>(class()) };
    // SAFETY: a fresh, zeroed allocation whose state is written once here.
    unsafe { std::ptr::write(&mut (*surface).state, state) };
    surface as CFTypeRef
}

/// `IOSurfaceRef IOSurfaceLookup(IOSurfaceID)`: retained, as the name's
/// "create rule" sibling says.
pub unsafe extern "C" fn IOSurfaceLookup(id: u32) -> CFTypeRef {
    let ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
    ids.iter()
        .find(|(_, candidate, _)| *candidate == id)
        .map_or(std::ptr::null(), |(_, _, object)| {
            retain(*object as CFTypeRef)
        })
}

/// `mach_port_t IOSurfaceCreateMachPort(IOSurfaceRef)`: a send right another
/// process can look the surface up from.
pub unsafe extern "C" fn IOSurfaceCreateMachPort(surface: CFTypeRef) -> Name {
    let Some(state) = state(surface) else {
        return MACH_PORT_NULL;
    };
    let Ok(object) = state.object.try_clone() else {
        return MACH_PORT_NULL;
    };
    let protection = VM_PROT_READ | VM_PROT_WRITE;
    darwin::mach::entry::adopt(object, 0, state.mapped as u64, protection, false)
}

/// `IOSurfaceRef IOSurfaceLookupFromMachPort(mach_port_t)`: retained, and the
/// object this process already has for the surface if there is one.
pub unsafe extern "C" fn IOSurfaceLookupFromMachPort(port: Name) -> CFTypeRef {
    let Ok(entry) = darwin::mach::entry::lookup(port) else {
        return std::ptr::null();
    };
    let writable = VM_PROT_READ | VM_PROT_WRITE;
    let whole = entry.offset == 0 && !entry.is_copy() && entry.protection & writable == writable;
    let Some(size) = usize::try_from(entry.size)
        .ok()
        .filter(|size| whole && *size >= size_of::<Shared>())
    else {
        return std::ptr::null();
    };
    // SAFETY: the entry's descriptor, open for as long as `entry` is held.
    let fd = unsafe { BorrowedFd::borrow_raw(entry.object.fd()) };
    let Ok(object) = fd.try_clone_to_owned() else {
        return std::ptr::null();
    };
    let Some(mapping) = map(&object, size) else {
        return std::ptr::null();
    };
    // SAFETY: at least a header's worth of mapping.
    let shared = unsafe { &*mapping.cast::<Shared>() };
    if !shared.describes(entry.size) {
        unmap(mapping, size);
        return std::ptr::null();
    }
    let mut ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
    let known = ids
        .iter()
        .find(|(origin, id, _)| (*origin, *id) == (shared.origin, shared.id));
    if let Some((_, _, object)) = known {
        let known = retain(*object as CFTypeRef);
        unmap(mapping, size);
        return known;
    }
    let (origin, id) = (shared.origin, shared.id);
    let surface = surface(State::new(object, mapping, size));
    ids.push((origin, id, surface as usize));
    surface
}

pub unsafe extern "C" fn IOSurfaceGetID(surface: CFTypeRef) -> u32 {
    state(surface).map_or(0, |s| s.id)
}

pub unsafe extern "C" fn IOSurfaceGetTypeID() -> CFTypeID {
    corefoundation::base::type_id(class())
}

/// `IOReturn IOSurfaceLock(IOSurfaceRef, IOSurfaceLockOptions, uint32_t *seed)`.
pub unsafe extern "C" fn IOSurfaceLock(surface: CFTypeRef, options: u32, seed: *mut u32) -> i32 {
    let Some(state) = state(surface) else {
        return BAD_ARGUMENT;
    };
    let shared = state.shared();
    let mut access = state.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
    let Some(locks) = access.locks.checked_add(1) else {
        return BAD_ARGUMENT;
    };
    access.locks = locks;
    let writing = options & LOCK_READ_ONLY == 0;
    if writing {
        access.writers += 1;
        // Counted before the epoch moves: see `open_gate`.
        shared.writers.fetch_add(1, Ordering::SeqCst);
        shared.write_epoch.fetch_add(1, Ordering::SeqCst);
    }
    drop(access);
    // As a Mac's lock waits for the GPU: what a device is reading must not
    // change under it. Counted as a writer first, so no new read starts.
    if writing {
        shared.wait_for_gpu_readers();
    }
    if !seed.is_null() {
        // SAFETY: the caller's out-pointer.
        unsafe { *seed = shared.seed.load(Ordering::Acquire) };
    }
    SUCCESS
}

/// `IOSurfaceUnlock`: a write lock ending is a modification, which is what the
/// seed counts.
pub unsafe extern "C" fn IOSurfaceUnlock(surface: CFTypeRef, options: u32, seed: *mut u32) -> i32 {
    let Some(state) = state(surface) else {
        return BAD_ARGUMENT;
    };
    let shared = state.shared();
    let mut access = state.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
    if access.locks == 0 {
        return NOT_LOCKED;
    }
    access.locks -= 1;
    if options & LOCK_READ_ONLY == 0 {
        shared.seed.fetch_add(1, Ordering::AcqRel);
        let _ = shared
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n != EXHAUSTED).then(|| n + 1)
            });
        if access.writers > 0 {
            access.writers -= 1;
            shared.writers.fetch_sub(1, Ordering::SeqCst);
        }
    }
    if access.locks == 0 {
        // Unlock options that did not match the lock's must not strand a writer.
        shared.writers.fetch_sub(access.writers, Ordering::SeqCst);
        access.writers = 0;
    }
    if !seed.is_null() {
        // SAFETY: the caller's out-pointer.
        unsafe { *seed = shared.seed.load(Ordering::Acquire) };
    }
    SUCCESS
}

pub unsafe extern "C" fn IOSurfaceGetSeed(surface: CFTypeRef) -> u32 {
    state(surface).map_or(0, |s| s.shared().seed.load(Ordering::Acquire))
}

pub unsafe extern "C" fn IOSurfaceGetAllocSize(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.alloc_size)
}

pub unsafe extern "C" fn IOSurfaceGetWidth(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.width)
}

pub unsafe extern "C" fn IOSurfaceGetHeight(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.height)
}

pub unsafe extern "C" fn IOSurfaceGetBytesPerElement(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.bytes_per_element)
}

pub unsafe extern "C" fn IOSurfaceGetBytesPerRow(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.bytes_per_row)
}

pub unsafe extern "C" fn IOSurfaceGetElementWidth(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.element_width)
}

pub unsafe extern "C" fn IOSurfaceGetElementHeight(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.element_height)
}

pub unsafe extern "C" fn IOSurfaceGetPixelFormat(surface: CFTypeRef) -> u32 {
    state(surface).map_or(0, |s| s.pixel_format)
}

/// The base address, which a caller may use whether or not it holds a lock -
/// the lock is a coherency promise, not an access check.
pub unsafe extern "C" fn IOSurfaceGetBaseAddress(surface: CFTypeRef) -> *mut c_void {
    state(surface).map_or(std::ptr::null_mut(), |s| {
        // SAFETY: the offset lies inside the allocation, which covers it.
        unsafe { s.memory.add(s.offset) }.cast()
    })
}

/// `size_t IOSurfaceGetPlaneCount(IOSurfaceRef)`: zero for a surface that is
/// not planar, and one for a planar surface of one plane.
pub unsafe extern "C" fn IOSurfaceGetPlaneCount(surface: CFTypeRef) -> usize {
    state(surface).map_or(0, |s| s.planes.len())
}

/// The `...OfPlane` forms. A surface with no planes answers plane zero as the
/// non-planar call does; a plane that does not exist is zero.
macro_rules! of_plane {
    ($($name:ident => $whole:ident, $field:ident;)*) => {$(
        pub unsafe extern "C" fn $name(surface: CFTypeRef, plane: usize) -> usize {
            match state(surface) {
                // SAFETY: the caller's surface, as the non-planar call takes it.
                Some(s) if s.planes.is_empty() && plane == 0 => unsafe { $whole(surface) },
                Some(s) => s.planes.get(plane).map_or(0, |plane| plane.$field as usize),
                None => 0,
            }
        }
    )*};
}

of_plane! {
    IOSurfaceGetWidthOfPlane => IOSurfaceGetWidth, width;
    IOSurfaceGetHeightOfPlane => IOSurfaceGetHeight, height;
    IOSurfaceGetBytesPerElementOfPlane => IOSurfaceGetBytesPerElement, bytes_per_element;
    IOSurfaceGetBytesPerRowOfPlane => IOSurfaceGetBytesPerRow, bytes_per_row;
    IOSurfaceGetElementWidthOfPlane => IOSurfaceGetElementWidth, element_width;
    IOSurfaceGetElementHeightOfPlane => IOSurfaceGetElementHeight, element_height;
}

pub unsafe extern "C" fn IOSurfaceGetBaseAddressOfPlane(
    surface: CFTypeRef,
    plane: usize,
) -> *mut c_void {
    match state(surface) {
        // SAFETY: the caller's surface.
        Some(s) if s.planes.is_empty() && plane == 0 => unsafe { IOSurfaceGetBaseAddress(surface) },
        Some(s) => s.planes.get(plane).map_or(std::ptr::null_mut(), |plane| {
            // SAFETY: creation checked that the plane is in the allocation.
            unsafe { s.memory.add(plane.offset as usize) }.cast()
        }),
        None => std::ptr::null_mut(),
    }
}

pub unsafe extern "C" fn IOSurfaceIncrementUseCount(surface: CFTypeRef) {
    if let Some(state) = state(surface) {
        state.shared().use_count.fetch_add(1, Ordering::AcqRel);
    }
}

pub unsafe extern "C" fn IOSurfaceDecrementUseCount(surface: CFTypeRef) {
    if let Some(state) = state(surface) {
        let _ = state
            .shared()
            .use_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n > 0).then(|| n - 1)
            });
    }
}

pub unsafe extern "C" fn IOSurfaceGetUseCount(surface: CFTypeRef) -> i32 {
    state(surface).map_or(0, |s| s.shared().use_count.load(Ordering::Acquire))
}

/// `Boolean IOSurfaceIsInUse(IOSurfaceRef)`: whether anything - here, a
/// layer showing it - holds a use count on it.
pub unsafe extern "C" fn IOSurfaceIsInUse(surface: CFTypeRef) -> u8 {
    u8::from(state(surface).is_some_and(|s| s.shared().use_count.load(Ordering::Acquire) > 0))
}

pub unsafe extern "C" fn IOSurfaceSetValue(surface: CFTypeRef, key: CFTypeRef, value: CFTypeRef) {
    let Some(state) = state(surface) else {
        return;
    };
    if key.is_null() || value.is_null() {
        return;
    }
    let (key, value) = (retain(key) as usize, retain(value) as usize);
    let mut values = state.values.lock().unwrap_or_else(|e| e.into_inner());
    let found = values.iter_mut().find(|(k, _)| {
        // SAFETY: two live CF objects.
        unsafe { corefoundation::api::CFEqual(*k as CFTypeRef, key as CFTypeRef) != 0 }
    });
    match found {
        Some(entry) => {
            let old = std::mem::replace(entry, (key, value));
            drop(values);
            release(old.0 as CFTypeRef);
            release(old.1 as CFTypeRef);
        }
        None => values.push((key, value)),
    }
}

/// `CFTypeRef IOSurfaceCopyValue(IOSurfaceRef, CFStringRef)`, retained.
pub unsafe extern "C" fn IOSurfaceCopyValue(surface: CFTypeRef, key: CFTypeRef) -> CFTypeRef {
    let Some(state) = state(surface) else {
        return std::ptr::null();
    };
    let values = state.values.lock().unwrap_or_else(|e| e.into_inner());
    values
        .iter()
        // SAFETY: a live key and the caller's.
        .find(|(k, _)| unsafe { corefoundation::api::CFEqual(*k as CFTypeRef, key) != 0 })
        .map_or(std::ptr::null(), |(_, v)| retain(*v as CFTypeRef))
}

pub unsafe extern "C" fn IOSurfaceRemoveValue(surface: CFTypeRef, key: CFTypeRef) {
    let Some(state) = state(surface) else {
        return;
    };
    let removed: Vec<(usize, usize)> = {
        let mut values = state.values.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, kept) = std::mem::take(&mut *values)
            .into_iter()
            .partition(|(k, _)| {
                // SAFETY: a live key and the caller's.
                unsafe { corefoundation::api::CFEqual(*k as CFTypeRef, key) != 0 }
            });
        *values = kept;
        gone
    };
    for (k, v) in removed {
        release(k as CFTypeRef);
        release(v as CFTypeRef);
    }
}

/// `IOSurfaceSetValues`: every pair of `dictionary`, over what is there.
pub unsafe extern "C" fn IOSurfaceSetValues(surface: CFTypeRef, dictionary: CFTypeRef) {
    // SAFETY: null or a dictionary the caller passed.
    let Some(pairs) = (unsafe { corefoundation::collections::dictionary(dictionary) })
        .map(|d| d.entries().to_vec())
    else {
        return;
    };
    for (key, value) in pairs {
        // SAFETY: entries of a live dictionary.
        unsafe { IOSurfaceSetValue(surface, key, value) };
    }
}

/// `CFDictionaryRef IOSurfaceCopyAllValues(IOSurfaceRef)`, retained.
pub unsafe extern "C" fn IOSurfaceCopyAllValues(surface: CFTypeRef) -> CFTypeRef {
    let Some(state) = state(surface) else {
        return std::ptr::null();
    };
    let pairs: Vec<(CFTypeRef, CFTypeRef)> = state
        .values
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, v)| (*k as CFTypeRef, *v as CFTypeRef))
        .collect();
    corefoundation::collections::new_dictionary(
        &pairs,
        corefoundation::callbacks::Policy::from_key_callbacks(),
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    )
}

pub unsafe extern "C" fn IOSurfaceRemoveAllValues(surface: CFTypeRef) {
    let Some(state) = state(surface) else {
        return;
    };
    let removed = std::mem::take(&mut *state.values.lock().unwrap_or_else(|e| e.into_inner()));
    for (k, v) in removed {
        release(k as CFTypeRef);
        release(v as CFTypeRef);
    }
}

/// `size_t IOSurfaceAlignProperty(CFStringRef, size_t)`: `value` rounded up to
/// what `IOSurfaceCreate` will make of it.
pub unsafe extern "C" fn IOSurfaceAlignProperty(property: CFTypeRef, value: usize) -> usize {
    let alignment = key_name(property).map_or(1, alignment_of);
    value.checked_next_multiple_of(alignment).unwrap_or(value)
}

pub unsafe extern "C" fn IOSurfaceGetPropertyAlignment(property: CFTypeRef) -> usize {
    key_name(property).map_or(1, alignment_of)
}

pub unsafe extern "C" fn IOSurfaceGetPropertyMaximum(property: CFTypeRef) -> usize {
    let row = MAX_EXTENT * MAX_BYTES_PER_ELEMENT;
    match key_name(property) {
        Some(WIDTH | HEIGHT | ELEMENT_WIDTH | ELEMENT_HEIGHT | PLANE_WIDTH | PLANE_HEIGHT) => {
            MAX_EXTENT
        }
        Some(BYTES_PER_ELEMENT | PLANE_BYTES_PER_ELEMENT) => MAX_BYTES_PER_ELEMENT,
        Some(BYTES_PER_ROW | PLANE_BYTES_PER_ROW) => row,
        Some(ALLOC_SIZE) => row * MAX_EXTENT,
        _ => 0,
    }
}

/// A surface's pixels as a compositor reads them.
#[derive(Clone, Copy, Debug)]
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub bytes_per_row: usize,
    pub bytes_per_element: usize,
    pub pixel_format: u32,
    /// Whether the pixels are in planes, which `data` does not describe.
    pub planar: bool,
    pub data: *const u8,
}

/// `object`'s pixels, or `None` for something that is not a surface.
///
/// The pointer is valid for `bytes_per_row * height` bytes for as long as the
/// caller holds a reference to `object`, unless the surface is planar.
pub fn pixels(object: CFTypeRef) -> Option<Pixels> {
    let state = state(object)?;
    Some(Pixels {
        width: state.width,
        height: state.height,
        bytes_per_row: state.bytes_per_row,
        bytes_per_element: state.bytes_per_element,
        pixel_format: state.pixel_format,
        planar: !state.planes.is_empty(),
        // SAFETY: the offset lies inside the allocation.
        data: unsafe { state.memory.add(state.offset) },
    })
}

/// Owned visible pixels from a completed CPU publication. Padding is omitted.
#[derive(Clone)]
pub struct Snapshot {
    identity: Arc<()>,
    generation: u64,
    published: bool,
    pub width: usize,
    pub height: usize,
    pub pixel_format: u32,
    bytes: Arc<[u8]>,
}

impl Snapshot {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn is_published(&self) -> bool {
        self.published
    }

    /// Whether both hold the very same copy of the pixels, published or not.
    pub fn same_bytes(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.bytes, &other.bytes)
    }

    pub fn same_pixels(&self, other: &Self) -> bool {
        self.published
            && other.published
            && self.width == other.width
            && self.height == other.height
            && self.pixel_format == other.pixel_format
            && Arc::ptr_eq(&self.bytes, &other.bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    Busy,
    Unsupported,
}

/// Generation-only tracking for a surface too large to snapshot as owned pixels.
#[derive(Clone)]
pub struct Publication {
    identity: Arc<()>,
    generation: u64,
}

impl PartialEq for Publication {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation && Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl Eq for Publication {}

/// The surface's last image, held weakly so a pooled surface no layer shows
/// does not pin a full frame for the rest of its life.
struct CachedSnapshot {
    generation: u64,
    published: bool,
    width: usize,
    height: usize,
    pixel_format: u32,
    bytes: Weak<[u8]>,
}

impl CachedSnapshot {
    fn of(snapshot: &Snapshot) -> Self {
        Self {
            generation: snapshot.generation,
            published: snapshot.published,
            width: snapshot.width,
            height: snapshot.height,
            pixel_format: snapshot.pixel_format,
            bytes: Arc::downgrade(&snapshot.bytes),
        }
    }
}

/// `(x, y, width, height)` with the top row first, empty when nothing changed.
pub type ChangedRect = (usize, usize, usize, usize);

const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

/// The visible row length and image size of a packed 32-bit surface, the
/// only kind whose publications are tracked.
fn packed_layout(s: &State) -> Result<(usize, usize), SnapshotError> {
    if !s.planes.is_empty()
        || s.bytes_per_element != 4
        || s.element_width != 1
        || s.element_height != 1
        || !matches!(s.pixel_format, PIXEL_FORMAT_BGRA | PIXEL_FORMAT_RGBA)
    {
        return Err(SnapshotError::Unsupported);
    }
    let row_bytes = s.width.checked_mul(4).ok_or(SnapshotError::Unsupported)?;
    let length = row_bytes
        .checked_mul(s.height)
        .ok_or(SnapshotError::Unsupported)?;
    let end = s
        .bytes_per_row
        .checked_mul(s.height)
        .and_then(|n| n.checked_add(s.offset))
        .ok_or(SnapshotError::Unsupported)?;
    if row_bytes > s.bytes_per_row || end > s.alloc_size {
        return Err(SnapshotError::Unsupported);
    }
    Ok((row_bytes, length))
}

/// Capture completed publication metadata without copying the pixel buffer.
/// The caller holds a reference to `object`.
pub fn publication(object: CFTypeRef) -> Result<Publication, SnapshotError> {
    let s = state(object).ok_or(SnapshotError::Unsupported)?;
    let access = s.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
    if s.writing() {
        return Err(SnapshotError::Busy);
    }
    packed_layout(s)?;
    Ok(Publication {
        identity: access.identity.clone(),
        generation: s.generation().ok_or(SnapshotError::Unsupported)?,
    })
}

fn is_current(object: CFTypeRef, identity: &Arc<()>, generation: u64) -> bool {
    let Some(s) = state(object) else {
        return false;
    };
    let access = s.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
    !s.writing() && s.generation() == Some(generation) && Arc::ptr_eq(&access.identity, identity)
}

pub fn publication_is_current(object: CFTypeRef, publication: &Publication) -> bool {
    is_current(object, &publication.identity, publication.generation)
}

/// What a snapshot needs from the gate. The compare and copy then run without
/// the mutex, so a guest's IOSurfaceLock never waits behind them.
struct Gate {
    generation: u64,
    epoch: u64,
    identity: Arc<()>,
    row_bytes: usize,
    length: usize,
    cached: Option<Snapshot>,
}

fn open_gate(s: &State) -> Result<Gate, SnapshotError> {
    let access = s.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
    // The epoch is read before the writers: a writer that locks between the
    // two is counted, and one that locks after moves the epoch `close` reads.
    let epoch = s.shared().write_epoch.load(Ordering::SeqCst);
    if s.writing() {
        return Err(SnapshotError::Busy);
    }
    let generation = s.generation().ok_or(SnapshotError::Unsupported)?;
    let (row_bytes, length) = packed_layout(s)?;
    if length > MAX_SNAPSHOT_BYTES {
        return Err(SnapshotError::Unsupported);
    }
    let cached = access.cached.as_ref().and_then(|c| {
        Some(Snapshot {
            identity: access.identity.clone(),
            generation: c.generation,
            published: c.published,
            width: c.width,
            height: c.height,
            pixel_format: c.pixel_format,
            bytes: c.bytes.upgrade()?,
        })
    });
    Ok(Gate {
        generation,
        epoch,
        identity: access.identity.clone(),
        row_bytes,
        length,
        cached,
    })
}

impl Gate {
    fn fits(&self, s: &State, p: &Snapshot) -> bool {
        p.width == s.width && p.height == s.height && p.pixel_format == s.pixel_format
    }

    fn row<'a>(&self, s: &'a State, y: usize) -> &'a [u8] {
        // SAFETY: packed_layout bounds-checked every visible row, and the
        // caller retains the surface, which owns the memory.
        unsafe {
            std::slice::from_raw_parts(s.memory.add(s.offset + y * s.bytes_per_row), self.row_bytes)
        }
    }

    /// Copy the live rows and find the smallest rectangle in which they
    /// differ from `base`. An unchanged image keeps `base`'s copy.
    fn copy_changes(&self, s: &State, base: &Snapshot) -> (Arc<[u8]>, ChangedRect) {
        let rows = |y: usize| y * self.row_bytes..(y + 1) * self.row_bytes;
        let Some(first_row) = (0..s.height).find(|&y| self.row(s, y) != &base.bytes[rows(y)])
        else {
            return (base.bytes.clone(), (0, 0, 0, 0));
        };
        let mut bytes = Arc::<[u8]>::new_uninit_slice(self.length);
        let copy = Arc::get_mut(&mut bytes).expect("a new allocation is not shared");
        // The rows above were equal to the live ones.
        let above = first_row * self.row_bytes;
        copy[..above].write_copy_of_slice(&base.bytes[..above]);
        let (mut left, mut top, mut right, mut bottom) = (s.width, s.height, 0, 0);
        for y in first_row..s.height {
            let old = &base.bytes[rows(y)];
            // Compare the copy, which a lockless writer cannot change under us.
            let new = copy[rows(y)].write_copy_of_slice(self.row(s, y));
            if new == old {
                continue;
            }
            let mut pixels = new.as_chunks::<4>().0.iter().zip(old.as_chunks::<4>().0);
            let first = pixels
                .clone()
                .position(|(new, old)| new != old)
                .unwrap_or(0);
            let last = pixels.rposition(|(new, old)| new != old).unwrap_or(first);
            (left, right) = (left.min(first), right.max(last + 1));
            (top, bottom) = (top.min(y), y + 1);
        }
        if bottom == 0 {
            return (base.bytes.clone(), (0, 0, 0, 0));
        }
        // SAFETY: every row was written above.
        let bytes = unsafe { bytes.assume_init() };
        (bytes, (left, top, right - left, bottom - top))
    }

    fn copy(&self, s: &State) -> Arc<[u8]> {
        let mut bytes = Arc::<[u8]>::new_uninit_slice(self.length);
        let copy = Arc::get_mut(&mut bytes).expect("a new allocation is not shared");
        for (y, row) in copy.chunks_exact_mut(self.row_bytes).enumerate() {
            row.write_copy_of_slice(self.row(s, y));
        }
        // SAFETY: every row was written above.
        unsafe { bytes.assume_init() }
    }

    fn snapshot(&self, s: &State, bytes: Arc<[u8]>) -> Snapshot {
        Snapshot {
            identity: self.identity.clone(),
            generation: self.generation,
            published: self.generation != 0,
            width: s.width,
            height: s.height,
            pixel_format: s.pixel_format,
            bytes,
        }
    }

    /// Reacquire the mutex once the bytes were read. A writer that locked in
    /// the meantime may have torn them, and the read is thrown away.
    fn close<'a>(
        &self,
        s: &'a State,
    ) -> Result<std::sync::MutexGuard<'a, CpuAccess>, SnapshotError> {
        let access = s.cpu_access.lock().unwrap_or_else(|e| e.into_inner());
        if s.shared().write_epoch.load(Ordering::SeqCst) != self.epoch
            || s.generation() != Some(self.generation)
            || !Arc::ptr_eq(&access.identity, &self.identity)
        {
            return Err(SnapshotError::Busy);
        }
        Ok(access)
    }
}

/// Copy a surface's last complete CPU publication. A writer that locks while
/// the bytes are read makes this Busy rather than waiting on it; this does
/// not serialize guest locks with one another or claim GPU exclusion.
///
/// # Safety
/// The caller retains `object`. CPU producers must bracket writes with
/// IOSurfaceLock/Unlock; unannounced writes through saved pointers cannot be
/// synchronized. GPU-backed IOSurfaces are not implemented by this crate.
pub unsafe fn snapshot(
    object: CFTypeRef,
    previous: Option<&Snapshot>,
) -> Result<Snapshot, SnapshotError> {
    // SAFETY: the caller retains the surface and must respect the CPU lock contract.
    unsafe { snapshot_impl(object, previous, false) }.map(|(snapshot, _)| snapshot)
}

/// Recompare live bytes for an explicit layer contents assignment, even when
/// the publication generation is unchanged. This also handles guests which
/// edit their surface through IOSurfaceGetBaseAddress without CPU locks.
/// Such unsynchronized writers are not safe to read concurrently. Also gives
/// the rectangle that changed since `previous`, unless it has another shape.
///
/// # Safety
/// The caller retains `object`. Concurrent writes must be synchronized.
pub unsafe fn snapshot_revalidated(
    object: CFTypeRef,
    previous: Option<&Snapshot>,
) -> Result<(Snapshot, Option<ChangedRect>), SnapshotError> {
    // SAFETY: as documented for snapshot_revalidated.
    unsafe { snapshot_impl(object, previous, true) }
}

unsafe fn snapshot_impl(
    object: CFTypeRef,
    previous: Option<&Snapshot>,
    revalidate: bool,
) -> Result<(Snapshot, Option<ChangedRect>), SnapshotError> {
    let s = state(object).ok_or(SnapshotError::Unsupported)?;
    let gate = open_gate(s)?;
    let compatible = previous.filter(|p| gate.fits(s, p));
    let shared = gate.cached.as_ref().filter(|p| gate.fits(s, p));
    let current = |p: &&Snapshot| {
        p.published && p.generation == gate.generation && Arc::ptr_eq(&p.identity, &gate.identity)
    };
    let reusable = [shared, compatible].into_iter().flatten().find(current);
    if !revalidate && let Some(p) = reusable {
        return Ok((p.clone(), None));
    }
    let (bytes, copied, changed) = match compatible.or(shared) {
        Some(base) => {
            let (bytes, changed) = gate.copy_changes(s, base);
            let copied = !Arc::ptr_eq(&bytes, &base.bytes);
            (bytes, copied, compatible.is_some().then_some(changed))
        }
        None => (gate.copy(s), true, None),
    };
    let stale = copied && reusable.is_some();
    let mut result = gate.snapshot(s, bytes);
    let mut access = gate.close(s)?;
    if stale {
        // Bytes written without a lock left the generation alone, so every
        // snapshot of the old image would otherwise still look current.
        access.identity = Arc::new(());
        result.identity = access.identity.clone();
    }
    access.cached = Some(CachedSnapshot::of(&result));
    Ok((result, changed))
}

/// A surface's memory as a device reads it, without a copy.
pub struct GpuMemory {
    /// The whole memory object.
    pub dma_buf: OwnedFd,
    /// Where the first visible row starts in `dma_buf`.
    pub offset: u64,
    pub bytes_per_row: u64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    /// The whole memory object too, for a device which imports host memory.
    pub pages: Arc<Pages>,
}

/// A surface's memory object mapped apart from the surface's own mapping,
/// which goes with the surface while a device may still be reading.
pub struct Pages {
    at: *mut u8,
    len: usize,
}

// SAFETY: a mapping this value owns; this process touches only its header,
// through atomics.
unsafe impl Send for Pages {}
unsafe impl Sync for Pages {}

impl Pages {
    pub fn as_ptr(&self) -> *mut u8 {
        self.at
    }

    /// The mapping's length: whole host pages.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        unmap(self.at, self.len);
    }
}

impl GpuMemory {
    /// Keep CPU writers out while a device reads the pixels, or `None` while
    /// one holds the surface locked.
    pub fn read(&self) -> Option<GpuRead<'_>> {
        // SAFETY: the mapping starts with the header and outlives `self`.
        let shared = unsafe { &*self.pages.as_ptr().cast::<Shared>() };
        // Counted before writers are checked, as a writer counts itself
        // before checking readers, so one of the two always sees the other.
        shared.gpu_readers.fetch_add(1, Ordering::SeqCst);
        let read = GpuRead(shared);
        (shared.writers.load(Ordering::SeqCst) == 0).then_some(read)
    }
}

/// A device reading a surface: see [`GpuMemory::read`].
pub struct GpuRead<'a>(&'a Shared);

impl Drop for GpuRead<'_> {
    fn drop(&mut self) {
        let readers = &self.0.gpu_readers;
        if readers.fetch_sub(1, Ordering::SeqCst) == 1 {
            let _host = darwin::syscall::ScopedHostSyscallContext::new();
            // SAFETY: the header lives in a mapping as long as the surface.
            let _ = unsafe { wait::wake_u32(readers, WakeCount::All, Scope::Shared) };
        }
    }
}

/// What `make` turns the surface's memory into for a device to show it
/// without a copy: made once, and kept for as long as the surface lives.
/// `None` where the host cannot share the memory with a device, or for a
/// surface which is not of packed 32-bit pixels.
pub fn gpu_picture<T: Send + Sync + 'static>(
    object: CFTypeRef,
    make: impl FnOnce(GpuMemory) -> Option<T>,
) -> Option<Arc<T>> {
    let s = state(object)?;
    let picture = s.gpu_picture.get_or_init(|| {
        let picture = s.gpu_memory().and_then(make)?;
        Some(Arc::new(picture) as Arc<dyn Any + Send + Sync>)
    });
    picture.clone()?.downcast().ok()
}

/// Metadata only: an active CPU writer or a later publication needs a redraw.
/// An initial generation-zero snapshot can be current without being eligible
/// for content deduplication; its first completed CPU publication invalidates it.
/// The caller retains `object` for this call.
pub fn snapshot_is_current(object: CFTypeRef, snapshot: &Snapshot) -> bool {
    is_current(object, &snapshot.identity, snapshot.generation)
}

/// A CPU producer has an outstanding write lock, so there is no new complete
/// image to render yet. Read-only locks and GPU writes are not counted.
pub fn cpu_access_active(object: CFTypeRef) -> bool {
    state(object).is_some_and(State::writing)
}

/// Whether `object` is an `IOSurfaceRef`.
pub fn is_surface(object: CFTypeRef) -> bool {
    state(object).is_some()
}

exports::exports! {
    functions {
        "IOSurfaceCreate" => IOSurfaceCreate,
        "IOSurfaceLookup" => IOSurfaceLookup,
        "IOSurfaceCreateMachPort" => IOSurfaceCreateMachPort,
        "IOSurfaceLookupFromMachPort" => IOSurfaceLookupFromMachPort,
        "IOSurfaceGetID" => IOSurfaceGetID,
        "IOSurfaceGetTypeID" => IOSurfaceGetTypeID,
        "IOSurfaceLock" => IOSurfaceLock,
        "IOSurfaceUnlock" => IOSurfaceUnlock,
        "IOSurfaceGetSeed" => IOSurfaceGetSeed,
        "IOSurfaceGetAllocSize" => IOSurfaceGetAllocSize,
        "IOSurfaceGetWidth" => IOSurfaceGetWidth,
        "IOSurfaceGetHeight" => IOSurfaceGetHeight,
        "IOSurfaceGetBytesPerElement" => IOSurfaceGetBytesPerElement,
        "IOSurfaceGetBytesPerRow" => IOSurfaceGetBytesPerRow,
        "IOSurfaceGetElementWidth" => IOSurfaceGetElementWidth,
        "IOSurfaceGetElementHeight" => IOSurfaceGetElementHeight,
        "IOSurfaceGetPixelFormat" => IOSurfaceGetPixelFormat,
        "IOSurfaceGetBaseAddress" => IOSurfaceGetBaseAddress,
        "IOSurfaceGetPlaneCount" => IOSurfaceGetPlaneCount,
        "IOSurfaceGetWidthOfPlane" => IOSurfaceGetWidthOfPlane,
        "IOSurfaceGetHeightOfPlane" => IOSurfaceGetHeightOfPlane,
        "IOSurfaceGetBytesPerElementOfPlane" => IOSurfaceGetBytesPerElementOfPlane,
        "IOSurfaceGetBytesPerRowOfPlane" => IOSurfaceGetBytesPerRowOfPlane,
        "IOSurfaceGetElementWidthOfPlane" => IOSurfaceGetElementWidthOfPlane,
        "IOSurfaceGetElementHeightOfPlane" => IOSurfaceGetElementHeightOfPlane,
        "IOSurfaceGetBaseAddressOfPlane" => IOSurfaceGetBaseAddressOfPlane,
        "IOSurfaceIncrementUseCount" => IOSurfaceIncrementUseCount,
        "IOSurfaceDecrementUseCount" => IOSurfaceDecrementUseCount,
        "IOSurfaceGetUseCount" => IOSurfaceGetUseCount,
        "IOSurfaceIsInUse" => IOSurfaceIsInUse,
        "IOSurfaceSetValue" => IOSurfaceSetValue,
        "IOSurfaceCopyValue" => IOSurfaceCopyValue,
        "IOSurfaceRemoveValue" => IOSurfaceRemoveValue,
        "IOSurfaceSetValues" => IOSurfaceSetValues,
        "IOSurfaceCopyAllValues" => IOSurfaceCopyAllValues,
        "IOSurfaceRemoveAllValues" => IOSurfaceRemoveAllValues,
        "IOSurfaceAlignProperty" => IOSurfaceAlignProperty,
        "IOSurfaceGetPropertyAlignment" => IOSurfaceGetPropertyAlignment,
        "IOSurfaceGetPropertyMaximum" => IOSurfaceGetPropertyMaximum,
    }
}

#[cfg(test)]
mod tests;
