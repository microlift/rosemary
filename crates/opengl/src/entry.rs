//! Entry points whose arguments or effects need changing on the way to the
//! driver.

use std::ffi::{CStr, c_void};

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
        "glBindVertexArrayAPPLE" => bind_vertex_array as *const (),
        "glGenVertexArraysAPPLE" => gen_vertex_arrays as *const (),
        "glDeleteVertexArraysAPPLE" => delete_vertex_arrays as *const (),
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

const ELEMENT_ARRAY_BUFFER_BINDING: u32 = 0x8895;
const VERTEX_ARRAY_BINDING: u32 = 0x85B5;

/// Offsets below this are never a client array's address.
const LOWEST_CLIENT_POINTER: usize = 0x1_0000;

// SAFETY: each prototype is the one `<OpenGL/gl.h>` gives the name.
static DRAW_ELEMENTS: Entry<unsafe extern "C" fn(u32, i32, u32, *const c_void)> =
    unsafe { Entry::new(c"glDrawElements") };
static GET_INTEGERV: Entry<unsafe extern "C" fn(u32, *mut i32)> =
    unsafe { Entry::new(c"glGetIntegerv") };
static FLUSH: Entry<unsafe extern "C" fn()> = unsafe { Entry::new(c"glFlush") };
static FINISH: Entry<unsafe extern "C" fn()> = unsafe { Entry::new(c"glFinish") };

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
    let (mut element, mut vao) = (0, 0);
    // SAFETY: writable ints, one value each.
    unsafe {
        get(ELEMENT_ARRAY_BUFFER_BINDING, &mut element);
        get(VERTEX_ARRAY_BINDING, &mut vao);
    }
    if element == 0 && (indices as usize) < LOWEST_CLIENT_POINTER {
        eprintln!(
            "rosemary: OpenGL: glDrawElements has VAO {vao}, no element-array buffer, and \
             offset {:#x}; draw skipped",
            indices as usize
        );
        return;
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
    }
}

unsafe extern "C" fn gen_vertex_arrays(count: i32, arrays: *mut u32) {
    if let Some(entry) = vao_entry(c"glGenVertexArrays", c"glGenVertexArraysAPPLE") {
        // SAFETY: both spellings are `void (GLsizei, GLuint *)`.
        let f: unsafe extern "C" fn(i32, *mut u32) = unsafe { std::mem::transmute(entry) };
        unsafe { f(count, arrays) };
    }
}

unsafe extern "C" fn delete_vertex_arrays(count: i32, arrays: *const u32) {
    if let Some(entry) = vao_entry(c"glDeleteVertexArrays", c"glDeleteVertexArraysAPPLE") {
        // SAFETY: both spellings are `void (GLsizei, const GLuint *)`.
        let f: unsafe extern "C" fn(i32, *const u32) = unsafe { std::mem::transmute(entry) };
        unsafe { f(count, arrays) };
    }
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
