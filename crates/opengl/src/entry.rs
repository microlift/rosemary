//! Entry points whose arguments or effects need changing on the way to the
//! driver.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{CStr, c_void};
use std::sync::Mutex;

use crate::driver::Entry;

#[cfg(target_os = "macos")]
fn enable_mipmap_perf_hack() -> bool {
    #[static_init::dynamic]
    static ENABLED: bool = std::env::var("ROSEMARY_GL_MIPMAP_PERF_HACK").as_deref() == Ok("1");
    *ENABLED
}

/// This crate's own `libGL` function `name`, where it has one.
pub fn address(name: &str) -> Option<u64> {
    let f = match name {
        "glDrawElements" => draw_elements as *const (),
        "glBindBuffer" | "glBindBufferARB" => bind_buffer as *const (),
        "glDeleteBuffers" | "glDeleteBuffersARB" => delete_buffers as *const (),
        "glPopClientAttrib" => pop_client_attrib as *const (),
        "glBindVertexArray" => bind_core_vertex_array as *const (),
        "glBindVertexArrayAPPLE" => bind_vertex_array as *const (),
        "glGenVertexArrays" | "glGenVertexArraysAPPLE" => gen_vertex_arrays as *const (),
        "glDeleteVertexArrays" | "glDeleteVertexArraysAPPLE" => delete_vertex_arrays as *const (),
        "glFlush" => flush as *const (),
        "glFinish" => finish as *const (),
        "glBindTexture" => crate::surface::bind_texture as *const (),
        "glDeleteTextures" => crate::surface::delete_textures as *const (),
        "glTexImage2D" => crate::surface::tex_image_2d as *const (),
        "glCopyTexImage2D" => crate::surface::copy_tex_image_2d as *const (),
        "glTexSubImage2D" => crate::surface::tex_sub_image_2d as *const (),
        "glCopyTexSubImage2D" => crate::surface::copy_tex_sub_image_2d as *const (),
        "glBindFramebuffer" => crate::surface::bind_framebuffer as *const (),
        "glBindFramebufferEXT" => crate::surface::bind_framebuffer_ext as *const (),
        "glShaderSource" => crate::glsl::shader_source as *const (),
        // SDL's GL on a macOS host is Apple's; see [`crate::mipmap`].
        #[cfg(target_os = "macos")]
        "glGenerateMipmap" if apple_gl().is_some() && enable_mipmap_perf_hack() => {
            generate_mipmap as *const ()
        }
        _ => return crate::profile::address(name),
    };
    Some(f as usize as u64)
}

const ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const ELEMENT_ARRAY_BUFFER_BINDING: u32 = 0x8895;
const VERTEX_ARRAY_BINDING: u32 = 0x85B5;

/// Offsets below this are never a client array's address.
const LOWEST_CLIENT_POINTER: usize = 0x1_0000;

// SAFETY: each prototype is the one `<OpenGL/gl.h>` gives the name.
static DRAW_ELEMENTS: Entry<unsafe extern "C" fn(u32, i32, u32, *const c_void)> =
    unsafe { Entry::new(c"glDrawElements") };
static GET_INTEGERV: Entry<unsafe extern "C" fn(u32, *mut i32)> =
    unsafe { Entry::new(c"glGetIntegerv") };
static BIND_BUFFER: Entry<unsafe extern "C" fn(u32, u32)> = unsafe { Entry::new(c"glBindBuffer") };
static BIND_VERTEX_ARRAY: Entry<unsafe extern "C" fn(u32)> =
    unsafe { Entry::new(c"glBindVertexArray") };
static DELETE_BUFFERS: Entry<unsafe extern "C" fn(i32, *const u32)> =
    unsafe { Entry::new(c"glDeleteBuffers") };
static POP_CLIENT_ATTRIB: Entry<unsafe extern "C" fn()> =
    unsafe { Entry::new(c"glPopClientAttrib") };
static FLUSH: Entry<unsafe extern "C" fn()> = unsafe { Entry::new(c"glFlush") };
static FINISH: Entry<unsafe extern "C" fn()> = unsafe { Entry::new(c"glFinish") };

thread_local! {
    /// The [`sdl3::video::gl_current_epoch`] in which an element array buffer
    /// was last seen bound on this thread, or 0 when one may not be.
    ///
    /// Asking the driver instead makes Mesa's threaded GL finish everything
    /// queued, which once per draw leaves its thread nothing to do.
    static ELEMENTS_BOUND_IN: Cell<u64> = const { Cell::new(0) };
}

fn elements_are_bound() -> bool {
    ELEMENTS_BOUND_IN.get() == sdl3::video::gl_current_epoch()
}

fn note_elements(bound: bool) {
    ELEMENTS_BOUND_IN.set(match bound {
        true => sdl3::video::gl_current_epoch(),
        false => 0,
    });
}

unsafe extern "C" fn bind_buffer(target: u32, buffer: u32) {
    if let Some(real) = BIND_BUFFER.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(target, buffer) };
        if target == ELEMENT_ARRAY_BUFFER {
            // A name the driver refuses counts as bound, which costs only the
            // diagnostic in `draw_elements`.
            note_elements(buffer != 0);
        }
    }
}

unsafe extern "C" fn bind_core_vertex_array(array: u32) {
    if let Some(real) = BIND_VERTEX_ARRAY.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(array) };
        // The element array buffer is the vertex array's own.
        note_elements(false);
    }
}

unsafe extern "C" fn delete_buffers(count: i32, buffers: *const u32) {
    if let Some(real) = DELETE_BUFFERS.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real(count, buffers) };
        note_elements(false);
    }
}

unsafe extern "C" fn pop_client_attrib() {
    if let Some(real) = POP_CLIENT_ATTRIB.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real() };
        note_elements(false);
    }
}

/// Keep a malformed indexed draw from taking the host driver down with it.
///
/// Apple's GL treats `indices` as an offset whenever an element array buffer
/// is bound; Mesa dereferences a small offset as a client pointer when none is.
/// The diagnostic names the lost state instead of leaving a driver crash with
/// no GL error.
unsafe extern "C" fn draw_elements(mode: u32, count: i32, kind: u32, indices: *const c_void) {
    let (Some(draw), Some(get)) = (DRAW_ELEMENTS.get(), GET_INTEGERV.get()) else {
        return;
    };
    if (indices as usize) < LOWEST_CLIENT_POINTER && !elements_are_bound() {
        let mut element = 0;
        // SAFETY: a writable int.
        unsafe { get(ELEMENT_ARRAY_BUFFER_BINDING, &mut element) };
        if element == 0 {
            let mut vao = 0;
            // SAFETY: as above.
            unsafe { get(VERTEX_ARRAY_BINDING, &mut vao) };
            eprintln!(
                "rosemary: OpenGL: glDrawElements has VAO {vao}, no element-array buffer, and \
                 offset {:#x}; draw skipped",
                indices as usize
            );
            return;
        }
        note_elements(true);
    }
    // SAFETY: the guest's call, passed on.
    unsafe { draw(mode, count, kind, indices) };
}

/// The driver's spelling of a vertex array function: Apple's legacy contexts
/// have the APPLE extension, other drivers the core or ARB functions.
fn vao_entry(core: &CStr, apple: &CStr) -> Option<*mut c_void> {
    let core_supported = sdl3::video::gl_current_version().is_some()
        || sdl3::video::gl_extension_supported(c"GL_ARB_vertex_array_object");
    let name = if core_supported {
        core
    } else if sdl3::video::gl_extension_supported(c"GL_APPLE_vertex_array_object") {
        apple
    } else {
        return None;
    };
    sdl3::video::gl_proc_address(name)
}

unsafe extern "C" fn bind_vertex_array(array: u32) {
    if let Some(entry) = vao_entry(c"glBindVertexArray", c"glBindVertexArrayAPPLE") {
        // SAFETY: both spellings are `void (GLuint)`.
        let f: unsafe extern "C" fn(u32) = unsafe { std::mem::transmute(entry) };
        unsafe { f(array) };
        note_elements(false);
    }
}

/// The vertex array names guests hold, in every context.
///
/// Apple's contexts share vertex arrays with their share group (Technical Q&A
/// QA1248), so a program may delete a closed panel's array with its main
/// context current. A host driver numbers each context's from 1, where that
/// deletes the main context's own. So no name is given out twice while held.
///
/// FIXME (ACCURACY): the arrays themselves are still their context's alone:
/// one bound in another context is refused, and one deleted from another
/// lives as long as its context.
static VERTEX_ARRAYS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

unsafe extern "C" fn gen_vertex_arrays(count: i32, arrays: *mut u32) {
    let (Some(generate), Some(delete)) = (
        vao_entry(c"glGenVertexArrays", c"glGenVertexArraysAPPLE"),
        vao_entry(c"glDeleteVertexArrays", c"glDeleteVertexArraysAPPLE"),
    ) else {
        return;
    };
    // SAFETY: both spellings are `void (GLsizei, GLuint *)`.
    let generate: unsafe extern "C" fn(i32, *mut u32) = unsafe { std::mem::transmute(generate) };
    // SAFETY: both spellings are `void (GLsizei, const GLuint *)`.
    let delete: unsafe extern "C" fn(i32, *const u32) = unsafe { std::mem::transmute(delete) };
    if count <= 0 || arrays.is_null() {
        // SAFETY: nothing is written; the driver raises the guest's error.
        unsafe { generate(count.min(0), arrays) };
        return;
    }
    let mut held = VERTEX_ARRAYS.lock().unwrap_or_else(|e| e.into_inner());
    // Kept until the end, so that the driver does not offer them again.
    let mut taken = Vec::new();
    for i in 0..count as usize {
        let name = loop {
            let mut name = 0;
            // SAFETY: one name into a local.
            unsafe { generate(1, &mut name) };
            if name == 0 || held.insert(name) {
                break name;
            }
            taken.push(name);
        };
        // SAFETY: the guest's array holds `count` names.
        unsafe { *arrays.add(i) = name };
    }
    // SAFETY: names just generated in this context, which nothing uses.
    unsafe { delete(taken.len() as i32, taken.as_ptr()) };
}

unsafe extern "C" fn delete_vertex_arrays(count: i32, arrays: *const u32) {
    let Some(entry) = vao_entry(c"glDeleteVertexArrays", c"glDeleteVertexArraysAPPLE") else {
        return;
    };
    if count > 0 && !arrays.is_null() {
        // SAFETY: the guest's array holds `count` names.
        let names = unsafe { std::slice::from_raw_parts(arrays, count as usize) };
        let mut held = VERTEX_ARRAYS.lock().unwrap_or_else(|e| e.into_inner());
        for name in names {
            held.remove(name);
        }
    }
    // SAFETY: both spellings are `void (GLsizei, const GLuint *)`.
    let f: unsafe extern "C" fn(i32, *const u32) = unsafe { std::mem::transmute(entry) };
    // SAFETY: the guest's call, passed on. A name of another context's is
    // unused in this one, which GL ignores.
    unsafe { f(count, arrays) };
    note_elements(false);
}

#[cfg(target_os = "macos")]
fn apple_gl() -> Option<&'static crate::mipmap::Gl> {
    static GL: std::sync::OnceLock<Option<crate::mipmap::Gl>> = std::sync::OnceLock::new();
    GL.get_or_init(|| {
        crate::mipmap::Gl::load(|name| {
            crate::driver::address(name.to_str().ok()?).map(|address| address as usize)
        })
    })
    .as_ref()
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn generate_mipmap(target: u32) {
    if let Some(gl) = apple_gl() {
        // SAFETY: the guest's call, made with its context current.
        unsafe { gl.generate_mipmap(target) };
    }
}

/// A single-buffered Mac context presents on a flush; see
/// `appkit::opengl::present_single_buffered`.
unsafe extern "C" fn flush() {
    crate::surface::publish();
    if let Some(real) = FLUSH.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real() };
    }
    appkit::opengl::present_single_buffered();
}

unsafe extern "C" fn finish() {
    crate::surface::publish();
    if let Some(real) = FINISH.get() {
        // SAFETY: the guest's call, passed on.
        unsafe { real() };
    }
    appkit::opengl::present_single_buffered();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_element_buffer_is_forgotten_wherever_its_binding_may_change() {
        if !sdl3::isolated::run_here() {
            return;
        }
        use sdl3::video;
        if !video::gl_load_library() {
            return;
        }
        let flags = video::flags::OPENGL | video::flags::HIDDEN;
        let window = video::create_window(c"test", 1, 1, flags).expect("GL window");
        let first = video::gl_create_context(window).expect("GL context");
        let second = video::gl_create_context(window).expect("GL context");
        let Some(generate) = video::gl_proc_address(c"glGenBuffers") else {
            return;
        };
        let generate: unsafe extern "C" fn(i32, *mut u32) =
            unsafe { std::mem::transmute(generate) };
        // SAFETY: GL calls on the current context, with writable locals.
        unsafe {
            assert!(video::gl_make_current(window, first));
            let mut buffer = 0;
            generate(1, &mut buffer);
            assert!(!elements_are_bound());

            bind_buffer(ELEMENT_ARRAY_BUFFER, buffer);
            assert!(elements_are_bound());
            /// `GL_ARRAY_BUFFER`, whose binding is another.
            const ARRAY_BUFFER: u32 = 0x8892;
            bind_buffer(ARRAY_BUFFER, 0);
            assert!(elements_are_bound());

            assert!(video::gl_make_current(window, second));
            assert!(!elements_are_bound(), "another context's");
            assert!(video::gl_make_current(window, first));
            assert!(!elements_are_bound(), "another thread may have had it");

            bind_buffer(ELEMENT_ARRAY_BUFFER, buffer);
            bind_buffer(ELEMENT_ARRAY_BUFFER, 0);
            assert!(!elements_are_bound());

            bind_buffer(ELEMENT_ARRAY_BUFFER, buffer);
            bind_core_vertex_array(0);
            assert!(!elements_are_bound());

            bind_buffer(ELEMENT_ARRAY_BUFFER, buffer);
            delete_buffers(1, &buffer);
            assert!(!elements_are_bound());
        }
    }

    #[test]
    fn deleting_another_contexts_vertex_array_leaves_this_ones() {
        if !sdl3::isolated::run_here() {
            return;
        }
        use sdl3::video;
        if !video::gl_load_library() {
            return;
        }
        let flags = video::flags::OPENGL | video::flags::HIDDEN;
        let window = video::create_window(c"test", 1, 1, flags).expect("GL window");
        let main = video::gl_create_context(window).expect("GL context");
        let panel = video::gl_create_context(window).expect("GL context");
        // Core since OpenGL 3.0, which the default context may be older than.
        let Some(is_array) = video::gl_proc_address(c"glIsVertexArray") else {
            return;
        };
        let is_array: unsafe extern "C" fn(u32) -> u8 = unsafe { std::mem::transmute(is_array) };
        let (mut mains, mut panels) = (0, 0);
        unsafe {
            assert!(video::gl_make_current(window, main));
            gen_vertex_arrays(1, &mut mains);
            assert!(video::gl_make_current(window, panel));
            gen_vertex_arrays(1, &mut panels);
            assert!(video::gl_make_current(window, main));
            bind_vertex_array(mains);
            delete_vertex_arrays(1, &panels);
            assert_eq!(is_array(mains), 1);
        }
    }
}
