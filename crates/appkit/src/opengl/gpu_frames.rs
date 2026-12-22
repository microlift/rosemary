//! Frames of an OpenGL view the presenter samples on the GPU: dma-bufs it
//! allocates and the view's context draws into, in place of a read back.

use std::os::fd::AsFd;
use std::sync::Arc;

use sdl3::video::egl;

use crate::backing::{DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888, Dmabuf, Importer};

/// The most frames one view has: one being shown, one waiting to be, one
/// being drawn, and one to spare while the presenter lets go.
const FRAMES: usize = 4;

/// Whoever else holds `picture` may be reading it, so it is drawn into again
/// only once the pool holds the only reference.
struct Frame {
    picture: Arc<Dmabuf>,
    image: egl::Image,
}

/// What a view's frames are made with.
enum Source {
    Unasked,
    /// The presenter's GPU, and the modifiers both it and GL can use.
    Presenter(Importer, Vec<u64>),
    /// GL draws with another device, or sharing failed.
    Unavailable,
}

pub(super) struct Pool {
    source: Source,
    frames: Vec<Frame>,
}

impl Default for Pool {
    fn default() -> Pool {
        Pool {
            source: Source::Unasked,
            frames: Vec::new(),
        }
    }
}

impl Pool {
    /// The bottom left `width` by `height` pixels of the current context's
    /// default framebuffer, on the presenter's GPU. `None` when they have to
    /// be read back instead.
    pub(super) fn share(&mut self, width: i32, height: i32) -> Option<Arc<Dmabuf>> {
        let size = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
        if let Source::Unasked = self.source {
            self.source = Source::ask();
        }
        let Source::Presenter(importer, modifiers) = &self.source else {
            return None;
        };
        let free = |frame: &Frame| Arc::strong_count(&frame.picture) == 1;
        let fits = |frame: &Frame| (frame.picture.width, frame.picture.height) == size;
        self.frames.retain(|frame| fits(frame) || !free(frame));
        let at = match self.frames.iter().position(|f| fits(f) && free(f)) {
            Some(at) => Ok(at),
            None if self.frames.len() >= FRAMES => return None,
            None => Frame::new(importer, modifiers, size).map(|frame| {
                self.frames.push(frame);
                self.frames.len() - 1
            }),
        };
        let shared = at.and_then(|at| {
            let frame = &self.frames[at];
            super::chrome_blit::copy_to(&frame.image, width, height)
                .then(|| Arc::clone(&frame.picture))
                .ok_or_else(|| "GL cannot draw into the presenter's dma-buf".to_string())
        });
        match shared {
            Ok(picture) => Some(picture),
            Err(why) => {
                eprintln!("rosemary: appkit: an OpenGL view's frames will be read back: {why}");
                self.source = Source::Unavailable;
                self.frames.clear();
                None
            }
        }
    }
}

impl Source {
    fn ask() -> Source {
        // Any other device reaches the presenter's memory over the bus, which
        // takes a software renderer far longer than reading the frame back.
        let Some(importer) = egl::render_node()
            .and_then(|node| crate::backing::importer().filter(|importer| importer.device == node))
        else {
            return Source::Unavailable;
        };
        let modifiers: Vec<u64> = egl::drawable_modifiers(DRM_FORMAT_ARGB8888)
            .into_iter()
            .filter(|&modifier| importer.formats.contains(&(DRM_FORMAT_XRGB8888, modifier)))
            .collect();
        match modifiers.is_empty() {
            true => Source::Unavailable,
            false => Source::Presenter(importer, modifiers),
        }
    }
}

impl Frame {
    fn new(importer: &Importer, modifiers: &[u64], size: (u32, u32)) -> Result<Frame, String> {
        // A Mac's GL view hides what is behind it whatever alpha it drew, so
        // the presenter is told there is none. GL draws to formats with it.
        let picture = (importer.allocate)(size.0, size.1, DRM_FORMAT_XRGB8888, modifiers)?;
        let planes: Vec<egl::Plane> = picture
            .planes
            .iter()
            .map(|plane| egl::Plane {
                fd: plane.fd.as_fd(),
                offset: plane.offset,
                stride: plane.stride,
            })
            .collect();
        let image = egl::Image::of_dmabuf(size, DRM_FORMAT_ARGB8888, picture.modifier, &planes)?;
        Ok(Frame {
            picture: Arc::new(picture),
            image,
        })
    }
}
