//! Frames of an OpenGL view the presenter samples on the GPU, in place of a
//! read back: dma-bufs it allocates, which the view's context draws into
//! through EGL, or canvases of its driver's under GLX. Where the presenter is
//! OpenGL too, the two share the frames themselves.

use libc::os::fd::AsFd;
use std::sync::Arc;

use sdl3::video::egl;

use super::chrome_blit;
use super::chrome_blit::painter::{Painted, Painter};
use super::compositor::{FrameReader, Rendered, Sharer};
use crate::backing::{Canvas, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888, Dmabuf, Importer, Picture};

/// The most frames one view has: one being shown, one waiting to be, one
/// being drawn, and one to spare while the presenter lets go.
const FRAMES: usize = 4;

/// A picture, and how GL reaches its pixels.
///
/// Whoever else holds the picture may be reading it, so it is drawn into again
/// only once the pool holds the only reference.
enum Frame {
    Image(Arc<Dmabuf>, egl::Image),
    Canvas(Arc<Dmabuf>, Canvas, Painted),
    Rendered(Arc<Rendered>),
}

/// What a view's frames are made with.
enum Source {
    Unasked,
    /// The presenter's GPU, and the modifiers both it and GL can use.
    Images(Importer, Vec<u64>),
    /// The presenter's GPU, where GL imports no dma-bufs.
    Canvases(Importer, Arc<Painter>),
    /// The view's own context, where the window is shown with OpenGL.
    Rendered(Arc<FrameReader>),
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
    /// The bottom left `width` by `height` pixels of `surface`, which the
    /// current context draws to, on the presenter's GPU. `None` when they have
    /// to be read back instead. `sharer` is the current context, given when
    /// the window is shown with OpenGL. The pool is of one surface.
    pub(super) fn share(
        &mut self,
        surface: sdl3::Window,
        (width, height): (i32, i32),
        sharer: Option<Sharer>,
    ) -> Option<Picture> {
        let size = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
        if matches!(self.source, Source::Rendered(_)) && sharer.is_none() {
            *self = Pool::default();
        }
        if let Source::Unasked = self.source {
            self.source = match sharer {
                Some(sharer) => match FrameReader::new(sharer) {
                    Ok(reader) => Source::Rendered(Arc::new(reader)),
                    Err(why) => {
                        eprintln!("rosemary: appkit: cannot share OpenGL frames: {why}");
                        Source::Unavailable
                    }
                },
                None => Source::ask(surface),
            };
        }
        if let Source::Unavailable = self.source {
            return None;
        }
        let fits = |frame: &Frame| frame.size() == size;
        self.frames.retain(|frame| fits(frame) || !frame.is_free());
        let at = match self.frames.iter().position(|f| fits(f) && f.is_free()) {
            Some(at) => Ok(at),
            None if self.frames.len() >= FRAMES => return None,
            None => Frame::new(&self.source, size).map(|frame| {
                self.frames.push(frame);
                self.frames.len() - 1
            }),
        };
        let shared = at.and_then(|at| {
            let frame = &self.frames[at];
            frame.fill(width, height).map(|()| frame.picture())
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
    fn ask(surface: sdl3::Window) -> Source {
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
        if chrome_blit::driver() != Some(importer.driver) {
            return Source::Unavailable;
        }
        match Painter::new(surface) {
            Ok(painter) => Source::Canvases(importer, Arc::new(painter)),
            Err(why) => {
                eprintln!("rosemary: appkit: an OpenGL view's frames will be read back: {why}");
                Source::Unavailable
            }
        }
    }
}

impl Frame {
    fn new(source: &Source, size: (u32, u32)) -> Result<Frame, String> {
        Ok(match source {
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
                Frame::Image(Arc::new(picture), image)
            }
            Source::Canvases(importer, painter) => {
                let (picture, canvas) = (importer.share)(size.0, size.1)?;
                let painted = Painted::new(painter, &canvas, size)?;
                Frame::Canvas(picture, canvas, painted)
            }
            Source::Rendered(reader) => {
                Frame::Rendered(Arc::new(Rendered::new(Arc::clone(reader), size)?))
            }
            Source::Unasked | Source::Unavailable => return Err("no GPU to share with".into()),
        })
    }

    fn is_free(&self) -> bool {
        match self {
            Frame::Image(picture, _) | Frame::Canvas(picture, ..) => {
                Arc::strong_count(picture) == 1
            }
            Frame::Rendered(frame) => Arc::strong_count(frame) == 1,
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Frame::Image(picture, _) | Frame::Canvas(picture, ..) => {
                (picture.width, picture.height)
            }
            Frame::Rendered(frame) => (frame.width, frame.height),
        }
    }

    fn picture(&self) -> Picture {
        match self {
            Frame::Image(picture, _) | Frame::Canvas(picture, ..) => {
                Picture::Dmabuf(Arc::clone(picture))
            }
            Frame::Rendered(frame) => Picture::Rendered(Arc::clone(frame)),
        }
    }

    fn fill(&self, width: i32, height: i32) -> Result<(), String> {
        match self {
            Frame::Image(_, image) => chrome_blit::copy_to(image, width, height)
                .then_some(())
                .ok_or_else(|| "GL cannot draw into the presenter's dma-buf".into()),
            Frame::Canvas(_, canvas, painted) => {
                painted.draw()?;
                (canvas.publish)()
            }
            Frame::Rendered(frame) => frame
                .draw()
                .then_some(())
                .ok_or_else(|| "GL cannot draw into a renderbuffer".into()),
        }
    }
}
