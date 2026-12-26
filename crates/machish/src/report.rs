use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::fixups::BindKind;
use crate::raw::Word;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingRecord {
    /// Slid VA of the pointer slot that was written. Pass this to
    /// `register_fast_import` to match a `call [rip+disp]` site, which is what
    /// the recompiler compares against `memory_displacement64()`.
    pub slot_va: Word,
    /// Slid VA of the `__stubs` entry that jumps through `slot_va`, when the
    /// image has one. Pass this to match a `call rel32` site, which is the
    /// shape of essentially every import call in a classic image.
    pub stub_va: Option<Word>,
    /// Install name the import asked for, absent for a flat or special
    /// reference.
    pub library: Option<String>,
    /// Symbol name, leading underscore preserved.
    pub symbol: String,
    /// The address written into the slot, `addend` included. Zero for a weak
    /// import that no provider satisfied.
    pub resolved: Word,
    /// What the fixup adds to the symbol's address: a vtable reference names
    /// the vtable symbol and adds the offset of its first virtual.
    pub addend: i64,
    pub kind: BindKind,
    pub weak_import: bool,
    /// Verbatim echo of [`crate::resolve::Resolved::tag`].
    pub tag: u64,
}

impl BindingRecord {
    /// Whether some provider actually answered.
    pub fn is_satisfied(&self) -> bool {
        self.resolved != 0
    }
}

/// An import nothing could satisfy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingSymbol {
    pub symbol: String,
    pub library: Option<String>,
    /// Slid VA of the slot left unwritten.
    pub slot_va: Word,
    /// Slid VA of the `__stubs` entry fronting it, when there is one.
    ///
    /// Reported for the same reason [`BindingRecord::stub_va`] is, and it is the
    /// unresolved case that needs it most. A recompiler told only about slots
    /// follows `call rel32` into the six-byte stub, decodes `jmp qword
    /// [rip+disp]` as guest code, and lands on the zero the binder wrote - so the
    /// diagnostic a program gets for an import nobody satisfied is "no code at
    /// 0x0" rather than the symbol's name. See `rosemary::Program`.
    pub stub_va: Option<Word>,
    /// As in [`BindingRecord::addend`], for a driver that finds a provider later.
    pub addend: i64,
    pub kind: BindKind,
    /// Whether the image tolerates the absence.
    pub weak_import: bool,
}

/// One `{ replacement, replacee }` pair from a `__DATA,__interpose` section,
/// as both halves stand in memory once the image is bound.
///
/// The request it states is dyld's: *every* binding in every other image that
/// resolved to `replacee` should resolve to `replacement` instead. Both are
/// addresses rather than names on purpose - that is what makes an interposition
/// catch a call the interposing image could not have named, such as one made
/// through an alias.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Interposition {
    /// Where calls should go: a function in the interposing image.
    pub replacement: Word,
    /// What is being replaced: whatever the interposer's own import of that
    /// symbol resolved to, which is the address every other image's import of
    /// it also resolved to.
    pub replacee: Word,
}

/// A dependency that is an image of the same link.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ImageLink {
    /// Its place in [`LinkReport::images`].
    pub image: usize,
    /// `LC_LOAD_UPWARD_DYLIB`: the image initializes without waiting for it.
    pub upward: bool,
}

/// Everything binding one image produced.
#[derive(Clone, Debug, Default)]
pub struct ImageReport {
    /// The image's install name, or its path, for diagnostics.
    pub name: String,
    /// Where the image was actually read from. Differs from `name` when the
    /// install name is a path on the build machine, which a reader that wants
    /// the file again cannot open.
    pub path: String,
    /// Install names of the libraries the image links against, in order.
    pub dependencies: Vec<String>,
    /// The images of this link those dependencies loaded, in order. One that a
    /// provider answers for, or that is missing, is not among them.
    pub links: Vec<ImageLink>,
    pub base: Word,
    pub slide: Word,
    /// Which fixup encoding the image used, from
    /// [`crate::fixups::FixupDecoder::name`].
    pub encoding: &'static str,
    pub bindings: Vec<BindingRecord>,
    /// Imports left unsatisfied. Non-weak entries here mean the image will
    /// fault the first time it uses one.
    pub missing: Vec<MissingSymbol>,
    /// How many pointers were slid.
    pub rebases: usize,
    /// Slid VAs of `S_MOD_INIT_FUNC_POINTERS` entries, in section order.
    /// Collected, never called - running them means executing guest code, which
    /// is the driver's job.
    pub initializers: Vec<Word>,
    /// Slid VAs of `S_MOD_TERM_FUNC_POINTERS` entries. Reported, never run.
    pub terminators: Vec<Word>,
    /// What the image's `__DATA,__interpose` section asks for, decoded and not
    /// acted on. Empty for the overwhelming majority of images, which declare no
    /// such section at all.
    pub interpositions: Vec<Interposition>,
    /// Slid VA of the `__DATA,__dyld` section, which the loader is expected to
    /// fill in; see [`Section::is_dyld_data`](crate::image::Section::is_dyld_data).
    pub dyld_data: Option<Word>,
    /// Slid VA of the `__DATA,__program_vars` section; see
    /// [`Section::is_program_vars`](crate::image::Section::is_program_vars).
    pub program_vars: Option<Word>,
    /// Thread-local descriptors, enumerated and not otherwise honoured.
    pub thread_locals: Vec<ThreadLocalDescriptor>,
    /// Slid `__thread_bss_init_func` pointers in section order. The runtime
    /// calls them in reverse order once per thread, after installing the block.
    pub tlv_init_funcs: Vec<Word>,
    /// The image's thread-local block layout, if it has one. Present exactly
    /// when [`thread_locals`](ImageReport::thread_locals) is non-empty and the
    /// image carries a `__thread_data` or `__thread_bss` section.
    pub tlv_template: Option<TlvTemplate>,
    /// What the image declares to the Objective-C runtime, decoded and
    /// otherwise untouched: no class is realized, no selector uniqued, no
    /// category attached. `None` when the image carries no `__objc_*` sections
    /// - an image that declares nothing is distinct from one not looked at.
    ///
    /// Gated on the decoder's own feature: without it there is nothing that
    /// could fill this in.
    #[cfg(feature = "ext-objc")]
    pub objc: Option<crate::extensions::objc::ObjcImage>,
    /// Where each segment landed, with the file bytes backing it, so a driver
    /// can hand exact ranges to a recompiler without re-reading memory.
    pub segments: Vec<SegmentReport>,
    /// Entry point, if the image declares one.
    pub entry: Option<Word>,
    /// Which of the two entry-point commands declared it. Kept because the
    /// address alone does not say how the process arguments are meant to
    /// arrive: see [`MappedImage::entry_command`](crate::image::MappedImage::entry_command).
    pub entry_command: Option<crate::image::EntryPoint>,
}

impl ImageReport {
    /// Imports that are missing *and* not weak.
    pub fn hard_missing(&self) -> impl Iterator<Item = &MissingSymbol> {
        self.missing.iter().filter(|m| !m.weak_import)
    }

    /// `Err` if any non-weak import went unresolved.
    ///
    /// Separate from binding itself so the caller sees the *whole* list rather
    /// than whichever symbol happened to be decoded first - with a shim table
    /// under construction, "these forty symbols are missing" is the useful
    /// message and "`_strlen` is missing" is forty round trips.
    pub fn require_all_resolved(&self) -> Result<()> {
        let mut it = self.hard_missing();
        let Some(first) = it.next() else {
            return Ok(());
        };
        let rest = it.count();
        let mut msg = first.symbol.clone();
        if rest > 0 {
            msg.push_str(" (and ");
            push_usize(&mut msg, rest);
            msg.push_str(" more)");
        }
        Err(Error::UnresolvedSymbol(msg))
    }
}

/// The layout of one image's per-thread block.
///
/// A `tlv_descriptor`'s `offset` is a byte offset into a block the runtime
/// allocates per thread, and the block is the image's `__thread_data` followed
/// by its `__thread_bss` - which is why an offset alone is not enough to honour
/// one. This is the rest: where the initial values live and how big the whole
/// block has to be.
///
/// Both halves are optional in an image and neither is optional in the
/// arithmetic, so the fields are absolute: `total_size` spans from the start of
/// `__thread_data` (or of `__thread_bss`, if there is no data) to the end of
/// `__thread_bss`, alignment padding included. Anything past `initial_size` is
/// zero, which is what makes "copy the template, zero the rest" correct without
/// consulting the section table again.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TlvTemplate {
    /// Slid VA the block's byte zero is copied from.
    pub initial_va: Word,
    /// How many bytes of the block have initial values.
    pub initial_size: Word,
    /// The whole block's size, including the zero-filled tail.
    pub total_size: Word,
    /// Byte alignment the block must be allocated at, as `1 << align`.
    ///
    /// Reported because a thread-local may be over-aligned - `_Thread_local
    /// __attribute__((aligned(64)))` is legal - and an allocator's default
    /// alignment would satisfy the common case and silently not the declared
    /// one.
    pub align: u32,
}

/// One thread-local variable's `tlv_descriptor`, as found in
/// `S_THREAD_LOCAL_VARIABLES`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ThreadLocalDescriptor {
    /// Slid VA of the descriptor itself.
    pub at: Word,
    /// The thunk a guest calls to get the variable's per-thread address. In an
    /// unbound image this is a `__tlv_bootstrap` import.
    /// It returns the variable's address and preserves every register but the
    /// result, as required by dyld's TLV calling convention.
    pub thunk: Word,
    /// The pthread key, zero until the runtime allocates one. We never do.
    pub key: Word,
    /// Byte offset of this variable within the thread's block.
    /// Relative to the beginning of the thread's block.
    pub offset: Word,
}

/// Where a segment landed and which file bytes back it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentReport {
    pub name: String,
    /// Slid VA of the segment start.
    pub vmaddr: Word,
    pub vmsize: Word,
    /// Byte range within the (thin) image backing it, absent for zero-fill.
    pub file_range: Option<core::ops::Range<usize>>,
    /// Whether the segment holds code the recompiler should lift.
    pub executable: bool,
    /// Whether the guest may store to the segment. A recompiler must not fold a
    /// load from one of these to a constant: the bytes it reads at lift time are
    /// not the bytes that will be there at run time.
    pub writable: bool,
}

/// Every image linked together, in load order.
#[derive(Clone, Debug, Default)]
pub struct LinkReport {
    pub images: Vec<ImageReport>,
}

impl LinkReport {
    /// The first image, which by construction is the one the caller asked for.
    pub fn root(&self) -> Option<&ImageReport> {
        self.images.first()
    }

    /// The images in the order dyld initializes them: each after everything it
    /// links against, in load command order. An upward link's target comes
    /// after the images that need it only upward, unless another asks first.
    pub fn initialization_order(&self) -> Vec<&ImageReport> {
        let mut order = Vec::with_capacity(self.images.len());
        let mut visited = alloc::vec![false; self.images.len()];
        let mut pending: alloc::collections::VecDeque<usize> = (0..self.images.len()).collect();
        while let Some(root) = pending.pop_front() {
            let mut upward = Vec::new();
            self.visit_dependencies_first(root, &mut visited, &mut order, &mut upward);
            for image in upward.into_iter().rev() {
                pending.push_front(image);
            }
        }
        order
    }

    fn visit_dependencies_first<'r>(
        &'r self,
        index: usize,
        visited: &mut [bool],
        order: &mut Vec<&'r ImageReport>,
        upward: &mut Vec<usize>,
    ) {
        if core::mem::replace(&mut visited[index], true) {
            return;
        }
        let image = &self.images[index];
        for link in &image.links {
            if link.upward {
                upward.push(link.image);
            } else {
                self.visit_dependencies_first(link.image, visited, order, upward);
            }
        }
        order.push(image);
    }

    /// Every binding across every image.
    pub fn bindings(&self) -> impl Iterator<Item = &BindingRecord> {
        self.images.iter().flat_map(|i| i.bindings.iter())
    }

    /// `Err` naming a missing symbol if any image has an unsatisfied hard
    /// import.
    pub fn require_all_resolved(&self) -> Result<()> {
        for img in &self.images {
            img.require_all_resolved()?;
        }
        Ok(())
    }
}

/// Append a decimal `usize`. `core::fmt` would do this, but pulling a
/// `Formatter` in for one number is more machinery than the job needs.
fn push_usize(s: &mut String, mut v: usize) {
    if v == 0 {
        s.push('0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    for &b in &buf[i..] {
        s.push(b as char);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link report whose images are named by index and link as `links` says.
    fn report(links: &[&[(usize, bool)]]) -> LinkReport {
        let images = links.iter().enumerate().map(|(index, links)| ImageReport {
            base: index as Word,
            links: links
                .iter()
                .map(|&(image, upward)| ImageLink { image, upward })
                .collect(),
            ..ImageReport::default()
        });
        LinkReport {
            images: images.collect(),
        }
    }

    fn order(links: &[&[(usize, bool)]]) -> Vec<Word> {
        let report = report(links);
        report
            .initialization_order()
            .iter()
            .map(|image| image.base)
            .collect()
    }

    /// Chromium's sandbox library is listed ahead of the framework so that it
    /// takes over malloc before the framework does.
    #[test]
    fn dependencies_initialize_in_the_order_they_are_listed() {
        assert_eq!(order(&[&[(1, false), (2, false)], &[], &[]]), [1, 2, 0]);
    }

    #[test]
    fn a_dependency_initializes_before_its_dependents() {
        let shared = [(3, false)];
        assert_eq!(
            order(&[&[(1, false), (2, false)], &shared, &shared, &[]]),
            [3, 1, 2, 0]
        );
    }

    #[test]
    fn an_upward_dependency_does_not_hold_its_dependent_back() {
        assert_eq!(
            order(&[&[(1, false)], &[(2, true)], &[(1, false)]]),
            [1, 0, 2]
        );
    }
}
