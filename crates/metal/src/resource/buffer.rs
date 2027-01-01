use super::*;
use crate::constants::{MTL_STORAGE_MODE_MANAGED, MTL_STORAGE_MODE_PRIVATE, storage_mode};
use std::sync::Mutex;

/// Every `MTLBuffer` made and destroyed, with its
/// length, its `MTLResourceOptions` and how many are live.
#[inline(always)]
pub(super) fn tracing_buffers() -> bool {
    #[dynamic]
    static ON: bool = std::env::var_os("ROSEMARY_TRACE_BUFFERS").is_some();

    *ON
}

/// The device's own copy of a managed buffer. On a device without unified
/// memory Metal keeps a managed buffer twice: the CPU writes one and
/// `-didModifyRange:` says what to carry to the other, which the device reads
/// from its own memory rather than across the bus on every use.
pub(crate) struct Mirror {
    buffer: GpuBuffer,
    /// What of `buffer` is older than the CPU's copy.
    stale: Mutex<StaleRanges>,
}

/// How many separate ranges of one buffer are told apart. A game writes a
/// buffer front to back or in a few places, and the list is searched for
/// every `-didModifyRange:`.
const STALE_RANGES: usize = 8;

/// Byte ranges as `start..end`, none of which touch, in no order.
#[derive(Clone, Copy, Default)]
pub(crate) struct StaleRanges {
    len: usize,
    ranges: [(u64, u64); STALE_RANGES],
}

impl StaleRanges {
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn as_slice(&self) -> &[(u64, u64)] {
        &self.ranges[..self.len]
    }

    /// Add `start..end`, joined with every range it touches.
    fn add(&mut self, mut start: u64, mut end: u64) {
        let mut at = 0;
        while at < self.len {
            let (from, to) = self.ranges[at];
            if start <= to && from <= end {
                // Grown, it may touch a range already passed over.
                (start, end) = (start.min(from), end.max(to));
                self.remove(at);
                at = 0;
            } else {
                at += 1;
            }
        }
        if self.len == STALE_RANGES {
            // FIXME (ACCURACY): the bytes between two joined ranges were not
            // named, and lose what the device wrote to them since the last
            // `-synchronizeResource:`.
            let gap =
                |&(from, to): &(u64, u64)| start.saturating_sub(to).max(from.saturating_sub(end));
            let nearest = (0..self.len)
                .min_by_key(|at| gap(&self.ranges[*at]))
                .expect("a full list");
            let (from, to) = self.ranges[nearest];
            self.remove(nearest);
            // Joined, it may touch another.
            return self.add(start.min(from), end.max(to));
        }
        self.ranges[self.len] = (start, end);
        self.len += 1;
    }

    fn remove(&mut self, at: usize) {
        self.len -= 1;
        self.ranges[at] = self.ranges[self.len];
    }
}

/// Managed buffers with a stale range, keyed by their device, each retained
/// until a commit carries the range over.
static MODIFIED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Mark `start..end` of a managed buffer as written by the CPU.
fn mark_modified(receiver: Id, start: u64, end: u64) {
    // SAFETY: a buffer of this crate's.
    let body = unsafe { object::body_ref::<Buffer>(receiver) };
    let Some(mirror) = &body.mirror else {
        return;
    };
    let end = end.min(body.inner.length);
    if start >= end {
        return;
    }
    let mut stale = mirror.stale.lock().unwrap_or_else(|e| e.into_inner());
    let first = stale.is_empty();
    stale.add(start, end);
    if first {
        MODIFIED.lock().unwrap_or_else(|e| e.into_inner()).push((
            std::ptr::from_ref(body.gpu) as usize,
            objc::arc::retain(receiver) as usize,
        ));
    }
}

/// The managed buffers of `gpu` with a stale range, each carrying the
/// reference taken when it was marked, which the caller now owns.
pub(crate) fn take_modified(gpu: &Gpu) -> Vec<Id> {
    let key = std::ptr::from_ref(gpu) as usize;
    let mut modified = MODIFIED.lock().unwrap_or_else(|e| e.into_inner());
    let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *modified)
        .into_iter()
        .partition(|(owner, _)| *owner == key);
    *modified = others;
    mine.into_iter().map(|(_, buffer)| buffer as Id).collect()
}

/// `-[MTLBuffer didModifyRange:]`.
pub(super) unsafe extern "C" fn buffer_did_modify_range(
    receiver: Id,
    _sel: Sel,
    range: crate::encoder::NsRange,
) {
    mark_modified(
        receiver,
        range.location,
        range.location.saturating_add(range.length),
    );
}

pub(crate) fn new_buffer(gpu: &'static Gpu, length: usize, options: u64, fill: gpu::Fill) -> Id {
    if length == 0 {
        return std::ptr::null_mut();
    }
    crate::stats::peak(crate::stats::Counter::BufferPeakBytes, length as u64);
    if tracing_buffers() {
        eprintln!(
            "rosemary: Metal: newBuffer {length} options {options:#x} live {}",
            crate::live_buffers(1)
        );
    }
    let private = storage_mode(options) == MTL_STORAGE_MODE_PRIVATE;
    let host = match private {
        true => None,
        false => gpu.create_host_pages(length as u64),
    };
    let inner = match &host {
        // The device reaches these bytes by importing them when it uses them.
        Some(pages) => GpuBuffer {
            contents: pages.contents(),
            length: length as u64,
            ..GpuBuffer::none()
        },
        None => match crate::stats::timed(crate::stats::Counter::BufferMicros, || match private {
            true => gpu.create_private_buffer(length as u64, fill),
            false => match fill {
                gpu::Fill::Zero => gpu.create_buffer(length as u64),
                gpu::Fill::Overwritten => gpu.create_staging_buffer(length as u64),
            },
        }) {
            Ok(inner) => inner,
            Err(reason) => {
                gpu::trace(format!("newBufferWithLength: failed: {reason}"));
                return std::ptr::null_mut();
            }
        },
    };
    let buffer = wrap_buffer(gpu, inner, options, host);
    if !buffer.is_null()
        && !gpu.unified_memory
        && storage_mode(options) == MTL_STORAGE_MODE_MANAGED
        && gpu.private_memory_to_spare(length as u64)
    {
        match gpu.create_private_buffer(length as u64, gpu::Fill::Overwritten) {
            Ok(copy) => {
                // SAFETY: a buffer this call just made.
                unsafe { object::body::<Buffer>(buffer) }.mirror = Some(Mirror {
                    buffer: copy,
                    stale: Mutex::default(),
                });
                // The device's copy starts out as the CPU's, which the
                // guest may still fill before it first commits.
                mark_modified(buffer, 0, length as u64);
            }
            Err(reason) => gpu::trace(format!("managed buffer device copy failed: {reason}")),
        }
    }
    buffer
}

/// The `MTLBuffer` over a Vulkan buffer this crate made.
/// A buffer over the guest's own `length` bytes at `bytes`; null where they
/// are not whole pages or the device cannot use the guest's memory.
///
/// # Safety
///
/// As [`Gpu::borrow_host_pages`].
pub(crate) unsafe fn new_borrowed_buffer(
    gpu: &'static Gpu,
    bytes: *mut u8,
    length: usize,
    options: u64,
    deallocator: Id,
) -> Id {
    if bytes.is_null() || length == 0 || storage_mode(options) == MTL_STORAGE_MODE_PRIVATE {
        return std::ptr::null_mut();
    }
    // SAFETY: the caller's contract.
    let Some(pages) = (unsafe { gpu.borrow_host_pages(bytes, length as u64, deallocator) }) else {
        gpu::trace("newBufferWithBytesNoCopy: the device cannot use the memory");
        return std::ptr::null_mut();
    };
    if tracing_buffers() {
        eprintln!(
            "rosemary: Metal: newBuffer {length} options {options:#x} live {}",
            crate::live_buffers(1)
        );
    }
    let inner = GpuBuffer {
        contents: pages.contents(),
        length: length as u64,
        ..GpuBuffer::none()
    };
    wrap_buffer(gpu, inner, options, Some(pages))
}

pub(crate) fn wrap_buffer(
    gpu: &'static Gpu,
    inner: GpuBuffer,
    options: u64,
    host: Option<gpu::HostPages>,
) -> Id {
    let length = inner.length as usize;
    crate::account(length as i64);
    if storage_mode(options) != MTL_STORAGE_MODE_PRIVATE {
        crate::add_shared_buffer_bytes(length as u64);
    }
    crate::stats::count(crate::stats::Counter::BuffersCreated);
    crate::stats::add(crate::stats::Counter::BufferBytes, length as u64);
    object::make(
        c"RosemaryMTLBuffer",
        Buffer {
            argument: Default::default(),
            gpu,
            inner,
            options,
            host,
            mirror: None,
        },
    )
}

impl Buffer {
    pub(crate) fn host_pages(&self) -> Option<&gpu::HostPages> {
        self.host.as_ref()
    }

    /// The buffer the device sees all of this one through, for a use whose
    /// extent no call states.
    pub(crate) fn device_buffer(&self) -> vk::Buffer {
        if let Some(mirror) = &self.mirror {
            return mirror.buffer.buffer;
        }
        match &self.host {
            Some(pages) => self.gpu.host_buffer(pages),
            None => self.inner.buffer,
        }
    }

    /// The buffer and offset the device sees `offset..offset + size` of this
    /// one through, for a copy. The caller has checked the range is inside.
    pub(crate) fn device_range(&self, offset: u64, size: u64) -> (vk::Buffer, u64) {
        if let Some(mirror) = &self.mirror {
            return (mirror.buffer.buffer, offset);
        }
        self.host_range(offset, size)
    }

    /// The buffer and offset the device reaches the CPU's copy of
    /// `offset..offset + size` through.
    pub(crate) fn host_range(&self, offset: u64, size: u64) -> (vk::Buffer, u64) {
        match &self.host {
            Some(pages) => self.gpu.host_range(pages, offset, size),
            None => (self.inner.buffer, offset),
        }
    }

    /// A managed buffer's device copy and its length.
    pub(crate) fn device_copy(&self) -> Option<(vk::Buffer, u64)> {
        self.mirror
            .as_ref()
            .map(|mirror| (mirror.buffer.buffer, self.inner.length))
    }

    /// A managed buffer's device copy and its stale ranges, which are cleared:
    /// the caller carries them over.
    pub(crate) fn take_stale(&self) -> Option<(vk::Buffer, StaleRanges)> {
        let mirror = self.mirror.as_ref()?;
        let stale = std::mem::take(&mut *mirror.stale.lock().unwrap_or_else(|e| e.into_inner()));
        Some((mirror.buffer.buffer, stale))
    }
}

pub(super) unsafe extern "C" fn buffer_contents(receiver: Id, _sel: Sel) -> *mut u8 {
    // SAFETY: a buffer of this crate's.
    unsafe { object::body_ref::<Buffer>(receiver) }
        .inner
        .contents
}

pub(super) unsafe extern "C" fn buffer_length(receiver: Id, _sel: Sel) -> usize {
    // SAFETY: a buffer of this crate's.
    unsafe { object::body_ref::<Buffer>(receiver) }.inner.length as usize
}

pub(super) unsafe extern "C" fn buffer_storage_mode(receiver: Id, _sel: Sel) -> u64 {
    // SAFETY: a buffer of this crate's.
    storage_mode(unsafe { object::body_ref::<Buffer>(receiver) }.options)
}

/// `-[MTLBuffer dealloc]`.
///
/// Without this every buffer a guest makes is a `VkBuffer` and a range of a
/// heap block held for the life of the process. A game which streams its world
/// in makes gigabytes of them in a second, so the leak is not a slow one: it
/// exhausts the adapter's memory during the first minute of play.
///
/// The last reference is gone, so nothing can bind it again, and a command
/// buffer which did bind it holds a reference of its own until the work it was
/// recorded into has completed.
/// TEMPORARY: `ROSEMARY_METAL_LEAK=1` keeps every device resource alive, to tell
/// a fault caused by freeing one too early from every other kind.
#[inline(always)]
pub(crate) fn leaking() -> bool {
    #[dynamic]
    static LEAK: bool = std::env::var_os("ROSEMARY_METAL_LEAK").is_some();

    *LEAK
}

pub(super) unsafe extern "C" fn buffer_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: a buffer of this crate's.
    unsafe { object::body_ref::<Buffer>(receiver) }
        .argument
        .unregister();
    let buffer = unsafe { object::body::<Buffer>(receiver) };
    if tracing_buffers() {
        eprintln!(
            "rosemary: Metal: freeBuffer {} live {}",
            buffer.inner.length,
            crate::live_buffers(-1)
        );
    }
    crate::account(-(buffer.inner.length as i64));
    if !buffer.inner.private {
        crate::sub_shared_buffer_bytes(buffer.inner.length);
    }
    heap::leave(receiver);
    let inner = std::mem::replace(&mut buffer.inner, GpuBuffer::none());
    let mirror = buffer.mirror.take();
    if !leaking() {
        if let Some(mirror) = mirror {
            buffer.gpu.destroy_buffer(mirror.buffer);
        }
        match buffer.host.take() {
            Some(pages) => buffer.gpu.destroy_host_pages(pages),
            None => buffer.gpu.destroy_buffer(inner),
        }
    }
    objc::arc::finalize(receiver);
}

#[cfg(test)]
mod tests {
    use super::{STALE_RANGES, StaleRanges};

    fn ranges(added: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut stale = StaleRanges::default();
        for &(start, end) in added {
            stale.add(start, end);
        }
        let mut ranges = stale.as_slice().to_vec();
        ranges.sort_unstable();
        ranges
    }

    #[test]
    fn distant_stale_ranges_leave_out_what_lies_between() {
        assert_eq!(ranges(&[(0, 64), (4096, 4160)]), [(0, 64), (4096, 4160)]);
    }

    #[test]
    fn touching_stale_ranges_join() {
        assert_eq!(ranges(&[(0, 64), (64, 128)]), [(0, 128)]);
        assert_eq!(ranges(&[(0, 10), (20, 30), (5, 25)]), [(0, 30)]);
        assert_eq!(ranges(&[(20, 30), (0, 10), (10, 20)]), [(0, 30)]);
    }

    #[test]
    fn one_stale_range_too_many_joins_the_nearest() {
        let mut added: Vec<_> = (0..STALE_RANGES as u64)
            .map(|at| (at * 1000, at * 1000 + 10))
            .collect();
        added.push((3020, 3030));
        let joined = ranges(&added);
        assert_eq!(joined.len(), STALE_RANGES);
        assert!(joined.contains(&(3000, 3030)));
    }
}
