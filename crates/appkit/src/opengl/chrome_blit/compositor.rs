//! Windows shown with OpenGL alone, on a host whose Vulkan has no GPU: the
//! store, uploaded, under the frames of the window's OpenGL views, which
//! reach it in renderbuffers their contexts share with ones made here.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use objc::object::Id;
use sdl3::video;

use super::*;
use crate::backing::{Rect, Store};

/// Set once a window could not be composited, or only by the CPU; none is from
/// then on.
static GIVEN_UP: AtomicBool = AtomicBool::new(false);

/// Whether `window`, which holds OpenGL views, is to be shown from here.
pub(crate) fn suits(window: Id) -> bool {
    (video::is_wayland() || video::is_x11())
        && !GIVEN_UP.load(Ordering::Relaxed)
        && !crate::backing::presents_on_a_gpu()
        && !crate::backing::holds_metal_layer(window)
}

/// A view's context, to share objects with.
#[derive(Clone, Copy)]
pub(in crate::opengl) struct Sharer {
    /// Never another context's, which the address of one may become.
    pub id: usize,
    pub context: sdl3::GlContext,
    pub version: Option<(i32, i32, i32)>,
}

/// The fences after the last drawing into a frame and the last reading of it.
struct Fences {
    drawn: *mut c_void,
    read: *mut c_void,
}

/// A frame of an OpenGL view, bottom row first and with the alpha the guest
/// drew.
///
/// A renderbuffer, because a legacy context lets the guest choose the names of
/// its textures, and one of ours could be among them.
pub struct Rendered {
    renderbuffer: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    sharer: Sharer,
    fences: Mutex<Fences>,
}

// SAFETY: the names of objects any context of the share group can use.
unsafe impl Send for Rendered {}
// SAFETY: as above; the fences are behind a lock.
unsafe impl Sync for Rendered {}

/// What frames let go of, by the id of the context to delete it in.
static RETIRED: Mutex<Vec<(usize, u32, [usize; 2])>> = Mutex::new(Vec::new());

impl Drop for Rendered {
    fn drop(&mut self) {
        let fences = self.fences.get_mut().unwrap_or_else(|e| e.into_inner());
        let fences = [fences.drawn as usize, fences.read as usize];
        lock(&RETIRED).push((self.sharer.id, self.renderbuffer, fences));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wait on the GPU for `fence`, null for none.
///
/// # Safety
///
/// A fence of the current context's share group.
unsafe fn wait(frames: &Frames, fence: *mut c_void) {
    if !fence.is_null() {
        // SAFETY: the caller's.
        unsafe { (frames.WaitSync)(fence, 0, TIMEOUT_IGNORED) };
    }
}

/// Put a fence after the current context's work so far, in place of `fence`.
///
/// # Safety
///
/// Null, or a fence of the current context's share group.
unsafe fn renew(frames: &Frames, fence: &mut *mut c_void) {
    // SAFETY: the caller's; deleting null does nothing. Flushed, as another
    // context would otherwise wait for a fence that was never submitted.
    unsafe {
        (frames.DeleteSync)(*fence);
        *fence = (frames.FenceSync)(SYNC_GPU_COMMANDS_COMPLETE, 0);
        (frames.Flush)();
    }
}

impl Rendered {
    /// Made in `sharer`'s context, which is current.
    pub(in crate::opengl) fn new(sharer: Sharer, size: (u32, u32)) -> Result<Rendered, String> {
        let (gl, frames) = gl()
            .and_then(|gl| Some((gl, gl.frames.as_ref()?)))
            .ok_or("this OpenGL has no fences or renderbuffers")?;
        lock(&RETIRED).retain(|&(id, renderbuffer, fences)| {
            if id != sharer.id {
                return true;
            }
            // SAFETY: objects of this context's share group.
            unsafe {
                (frames.DeleteRenderbuffers)(1, &renderbuffer);
                for fence in fences {
                    (frames.DeleteSync)(fence as *mut c_void);
                }
            }
            false
        });
        let (mut renderbuffer, mut bound) = (0, 0);
        // SAFETY: the current context, whose binding is put back.
        unsafe {
            (gl.GetIntegerv)(RENDERBUFFER_BINDING, &mut bound);
            (frames.GenRenderbuffers)(1, &mut renderbuffer);
            (frames.BindRenderbuffer)(RENDERBUFFER, renderbuffer);
            let (width, height) = (size.0 as i32, size.1 as i32);
            (frames.RenderbufferStorage)(RENDERBUFFER, RGBA8 as u32, width, height);
            (frames.BindRenderbuffer)(RENDERBUFFER, bound as u32);
        }
        Ok(Rendered {
            renderbuffer,
            width: size.0,
            height: size.1,
            sharer,
            fences: Mutex::new(Fences {
                drawn: std::ptr::null_mut(),
                read: std::ptr::null_mut(),
            }),
        })
    }

    /// Draw the bottom left of the current context's default framebuffer into
    /// the frame, which nothing shows any more.
    pub(in crate::opengl) fn draw(&self) -> bool {
        let Some((gl, frames)) = gl().and_then(|gl| Some((gl, gl.frames.as_ref()?))) else {
            return false;
        };
        let mut fences = lock(&self.fences);
        // SAFETY: the context the frame was made in, or a sibling of it.
        unsafe {
            wait(frames, fences.read);
            let size = (self.width as i32, self.height as i32);
            let done = blit_framebuffer(gl, size, false, || {
                self.attach(frames, DRAW_FRAMEBUFFER);
            });
            renew(frames, &mut fences.drawn);
            done
        }
    }

    /// # Safety
    ///
    /// A framebuffer of this module's is bound to `target`.
    unsafe fn attach(&self, frames: &Frames, target: u32) {
        // SAFETY: the caller's, in a context sharing the renderbuffer.
        unsafe {
            (frames.FramebufferRenderbuffer)(
                target,
                COLOR_ATTACHMENT0,
                RENDERBUFFER,
                self.renderbuffer,
            )
        }
    }
}

/// A context for one window, with a framebuffer to read from bound in it.
struct Reader {
    context: sdl3::GlContext,
}

impl Reader {
    /// Current on `window` when it returns.
    fn new(window: sdl3::Window, sharer: Option<Sharer>) -> Result<Reader, String> {
        let (share, version) = sharer.map_or((std::ptr::null_mut(), None), |sharer| {
            (sharer.context, sharer.version)
        });
        let context = video::gl_create_shared_context(window, share, version)?;
        let reader = Reader { context };
        reader.make_current(window)?;
        let gl = gl().ok_or("this OpenGL has no framebuffers")?;
        let mut framebuffer = 0;
        // SAFETY: the context just made current, which only this module uses.
        unsafe {
            (gl.GenFramebuffers)(1, &mut framebuffer);
            (gl.BindFramebuffer)(READ_FRAMEBUFFER, framebuffer);
        }
        Ok(reader)
    }

    fn make_current(&self, window: sdl3::Window) -> Result<(), String> {
        match video::gl_make_current(window, self.context) {
            true => Ok(()),
            false => Err(sdl3::error()),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        video::gl_destroy_context(self.context);
    }
}

/// The copy of a window's store its context has.
#[derive(Default)]
struct Upload {
    texture: u32,
    size: (u32, u32),
    /// The store's instance and generation.
    of: (u64, u64),
    /// Where frames hid changes that were left out.
    stale: Rect,
}

struct Compositor {
    window: usize,
    base: Reader,
    /// Asked once.
    software: Option<bool>,
    upload: Upload,
    /// By the id of the view's context.
    views: Vec<(usize, Reader)>,
}

// SAFETY: contexts are current only inside this module's calls, under the lock.
unsafe impl Send for Compositor {}

static COMPOSITORS: Mutex<Vec<Compositor>> = Mutex::new(Vec::new());

/// Run `f` with `window`'s compositor, and put back the thread's context.
fn with<T>(
    window: sdl3::Window,
    f: impl FnOnce(&mut Compositor) -> Result<T, String>,
) -> Result<T, String> {
    let mut all = lock(&COMPOSITORS);
    video::keep_gl_context(|| {
        let at = match all.iter().position(|c| c.window == window as usize) {
            Some(at) => at,
            None => {
                all.push(Compositor {
                    window: window as usize,
                    base: Reader::new(window, None)?,
                    software: None,
                    upload: Upload::default(),
                    views: Vec::new(),
                });
                all.len() - 1
            }
        };
        f(&mut all[at])
    })
}

/// Let go of what a window being destroyed was shown with.
pub(crate) fn forget(window: sdl3::Window) {
    lock(&COMPOSITORS).retain(|c| c.window != window as usize);
}

/// Show `store` with `frames` over it, in order. Where this is false, the frames
/// are to be read and then the window [given up](give_up).
pub(crate) fn present(
    window: sdl3::Window,
    store: &Store,
    frames: &[(Arc<Rendered>, Rect)],
) -> bool {
    with(window, |compositor| compositor.present(store, frames)).unwrap_or_else(|why| {
        eprintln!("rosemary: appkit: OpenGL views' frames will be read back: {why}");
        false
    })
}

/// Leave `window`, and every later one, to SDL's own window surface.
pub(crate) fn give_up(window: sdl3::Window) {
    GIVEN_UP.store(true, Ordering::Relaxed);
    crate::window::stop_compositing_with_opengl(window);
    forget(window);
}

/// Whether the current context draws with the CPU, which blends a frame itself
/// for much less than it takes to draw a whole window with it.
fn draws_with_the_cpu(gl: &Gl) -> bool {
    /// Mesa's software renderers, as `GL_RENDERER` starts.
    const SOFTWARE: [&[u8]; 3] = [b"llvmpipe", b"softpipe", b"Software Rasterizer"];
    // SAFETY: a context is current; its strings last as long as it does.
    let renderer = unsafe {
        let name = (gl.GetString)(RENDERER);
        if name.is_null() {
            return false;
        }
        CStr::from_ptr(name.cast())
    };
    SOFTWARE
        .iter()
        .any(|name| renderer.to_bytes().starts_with(name))
}

/// `frame` as opaque B, G, R, A, top row first.
pub(crate) fn pixels(window: sdl3::Window, frame: &Rendered) -> Option<Vec<u8>> {
    with(window, |compositor| {
        let (gl, frames) = compositor.reader(frame.sharer)?;
        let fences = lock(&frame.fences);
        let mut pixels = vec![0; frame.width as usize * frame.height as usize * 4];
        // SAFETY: a context of this module's, and a buffer of the size read.
        unsafe {
            wait(frames, fences.drawn);
            frame.attach(frames, READ_FRAMEBUFFER);
            (gl.ReadPixels)(
                0,
                0,
                frame.width as i32,
                frame.height as i32,
                BGRA,
                UNSIGNED_BYTE,
                pixels.as_mut_ptr().cast(),
            );
            (frames.FramebufferRenderbuffer)(READ_FRAMEBUFFER, COLOR_ATTACHMENT0, RENDERBUFFER, 0);
        }
        upright(&mut pixels, frame.width as usize * 4);
        Ok(pixels)
    })
    .ok()
}

impl Compositor {
    /// Make the context sharing with `sharer` current.
    fn reader(&mut self, sharer: Sharer) -> Result<(&'static Gl, &'static Frames), String> {
        let window = self.window as sdl3::Window;
        match self.views.iter().find(|(id, _)| *id == sharer.id) {
            Some((_, reader)) => reader.make_current(window)?,
            None => self
                .views
                .push((sharer.id, Reader::new(window, Some(sharer))?)),
        }
        gl().and_then(|gl| Some((gl, gl.frames.as_ref()?)))
            .ok_or_else(|| "this OpenGL has no fences or renderbuffers".into())
    }

    fn present(&mut self, store: &Store, frames: &[(Arc<Rendered>, Rect)]) -> Result<bool, String> {
        let window = self.window as sdl3::Window;
        self.base.make_current(window)?;
        let (width, height) = video::window_size_in_pixels(window).ok_or_else(sdl3::error)?;
        let gl = gl().ok_or("this OpenGL has no framebuffers")?;
        if *self.software.get_or_insert_with(|| draws_with_the_cpu(gl)) {
            return Ok(false);
        }
        let hidden: Vec<Rect> = frames.iter().map(|(_, rect)| *rect).collect();
        // SAFETY: this module's own context, whose state nothing else sees.
        unsafe {
            (gl.ClearColor)(0.0, 0.0, 0.0, 0.0);
            (gl.Clear)(COLOR_BUFFER_BIT);
            self.upload.update(gl, store, &hidden);
            let (w, h) = (store.width as i32, store.height as i32);
            // The store's first row is the top; GL's is the bottom.
            blit_from_bound(gl, (w, h), (0, height, w, height - h));
        }
        for (frame, rect) in frames {
            let (gl, shared) = self.reader(frame.sharer)?;
            let mut fences = lock(&frame.fences);
            let size = (frame.width as i32, frame.height as i32);
            let (x, w, h) = (rect.x as i32, rect.width as i32, rect.height as i32);
            let y = height - rect.y as i32 - h;
            // SAFETY: as above, in a context sharing the frame.
            unsafe {
                wait(shared, fences.drawn);
                frame.attach(shared, READ_FRAMEBUFFER);
                blit_from_bound(gl, size, (x, y, x + w, y + h));
                (shared.FramebufferRenderbuffer)(
                    READ_FRAMEBUFFER,
                    COLOR_ATTACHMENT0,
                    RENDERBUFFER,
                    0,
                );
                // A Mac's GL view hides what is behind it whatever alpha it
                // drew.
                (gl.Enable)(SCISSOR_TEST);
                (gl.Scissor)(x, y, w, h);
                (gl.ColorMask)(0, 0, 0, 1);
                (gl.ClearColor)(0.0, 0.0, 0.0, 1.0);
                (gl.Clear)(COLOR_BUFFER_BIT);
                (gl.ColorMask)(1, 1, 1, 1);
                (gl.Disable)(SCISSOR_TEST);
                renew(shared, &mut fences.read);
            }
        }
        if !crate::window::shows_guest_alpha(window) {
            let chrome = crate::decor::pixels(window);
            // SAFETY: a context of this module's is current.
            unsafe { seal_window(gl, window, chrome.as_deref(), (width, height)) };
        }
        mask_outside_logical_frame(crate::window::window_for(window), window);
        #[cfg(test)]
        tests::capture(gl, window, (width, height));
        // The views' own flushes are what a frame is paced by. SDL keeps one
        // interval for every window on some of its backends.
        let interval = video::gl_swap_interval().filter(|interval| *interval != 0);
        if interval.is_some() {
            video::gl_set_swap_interval(0);
        }
        let shown = video::swap_window(window);
        if let Some(interval) = interval {
            video::gl_set_swap_interval(interval);
        }
        shown.then_some(true).ok_or_else(sdl3::error)
    }
}

impl Upload {
    /// Bring the texture up to date with `store`, except where `hidden`, and
    /// leave it attached to the framebuffer read from.
    ///
    /// # Safety
    ///
    /// The context this was made in is current.
    unsafe fn update(&mut self, gl: &Gl, store: &Store, hidden: &[Rect]) {
        let size = (store.width, store.height);
        let of = (store.instance(), store.generation());
        let whole = Rect {
            x: 0,
            y: 0,
            width: i64::from(size.0),
            height: i64::from(size.1),
        };
        // SAFETY: the caller's.
        unsafe {
            if self.texture == 0 {
                (gl.GenTextures)(1, &mut self.texture);
                (gl.BindTexture)(TEXTURE_2D, self.texture);
                (gl.TexParameteri)(TEXTURE_2D, TEXTURE_MIN_FILTER, NEAREST);
                (gl.TexParameteri)(TEXTURE_2D, TEXTURE_MAG_FILTER, NEAREST);
            }
            let kept = self.size == size && self.of.0 == of.0;
            if self.size != size {
                (gl.TexImage2D)(
                    TEXTURE_2D,
                    0,
                    RGBA8,
                    size.0 as i32,
                    size.1 as i32,
                    0,
                    BGRA,
                    UNSIGNED_BYTE,
                    std::ptr::null(),
                );
                (gl.FramebufferTexture2D)(
                    READ_FRAMEBUFFER,
                    COLOR_ATTACHMENT0,
                    TEXTURE_2D,
                    self.texture,
                    0,
                );
            }
            let mut changed = match kept {
                true if self.of.1 == of.1 => Vec::new(),
                true => store
                    .damage_regions_since(self.of.1)
                    .unwrap_or_else(|| vec![whole]),
                false => vec![whole],
            };
            changed.push(std::mem::take(&mut self.stale));
            (gl.PixelStorei)(UNPACK_ROW_LENGTH, size.0 as i32);
            for region in changed.iter().map(|region| region.intersection(&whole)) {
                for rect in hidden {
                    self.stale = self.stale.union(&region.intersection(rect));
                }
                for piece in region.subtract(hidden) {
                    let at = (piece.y * whole.width + piece.x) as usize * 4;
                    (gl.TexSubImage2D)(
                        TEXTURE_2D,
                        0,
                        piece.x as i32,
                        piece.y as i32,
                        piece.width as i32,
                        piece.height as i32,
                        BGRA,
                        UNSIGNED_BYTE,
                        store.pixels[at..].as_ptr().cast(),
                    );
                }
            }
        }
        self.size = size;
        self.of = of;
    }
}

/// Draw `size` pixels of the framebuffer read from over `to`'s left, bottom,
/// right and top in the window.
///
/// # Safety
///
/// A context of this module's is current.
unsafe fn blit_from_bound(gl: &Gl, (width, height): (i32, i32), to: (i32, i32, i32, i32)) {
    // SAFETY: the caller's.
    unsafe {
        (gl.BlitFramebuffer)(
            0,
            0,
            width,
            height,
            to.0,
            to.1,
            to.2,
            to.3,
            COLOR_BUFFER_BIT,
            NEAREST as u32,
        )
    };
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What each window was last given to show: B, G, R, A, top row first.
    static SHOWN: Mutex<Vec<(usize, i32, Vec<u8>)>> = Mutex::new(Vec::new());

    pub(super) fn capture(gl: &Gl, window: sdl3::Window, (width, height): (i32, i32)) {
        let mut pixels = vec![0; (width * height * 4) as usize];
        let mut bound = 0;
        // SAFETY: a context of this module's, and a buffer of the size read.
        unsafe {
            (gl.GetIntegerv)(READ_FRAMEBUFFER_BINDING, &mut bound);
            (gl.BindFramebuffer)(READ_FRAMEBUFFER, 0);
            let room = pixels.as_mut_ptr().cast();
            (gl.ReadPixels)(0, 0, width, height, BGRA, UNSIGNED_BYTE, room);
            (gl.BindFramebuffer)(READ_FRAMEBUFFER, bound as u32);
        }
        let row = width as usize * 4;
        let pixels = pixels.rchunks_exact(row).flatten().copied().collect();
        let mut shown = lock(&SHOWN);
        shown.retain(|(at, ..)| *at != window as usize);
        shown.push((window as usize, width, pixels));
    }

    pub(crate) fn shown_pixel(window: sdl3::Window, x: usize, y: usize) -> Option<[u8; 4]> {
        let shown = lock(&SHOWN);
        let (_, width, pixels) = shown.iter().find(|(at, ..)| *at == window as usize)?;
        pixels[(y * *width as usize + x) * 4..][..4].try_into().ok()
    }
}
