//! Frames of an OpenGL view the presenter samples on the GPU, in place of a
//! read back: dma-bufs it allocates, which the view's context draws into
//! through EGL, or by way of a canvas the two share under GLX.

use std::os::fd::AsFd;
use std::sync::Arc;

use sdl3::video::egl;

use super::chrome_blit;
use crate::backing::{Canvas, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888, Dmabuf, Importer};

/// The most frames one view has: one being shown, one waiting to be, one
/// being drawn, and one to spare while the presenter lets go.
const FRAMES: usize = 4;

/// Whoever else holds `picture` may be reading it, so it is drawn into again
/// only once the pool holds the only reference.
struct Frame {
    picture: Arc<Dmabuf>,
    target: Target,
}

/// How GL reaches a picture's pixels.
enum Target {
    Image(egl::Image),
    Canvas(Canvas),
}

/// What a view's frames are made with.
enum Source {
    Unasked,
    /// The presenter's GPU, and the modifiers both it and GL can use.
    Images(Importer, Vec<u64>),
    /// The presenter's GPU, where GL imports no dma-bufs.
    Canvases(Importer),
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
        if let Source::Unavailable = self.source {
            return None;
        }
        let free = |frame: &Frame| Arc::strong_count(&frame.picture) == 1;
        let fits = |frame: &Frame| (frame.picture.width, frame.picture.height) == size;
        self.frames.retain(|frame| fits(frame) || !free(frame));
        let at = match self.frames.iter().position(|f| fits(f) && free(f)) {
            Some(at) => Ok(at),
            None if self.frames.len() >= FRAMES => return None,
            None => Frame::new(&self.source, size).map(|frame| {
                self.frames.push(frame);
                self.frames.len() - 1
            }),
        };
        let shared = at.and_then(|at| {
            let frame = &self.frames[at];
            frame
                .fill(width, height)
                .map(|()| Arc::clone(&frame.picture))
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
    /// Any other device reaches the presenter's memory over the bus, which
    /// takes a software renderer far longer than reading the frame back.
    fn ask() -> Source {
        let Some(importer) = crate::backing::importer() else {
            return Source::Unavailable;
        };
        if egl::render_node() == Some(importer.device) {
            let modifiers: Vec<u64> = egl::drawable_modifiers(DRM_FORMAT_ARGB8888)
                .into_iter()
                .filter(|&modifier| importer.formats.contains(&(DRM_FORMAT_XRGB8888, modifier)))
                .collect();
            if !modifiers.is_empty() {
                return Source::Images(importer, modifiers);
            }
        }
        match chrome_blit::driver() == Some(importer.driver) {
            true => Source::Canvases(importer),
            false => Source::Unavailable,
        }
    }
}

impl Frame {
    fn new(source: &Source, size: (u32, u32)) -> Result<Frame, String> {
        let (picture, target) = match source {
            Source::Images(importer, modifiers) => {
                // A Mac's GL view hides what is behind it whatever alpha it
                // drew, so the presenter is told there is none. GL draws to
                // formats with it.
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
                let image =
                    egl::Image::of_dmabuf(size, DRM_FORMAT_ARGB8888, picture.modifier, &planes)?;
                (picture, Target::Image(image))
            }
            Source::Canvases(importer) => {
                let (picture, canvas) = (importer.share)(size.0, size.1)?;
                (picture, Target::Canvas(canvas))
            }
            Source::Unasked | Source::Unavailable => return Err("no GPU to share with".into()),
        };
        Ok(Frame {
            picture: Arc::new(picture),
            target,
        })
    }

    fn fill(&self, width: i32, height: i32) -> Result<(), String> {
        match &self.target {
            Target::Image(image) => chrome_blit::copy_to(image, width, height)
                .then_some(())
                .ok_or_else(|| "GL cannot draw into the presenter's dma-buf".into()),
            Target::Canvas(canvas) => {
                if !chrome_blit::draw_on(canvas, width, height) {
                    return Err("GL cannot draw into the presenter's image".into());
                }
                (canvas.publish)()
            }
        }
    }
}
