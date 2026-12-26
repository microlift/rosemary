//! Textures bound to IOSurfaces by `CGLTexImageIOSurface2D`.
//!
//! On a Mac such a texture's storage is the surface's memory. Here GL is the
//! host driver's and a surface is shared memory no host texture can alias, so
//! the texture keeps a copy that is kept in step at the points a Mac program
//! already synchronizes at:
//!
//! - the surface is copied in when it is bound, and again when the texture is
//!   next bound after a CPU writer has unlocked it (its seed moved);
//! - the texture is copied out at `glFlush`, `glFinish` and `CGLFlushDrawable`
//!   if it may have been drawn into since: attached to a framebuffer bound for
//!   drawing, or written with `glTexSubImage2D` or `glCopyTexSubImage2D`.
//!
//! The copy out is made under a write lock, so a compositor in another process
//! never reads it half done.
//!
//! FIXME (ACCURACY): a texture that stays bound while a CPU writer changes the
//! surface is sampled stale until it is bound again, and if both sides write
//! between two synchronization points the texture's copy wins. The copy out is
//! a CPU write, so it advances the seed, which a Mac's GPU writes do not.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use corefoundation::base::CFTypeRef;

use crate::driver::Entry;

/// `CGLError`s this module answers.
pub(crate) mod error {
    pub const BAD_CONTEXT: i32 = 10004;
    pub const BAD_VALUE: i32 = 10008;
    pub const BAD_MATCH: i32 = 10009;
    pub const BAD_ENUMERATION: i32 = 10010;
}

mod gl {
    pub const TEXTURE_2D: u32 = 0x0DE1;
    pub const TEXTURE_RECTANGLE: u32 = 0x84F5;
    pub const TEXTURE_BINDING_2D: u32 = 0x8069;
    pub const TEXTURE_BINDING_RECTANGLE: u32 = 0x84F6;

    pub const ALPHA: u32 = 0x1906;
    pub const RGBA: u32 = 0x1908;
    pub const LUMINANCE: u32 = 0x1909;
    pub const LUMINANCE_ALPHA: u32 = 0x190A;
    pub const RED: u32 = 0x1903;
    pub const RG: u32 = 0x8227;
    pub const BGRA: u32 = 0x80E1;
    pub const UNSIGNED_BYTE: u32 = 0x1401;
    pub const UNSIGNED_SHORT: u32 = 0x1403;
    pub const FLOAT: u32 = 0x1406;
    pub const HALF_FLOAT: u32 = 0x140B;
    pub const UNSIGNED_INT_8_8_8_8_REV: u32 = 0x8367;

    pub const FRAMEBUFFER: u32 = 0x8D40;
    pub const READ_FRAMEBUFFER: u32 = 0x8CA8;
    pub const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
    pub const READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
    pub const DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
    pub const COLOR_ATTACHMENT0: u32 = 0x8CE0;
    pub const MAX_COLOR_ATTACHMENTS: u32 = 0x8CDF;
    pub const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
    pub const ATTACHMENT_OBJECT_TYPE: u32 = 0x8CD0;
    pub const ATTACHMENT_OBJECT_NAME: u32 = 0x8CD1;
    /// The object type of a texture attachment.
    pub const TEXTURE: i32 = 0x1702;

    pub const PIXEL_PACK_BUFFER: u32 = 0x88EB;
    pub const PIXEL_UNPACK_BUFFER: u32 = 0x88EC;
    pub const PIXEL_PACK_BUFFER_BINDING: u32 = 0x88ED;
    pub const PIXEL_UNPACK_BUFFER_BINDING: u32 = 0x88EF;
    pub const PACK_ROW_LENGTH: u32 = 0x0D02;
    pub const PACK_SKIP_ROWS: u32 = 0x0D03;
    pub const PACK_SKIP_PIXELS: u32 = 0x0D04;
    pub const PACK_ALIGNMENT: u32 = 0x0D05;
    pub const UNPACK_ROW_LENGTH: u32 = 0x0CF2;
    pub const UNPACK_SKIP_ROWS: u32 = 0x0CF3;
    pub const UNPACK_SKIP_PIXELS: u32 = 0x0CF4;
    pub const UNPACK_ALIGNMENT: u32 = 0x0CF5;
}

type Size = i32;

// SAFETY: each prototype is the one `<OpenGL/gl3.h>` gives the name.
static GET_INTEGERV: Entry<unsafe extern "C" fn(u32, *mut i32)> =
    unsafe { Entry::new(c"glGetIntegerv") };
static PIXEL_STOREI: Entry<unsafe extern "C" fn(u32, i32)> =
    unsafe { Entry::new(c"glPixelStorei") };
static BIND_BUFFER: Entry<unsafe extern "C" fn(u32, u32)> = unsafe { Entry::new(c"glBindBuffer") };
static BIND_TEXTURE: Entry<unsafe extern "C" fn(u32, u32)> =
    unsafe { Entry::new(c"glBindTexture") };
static DELETE_TEXTURES: Entry<unsafe extern "C" fn(Size, *const u32)> =
    unsafe { Entry::new(c"glDeleteTextures") };
static TEX_IMAGE_2D: Entry<
    unsafe extern "C" fn(u32, i32, i32, Size, Size, i32, u32, u32, *const c_void),
> = unsafe { Entry::new(c"glTexImage2D") };
static TEX_SUB_IMAGE_2D: Entry<
    unsafe extern "C" fn(u32, i32, i32, i32, Size, Size, u32, u32, *const c_void),
> = unsafe { Entry::new(c"glTexSubImage2D") };
static COPY_TEX_IMAGE_2D: Entry<unsafe extern "C" fn(u32, i32, u32, i32, i32, Size, Size, i32)> =
    unsafe { Entry::new(c"glCopyTexImage2D") };
static COPY_TEX_SUB_IMAGE_2D: Entry<
    unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, Size, Size),
> = unsafe { Entry::new(c"glCopyTexSubImage2D") };
static BIND_FRAMEBUFFER: Entry<unsafe extern "C" fn(u32, u32)> =
    unsafe { Entry::new(c"glBindFramebuffer") };
static BIND_FRAMEBUFFER_EXT: Entry<unsafe extern "C" fn(u32, u32)> =
    unsafe { Entry::new(c"glBindFramebufferEXT") };
static GEN_FRAMEBUFFERS: Entry<unsafe extern "C" fn(Size, *mut u32)> =
    unsafe { Entry::new(c"glGenFramebuffers") };
static DELETE_FRAMEBUFFERS: Entry<unsafe extern "C" fn(Size, *const u32)> =
    unsafe { Entry::new(c"glDeleteFramebuffers") };
static IS_FRAMEBUFFER: Entry<unsafe extern "C" fn(u32) -> u8> =
    unsafe { Entry::new(c"glIsFramebuffer") };
static FRAMEBUFFER_TEXTURE_2D: Entry<unsafe extern "C" fn(u32, u32, u32, u32, i32)> =
    unsafe { Entry::new(c"glFramebufferTexture2D") };
static CHECK_FRAMEBUFFER_STATUS: Entry<unsafe extern "C" fn(u32) -> u32> =
    unsafe { Entry::new(c"glCheckFramebufferStatus") };
static GET_ATTACHMENT_PARAMETERIV: Entry<unsafe extern "C" fn(u32, u32, u32, *mut i32)> =
    unsafe { Entry::new(c"glGetFramebufferAttachmentParameteriv") };
static READ_PIXELS: Entry<unsafe extern "C" fn(i32, i32, Size, Size, u32, u32, *mut c_void)> =
    unsafe { Entry::new(c"glReadPixels") };

/// The driver functions a binding needs, all or none.
#[derive(Clone, Copy)]
struct Gl {
    get_integerv: unsafe extern "C" fn(u32, *mut i32),
    pixel_storei: unsafe extern "C" fn(u32, i32),
    bind_buffer: unsafe extern "C" fn(u32, u32),
    tex_image_2d: unsafe extern "C" fn(u32, i32, i32, Size, Size, i32, u32, u32, *const c_void),
    tex_sub_image_2d: unsafe extern "C" fn(u32, i32, i32, i32, Size, Size, u32, u32, *const c_void),
    bind_framebuffer: unsafe extern "C" fn(u32, u32),
    gen_framebuffers: unsafe extern "C" fn(Size, *mut u32),
    delete_framebuffers: unsafe extern "C" fn(Size, *const u32),
    is_framebuffer: unsafe extern "C" fn(u32) -> u8,
    framebuffer_texture_2d: unsafe extern "C" fn(u32, u32, u32, u32, i32),
    check_framebuffer_status: unsafe extern "C" fn(u32) -> u32,
    get_attachment_parameteriv: unsafe extern "C" fn(u32, u32, u32, *mut i32),
    read_pixels: unsafe extern "C" fn(i32, i32, Size, Size, u32, u32, *mut c_void),
}

impl Gl {
    fn load() -> Option<Gl> {
        Some(Gl {
            get_integerv: GET_INTEGERV.get()?,
            pixel_storei: PIXEL_STOREI.get()?,
            bind_buffer: BIND_BUFFER.get()?,
            tex_image_2d: TEX_IMAGE_2D.get()?,
            tex_sub_image_2d: TEX_SUB_IMAGE_2D.get()?,
            bind_framebuffer: BIND_FRAMEBUFFER.get()?,
            gen_framebuffers: GEN_FRAMEBUFFERS.get()?,
            delete_framebuffers: DELETE_FRAMEBUFFERS.get()?,
            is_framebuffer: IS_FRAMEBUFFER.get()?,
            framebuffer_texture_2d: FRAMEBUFFER_TEXTURE_2D.get()?,
            check_framebuffer_status: CHECK_FRAMEBUFFER_STATUS.get()?,
            get_attachment_parameteriv: GET_ATTACHMENT_PARAMETERIV.get()?,
            read_pixels: READ_PIXELS.get()?,
        })
    }

    fn integer(&self, name: u32) -> i32 {
        let mut value = 0;
        // SAFETY: one value, for a name that has one.
        unsafe { (self.get_integerv)(name, &mut value) };
        value
    }
}

/// The pixel store state a transfer depends on, saved so the guest's own is
/// left as it was.
struct PixelStore {
    buffer: (u32, i32),
    values: [(u32, i32); 4],
}

/// The unpack or pack names: buffer target, its binding, row length, skips
/// and alignment.
type StoreNames = (u32, u32, [u32; 4]);
const UNPACK: StoreNames = (
    gl::PIXEL_UNPACK_BUFFER,
    gl::PIXEL_UNPACK_BUFFER_BINDING,
    [
        gl::UNPACK_ROW_LENGTH,
        gl::UNPACK_SKIP_ROWS,
        gl::UNPACK_SKIP_PIXELS,
        gl::UNPACK_ALIGNMENT,
    ],
);
const PACK: StoreNames = (
    gl::PIXEL_PACK_BUFFER,
    gl::PIXEL_PACK_BUFFER_BINDING,
    [
        gl::PACK_ROW_LENGTH,
        gl::PACK_SKIP_ROWS,
        gl::PACK_SKIP_PIXELS,
        gl::PACK_ALIGNMENT,
    ],
);

impl PixelStore {
    /// Save the state `names` cover and set it for a tightly described client
    /// image whose rows are `row_length` pixels apart.
    fn set(gl: &Gl, names: StoreNames, row_length: i32) -> PixelStore {
        let (target, binding, stores) = names;
        let saved = PixelStore {
            buffer: (target, gl.integer(binding)),
            values: stores.map(|name| (name, gl.integer(name))),
        };
        let [row, skip_rows, skip_pixels, alignment] = stores;
        // SAFETY: valid names and values for the current context.
        unsafe {
            (gl.bind_buffer)(target, 0);
            (gl.pixel_storei)(row, row_length);
            (gl.pixel_storei)(skip_rows, 0);
            (gl.pixel_storei)(skip_pixels, 0);
            (gl.pixel_storei)(alignment, 1);
        }
        saved
    }

    fn restore(self, gl: &Gl) {
        // SAFETY: the values read back from the same context.
        unsafe {
            (gl.bind_buffer)(self.buffer.0, self.buffer.1 as u32);
            for (name, value) in self.values {
                (gl.pixel_storei)(name, value);
            }
        }
    }
}

/// The bytes one pixel of `format` and `kind` takes, for the pairs whose
/// layout an IOSurface can hold; `None` for anything else.
fn bytes_per_pixel(format: u32, kind: u32) -> Option<usize> {
    use gl::*;
    let channels = match format {
        RED | LUMINANCE | ALPHA => 1,
        RG | LUMINANCE_ALPHA => 2,
        RGBA | BGRA => 4,
        _ => return None,
    };
    match kind {
        UNSIGNED_BYTE => Some(channels),
        UNSIGNED_INT_8_8_8_8_REV if channels == 4 => Some(4),
        UNSIGNED_SHORT | HALF_FLOAT => Some(channels * 2),
        FLOAT => Some(channels * 4),
        _ => None,
    }
}

/// The query naming the texture bound to `target`, for the targets a surface
/// can be bound to.
fn binding_of(target: u32) -> Option<u32> {
    match target {
        gl::TEXTURE_2D => Some(gl::TEXTURE_BINDING_2D),
        gl::TEXTURE_RECTANGLE => Some(gl::TEXTURE_BINDING_RECTANGLE),
        _ => None,
    }
}

/// One texture whose storage stands in for a surface's.
struct Binding {
    /// The share group the texture name belongs to.
    group: usize,
    texture: u32,
    target: u32,
    /// Retained for as long as the binding lasts.
    surface: usize,
    plane: usize,
    format: u32,
    kind: u32,
    width: i32,
    height: i32,
    /// Pixels between the starts of two rows of the surface.
    row_length: i32,
    /// The surface's seed when the two last agreed.
    seed: u32,
    /// Written through GL in a way no framebuffer shows.
    written: bool,
}

impl Binding {
    fn base(&self) -> *mut c_void {
        // SAFETY: a surface this binding retains.
        unsafe { iosurface::IOSurfaceGetBaseAddressOfPlane(self.surface as CFTypeRef, self.plane) }
    }

    fn seed(&self) -> u32 {
        // SAFETY: as `base`.
        unsafe { iosurface::IOSurfaceGetSeed(self.surface as CFTypeRef) }
    }

    /// Replace the texture's contents with the surface's. The texture is the
    /// one bound to `target`.
    fn copy_in(&mut self, gl: &Gl) {
        let store = PixelStore::set(gl, UNPACK, self.row_length);
        // SAFETY: `row_length * height` pixels of the surface, which holds them.
        unsafe {
            (gl.tex_sub_image_2d)(
                self.target,
                0,
                0,
                0,
                self.width,
                self.height,
                self.format,
                self.kind,
                self.base(),
            )
        };
        store.restore(gl);
        self.seed = self.seed();
    }

    /// Replace the surface's contents with the texture's, under a write lock.
    fn copy_out(&mut self, gl: &Gl) {
        let read = gl.integer(gl::READ_FRAMEBUFFER_BINDING) as u32;
        let mut framebuffer = 0;
        // SAFETY: one name out, then a framebuffer of this context's.
        unsafe {
            (gl.gen_framebuffers)(1, &mut framebuffer);
            (gl.bind_framebuffer)(gl::READ_FRAMEBUFFER, framebuffer);
            (gl.framebuffer_texture_2d)(
                gl::READ_FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                self.target,
                self.texture,
                0,
            );
        }
        // SAFETY: the framebuffer bound above.
        if unsafe { (gl.check_framebuffer_status)(gl::READ_FRAMEBUFFER) }
            == gl::FRAMEBUFFER_COMPLETE
        {
            let store = PixelStore::set(gl, PACK, self.row_length);
            let surface = self.surface as CFTypeRef;
            let mut seed = 0;
            // SAFETY: a retained surface, and `row_length * height` pixels of
            // it to read into.
            unsafe {
                iosurface::IOSurfaceLock(surface, 0, std::ptr::null_mut());
                (gl.read_pixels)(
                    0,
                    0,
                    self.width,
                    self.height,
                    self.format,
                    self.kind,
                    self.base(),
                );
                iosurface::IOSurfaceUnlock(surface, 0, &mut seed);
            }
            store.restore(gl);
            self.seed = seed;
        }
        // SAFETY: the guest's binding, and the framebuffer made above.
        unsafe {
            (gl.bind_framebuffer)(gl::READ_FRAMEBUFFER, read);
            (gl.delete_framebuffers)(1, &framebuffer);
        }
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        // SAFETY: the reference taken when the binding was made.
        unsafe { corefoundation::api::CFRelease(self.surface as CFTypeRef) };
    }
}

struct Tracking {
    bindings: Vec<Binding>,
    /// Framebuffers bound for drawing since their context's last flush, as
    /// (context, framebuffer).
    drawn: BTreeSet<(usize, u32)>,
}

static TRACKING: Mutex<Tracking> = Mutex::new(Tracking {
    bindings: Vec::new(),
    drawn: BTreeSet::new(),
});

/// How many bindings exist, so GL calls in a program that never binds a
/// surface pass straight through.
static BINDINGS: AtomicUsize = AtomicUsize::new(0);

fn tracking() -> std::sync::MutexGuard<'static, Tracking> {
    TRACKING.lock().unwrap_or_else(|e| e.into_inner())
}

fn active() -> bool {
    BINDINGS.load(Ordering::Acquire) != 0
}

impl Tracking {
    fn retain(&mut self, keep: impl FnMut(&Binding) -> bool) {
        self.bindings.retain(keep);
        BINDINGS.store(self.bindings.len(), Ordering::Release);
    }

    fn find(&mut self, group: usize, texture: u32) -> Option<&mut Binding> {
        self.bindings
            .iter_mut()
            .find(|b| b.group == group && b.texture == texture)
    }
}

/// The current context and its share group, or `None` with none current.
fn current() -> Option<(usize, usize)> {
    // SAFETY: no arguments; the handle is this crate's or null.
    let context = unsafe { appkit::opengl::CGLGetCurrentContext() };
    if context.is_null() {
        return None;
    }
    // SAFETY: the current context's handle.
    let group = unsafe { appkit::opengl::CGLGetShareGroup(context) };
    Some((context as usize, group as usize))
}

/// The texture bound to `target` in the current context, for a target a
/// surface can be bound to.
fn bound_texture(gl: &Gl, target: u32) -> Option<u32> {
    binding_of(target).map(|query| gl.integer(query) as u32)
}

/// `CGLError CGLTexImageIOSurface2D(CGLContextObj ctx, GLenum target,
/// GLenum internal_format, GLsizei width, GLsizei height, GLenum format,
/// GLenum type, IOSurfaceRef ioSurface, GLuint plane)`
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind(
    context: *mut c_void,
    target: u32,
    internal_format: u32,
    width: i32,
    height: i32,
    format: u32,
    kind: u32,
    surface: CFTypeRef,
    plane: u32,
) -> i32 {
    let Some((current_context, group)) = current() else {
        return error::BAD_CONTEXT;
    };
    // The texture is the one bound in the current context, so the context
    // named has to be it.
    if context as usize != current_context {
        return error::BAD_CONTEXT;
    }
    if binding_of(target).is_none() {
        return error::BAD_ENUMERATION;
    }
    if !iosurface::is_surface(surface) || width <= 0 || height <= 0 {
        return error::BAD_VALUE;
    }
    let Some(bytes) = bytes_per_pixel(format, kind) else {
        eprintln!(
            "rosemary: CGLTexImageIOSurface2D: refused - format {format:#x} with type {kind:#x} \
             has no layout a surface can hold here"
        );
        return error::BAD_MATCH;
    };
    let plane = plane as usize;
    // SAFETY: a surface, checked above. A plane it does not have is empty.
    let (surface_width, surface_height, row) = unsafe {
        (
            iosurface::IOSurfaceGetWidthOfPlane(surface, plane),
            iosurface::IOSurfaceGetHeightOfPlane(surface, plane),
            iosurface::IOSurfaceGetBytesPerRowOfPlane(surface, plane),
        )
    };
    let (columns, rows) = (width as usize, height as usize);
    if columns > surface_width || rows > surface_height || row % bytes != 0 || row / bytes < columns
    {
        return error::BAD_VALUE;
    }
    let Some(gl) = Gl::load() else {
        return error::BAD_CONTEXT;
    };
    let Some(texture) = bound_texture(&gl, target).filter(|t| *t != 0) else {
        return error::BAD_MATCH;
    };

    // SAFETY: a surface; the reference is the binding's.
    unsafe { corefoundation::api::CFRetain(surface) };
    let binding = Binding {
        group,
        texture,
        target,
        surface: surface as usize,
        plane,
        format,
        kind,
        width,
        height,
        row_length: (row / bytes) as i32,
        seed: 0,
        written: false,
    };
    let store = PixelStore::set(&gl, UNPACK, binding.row_length);
    // SAFETY: `row_length * height` pixels of a retained surface.
    unsafe {
        (gl.tex_image_2d)(
            target,
            0,
            internal_format as i32,
            width,
            height,
            0,
            format,
            kind,
            binding.base(),
        )
    };
    store.restore(&gl);
    let mut binding = binding;
    binding.seed = binding.seed();

    let mut tracking = tracking();
    tracking.retain(|b| !(b.group == group && b.texture == texture));
    tracking.bindings.push(binding);
    BINDINGS.store(tracking.bindings.len(), Ordering::Release);
    0
}

/// Copy out every texture of the current share group that may have been
/// drawn into, for a `glFlush`, `glFinish` or `CGLFlushDrawable`.
pub(crate) fn publish() {
    if !active() {
        return;
    }
    let (Some((context, group)), Some(gl)) = (current(), Gl::load()) else {
        return;
    };
    let mut tracking = tracking();
    if !tracking.bindings.iter().any(|b| b.group == group) {
        return;
    }
    let mut framebuffers: Vec<u32> = tracking
        .drawn
        .iter()
        .filter(|(c, _)| *c == context)
        .map(|(_, f)| *f)
        .collect();
    tracking.drawn.retain(|(c, _)| *c != context);
    // The framebuffer still bound may be drawn into after this, so it is
    // copied out now and stays a candidate for the next flush.
    let draw = gl.integer(gl::DRAW_FRAMEBUFFER_BINDING) as u32;
    if draw != 0 {
        framebuffers.push(draw);
        tracking.drawn.insert((context, draw));
    }
    let attached = attached_textures(&gl, &framebuffers);
    for binding in tracking.bindings.iter_mut().filter(|b| b.group == group) {
        if binding.written || attached.contains(&binding.texture) {
            binding.copy_out(&gl);
            binding.written = false;
        }
    }
}

/// The textures attached to any colour attachment of `framebuffers`, which
/// belong to the current context.
fn attached_textures(gl: &Gl, framebuffers: &[u32]) -> BTreeSet<u32> {
    let mut textures = BTreeSet::new();
    if framebuffers.is_empty() {
        return textures;
    }
    let read = gl.integer(gl::READ_FRAMEBUFFER_BINDING) as u32;
    let colors = gl.integer(gl::MAX_COLOR_ATTACHMENTS).max(1) as u32;
    for &framebuffer in framebuffers {
        // A name the guest has deleted since is no longer a framebuffer, and
        // binding it would be an error the guest could see.
        // SAFETY: any name may be asked about.
        if unsafe { (gl.is_framebuffer)(framebuffer) } == 0 {
            continue;
        }
        // SAFETY: a framebuffer of the current context.
        unsafe { (gl.bind_framebuffer)(gl::READ_FRAMEBUFFER, framebuffer) };
        for attachment in (0..colors).map(|i| gl::COLOR_ATTACHMENT0 + i) {
            let (mut kind, mut name) = (0, 0);
            // SAFETY: an attachment point below the context's maximum.
            unsafe {
                (gl.get_attachment_parameteriv)(
                    gl::READ_FRAMEBUFFER,
                    attachment,
                    gl::ATTACHMENT_OBJECT_TYPE,
                    &mut kind,
                );
                if kind == gl::TEXTURE {
                    (gl.get_attachment_parameteriv)(
                        gl::READ_FRAMEBUFFER,
                        attachment,
                        gl::ATTACHMENT_OBJECT_NAME,
                        &mut name,
                    );
                    textures.insert(name as u32);
                }
            }
        }
    }
    // SAFETY: the guest's binding.
    unsafe { (gl.bind_framebuffer)(gl::READ_FRAMEBUFFER, read) };
    textures
}

/// End the binding of the texture bound to `target`, whose storage the guest
/// is about to replace.
fn unbind_bound(target: u32) {
    if !active() {
        return;
    }
    let (Some((_, group)), Some(gl)) = (current(), Gl::load()) else {
        return;
    };
    if let Some(texture) = bound_texture(&gl, target) {
        tracking().retain(|b| !(b.group == group && b.texture == texture));
    }
}

/// Mark the texture bound to `target` as written through GL.
fn mark_bound_written(target: u32) {
    if !active() {
        return;
    }
    let (Some((_, group)), Some(gl)) = (current(), Gl::load()) else {
        return;
    };
    if let Some(texture) = bound_texture(&gl, target)
        && let Some(binding) = tracking().find(group, texture)
    {
        binding.written = true;
    }
}

fn note_draw_framebuffer(target: u32, framebuffer: u32) {
    if !active() || framebuffer == 0 || !matches!(target, gl::FRAMEBUFFER | gl::DRAW_FRAMEBUFFER) {
        return;
    }
    if let Some((context, _)) = current() {
        tracking().drawn.insert((context, framebuffer));
    }
}

pub(crate) unsafe extern "C" fn bind_texture(target: u32, texture: u32) {
    if let Some(real) = BIND_TEXTURE.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, texture) };
    }
    if !active() {
        return;
    }
    let (Some((_, group)), Some(gl)) = (current(), Gl::load()) else {
        return;
    };
    let mut tracking = tracking();
    if let Some(binding) = tracking.find(group, texture)
        && binding.target == target
        && !binding.written
        && binding.seed() != binding.seed
    {
        binding.copy_in(&gl);
    }
}

pub(crate) unsafe extern "C" fn delete_textures(count: Size, textures: *const u32) {
    if active()
        && count > 0
        && !textures.is_null()
        && let Some((_, group)) = current()
    {
        // SAFETY: the guest's `count` names.
        let names = unsafe { std::slice::from_raw_parts(textures, count as usize) };
        tracking().retain(|b| !(b.group == group && names.contains(&b.texture)));
    }
    if let Some(real) = DELETE_TEXTURES.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(count, textures) };
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "C" fn tex_image_2d(
    target: u32,
    level: i32,
    internal_format: i32,
    width: Size,
    height: Size,
    border: i32,
    format: u32,
    kind: u32,
    pixels: *const c_void,
) {
    if level == 0 {
        unbind_bound(target);
    }
    if let Some(real) = TEX_IMAGE_2D.get() {
        // SAFETY: the guest's call, passed on.
        unsafe {
            real(
                target,
                level,
                internal_format,
                width,
                height,
                border,
                format,
                kind,
                pixels,
            )
        };
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "C" fn copy_tex_image_2d(
    target: u32,
    level: i32,
    internal_format: u32,
    x: i32,
    y: i32,
    width: Size,
    height: Size,
    border: i32,
) {
    if level == 0 {
        unbind_bound(target);
    }
    if let Some(real) = COPY_TEX_IMAGE_2D.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, level, internal_format, x, y, width, height, border) };
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "C" fn tex_sub_image_2d(
    target: u32,
    level: i32,
    x: i32,
    y: i32,
    width: Size,
    height: Size,
    format: u32,
    kind: u32,
    pixels: *const c_void,
) {
    if let Some(real) = TEX_SUB_IMAGE_2D.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, level, x, y, width, height, format, kind, pixels) };
    }
    if level == 0 {
        mark_bound_written(target);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe extern "C" fn copy_tex_sub_image_2d(
    target: u32,
    level: i32,
    x_offset: i32,
    y_offset: i32,
    x: i32,
    y: i32,
    width: Size,
    height: Size,
) {
    if let Some(real) = COPY_TEX_SUB_IMAGE_2D.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, level, x_offset, y_offset, x, y, width, height) };
    }
    if level == 0 {
        mark_bound_written(target);
    }
}

pub(crate) unsafe extern "C" fn bind_framebuffer(target: u32, framebuffer: u32) {
    if let Some(real) = BIND_FRAMEBUFFER.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, framebuffer) };
    }
    note_draw_framebuffer(target, framebuffer);
}

pub(crate) unsafe extern "C" fn bind_framebuffer_ext(target: u32, framebuffer: u32) {
    if let Some(real) = BIND_FRAMEBUFFER_EXT.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, framebuffer) };
    }
    note_draw_framebuffer(target, framebuffer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_follow_the_format_and_type() {
        assert_eq!(
            bytes_per_pixel(gl::BGRA, gl::UNSIGNED_INT_8_8_8_8_REV),
            Some(4)
        );
        assert_eq!(bytes_per_pixel(gl::RED, gl::UNSIGNED_BYTE), Some(1));
        assert_eq!(bytes_per_pixel(gl::RG, gl::UNSIGNED_BYTE), Some(2));
        assert_eq!(bytes_per_pixel(gl::RGBA, gl::HALF_FLOAT), Some(8));
        assert_eq!(bytes_per_pixel(gl::RED, gl::UNSIGNED_INT_8_8_8_8_REV), None);
        // `GL_YCBCR_422_APPLE`, which no host driver has.
        assert_eq!(bytes_per_pixel(0x85B9, gl::UNSIGNED_BYTE), None);
    }
}
