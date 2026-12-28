//! Draws a view's frames on the presenter's canvases from a context that
//! shares nothing with the guest's: the frame is its surface's, not its
//! context's.
//!
//! What a canvas is reached by is so made once, among names no guest chooses.
//! NVIDIA's driver finishes all of its work before it deletes a texture in
//! memory of another API's, which would make every frame wait for the GPU.

use libc::os::fd::OwnedFd;
use std::sync::Arc;

use super::*;
use crate::backing::Canvas;

/// A context for the frames of one surface.
pub(in crate::opengl) struct Painter {
    surface: usize,
    context: Private,
}

// SAFETY: the context is current only inside this module's calls, which the
// lock of the pool that owns this keeps to one thread at a time.
unsafe impl Send for Painter {}
// SAFETY: as above.
unsafe impl Sync for Painter {}

impl Painter {
    pub(in crate::opengl) fn new(surface: sdl3::Window) -> Result<Painter, String> {
        sdl3::video::keep_gl_context(|| {
            Ok(Painter {
                surface: surface as usize,
                context: Private::new(surface, None)?,
            })
        })
    }

    /// Run `f` with the painter's context, and put back the thread's, whose
    /// drawing so far comes first.
    fn with<T>(&self, f: impl FnOnce(&Gl, &Shared) -> Result<T, String>) -> Result<T, String> {
        sdl3::video::keep_gl_context(|| {
            self.context.make_current(self.surface as sdl3::Window)?;
            let (gl, shared) = gl()
                .and_then(|gl| Some((gl, gl.shared.as_ref()?)))
                .ok_or("this OpenGL imports no images")?;
            f(gl, shared)
        })
    }
}

/// A canvas as its painter's context knows it.
pub(in crate::opengl) struct Painted {
    painter: Arc<Painter>,
    size: (i32, i32),
    memory: u32,
    ready: u32,
    drawn: u32,
    texture: u32,
    framebuffer: u32,
}

impl Painted {
    pub(in crate::opengl) fn new(
        painter: &Arc<Painter>,
        canvas: &Canvas,
        (width, height): (u32, u32),
    ) -> Result<Painted, String> {
        let own = |fd: &OwnedFd| fd.try_clone().map_err(|error| error.to_string());
        let handles = [
            own(&canvas.memory)?,
            own(&canvas.ready)?,
            own(&canvas.drawn)?,
        ];
        let size = (width as i32, height as i32);
        painter.with(|gl, shared| {
            let (mut memory, mut semaphores) = (0, [0; 2]);
            let (mut texture, mut framebuffer) = (0, 0);
            let [memory_fd, ready_fd, drawn_fd] = handles.map(IntoRawFd::into_raw_fd);
            // SAFETY: the painter's context, and handles its driver exported,
            // which the imports take.
            let complete = unsafe {
                (shared.CreateMemoryObjectsEXT)(1, &mut memory);
                (shared.MemoryObjectParameterivEXT)(memory, DEDICATED_MEMORY_OBJECT_EXT, &1);
                (shared.ImportMemoryFdEXT)(
                    memory,
                    canvas.size,
                    HANDLE_TYPE_OPAQUE_FD_EXT,
                    memory_fd,
                );
                (shared.GenSemaphoresEXT)(2, semaphores.as_mut_ptr());
                for (name, fd) in semaphores.into_iter().zip([ready_fd, drawn_fd]) {
                    (shared.ImportSemaphoreFdEXT)(name, HANDLE_TYPE_OPAQUE_FD_EXT, fd);
                }
                (gl.GenTextures)(1, &mut texture);
                (gl.BindTexture)(TEXTURE_2D, texture);
                let format = RGBA8 as u32;
                (shared.TexStorageMem2DEXT)(TEXTURE_2D, 1, format, size.0, size.1, memory, 0);
                (gl.GenFramebuffers)(1, &mut framebuffer);
                (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, framebuffer);
                (gl.FramebufferTexture2D)(
                    DRAW_FRAMEBUFFER,
                    COLOR_ATTACHMENT0,
                    TEXTURE_2D,
                    texture,
                    0,
                );
                (gl.CheckFramebufferStatus)(DRAW_FRAMEBUFFER) == FRAMEBUFFER_COMPLETE
            };
            let [ready, drawn] = semaphores;
            let painted = Painted {
                painter: Arc::clone(painter),
                size,
                memory,
                ready,
                drawn,
                texture,
                framebuffer,
            };
            match complete {
                true => Ok(painted),
                false => Err("GL cannot draw into the presenter's image".into()),
            }
        })
    }

    /// Draw the bottom left of the surface on the canvas, top row first but
    /// with the alpha the guest drew. Not finished on return: `drawn` tells
    /// the presenter's API when to go on.
    pub(in crate::opengl) fn draw(&self) -> Result<(), String> {
        let (width, height) = self.size;
        self.painter.with(|gl, shared| {
            // SAFETY: the painter's context, whose state is this module's.
            unsafe {
                let undefined = NONE as u32;
                (shared.WaitSemaphoreEXT)(
                    self.ready,
                    0,
                    std::ptr::null(),
                    1,
                    &self.texture,
                    &undefined,
                );
                (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, self.framebuffer);
                (gl.BlitFramebuffer)(
                    0,
                    0,
                    width,
                    height,
                    0,
                    height,
                    width,
                    0,
                    COLOR_BUFFER_BIT,
                    NEAREST as u32,
                );
                (shared.SignalSemaphoreEXT)(
                    self.drawn,
                    0,
                    std::ptr::null(),
                    1,
                    &self.texture,
                    &LAYOUT_SHADER_READ_ONLY_EXT,
                );
            }
            Ok(())
        })
    }
}

impl Drop for Painted {
    fn drop(&mut self) {
        // Without the context, the names went with it.
        let _ = self.painter.with(|gl, shared| {
            // SAFETY: names of the painter's context that only this had.
            unsafe {
                (gl.DeleteFramebuffers)(1, &self.framebuffer);
                (gl.DeleteTextures)(1, &self.texture);
                (shared.DeleteSemaphoresEXT)(2, [self.ready, self.drawn].as_ptr());
                (shared.DeleteMemoryObjectsEXT)(1, &self.memory);
            }
            Ok(())
        });
    }
}
