use super::*;
use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{Number, new_dictionary, new_number};
use iosurface::{
    IOSurfaceCreate, IOSurfaceGetBaseAddress, IOSurfaceGetBytesPerRow, IOSurfaceLock,
    IOSurfaceUnlock,
};

const SIZE: u64 = 4;
const BGRA: i64 = 0x4247_5241;

fn new_surface() -> CFTypeRef {
    let key = |name: &str| foundation::string::from_str(name) as CFTypeRef;
    let entries = [
        ("IOSurfaceWidth", SIZE as i64),
        ("IOSurfaceHeight", SIZE as i64),
        ("IOSurfaceBytesPerElement", 4),
        ("IOSurfacePixelFormat", BGRA),
    ]
    .map(|(name, value)| (key(name), new_number(Number::Integer(value))));
    let options = new_dictionary(
        &entries,
        Policy::from_key_callbacks(),
        Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: a dictionary of numbers.
    unsafe { IOSurfaceCreate(options) }
}

/// Every pixel of the surface's visible rows, after `edit` had them.
fn pixels(surface: CFTypeRef, edit: impl Fn(&mut [u8])) -> Vec<u8> {
    let mut seen = Vec::new();
    // SAFETY: a surface this test made, locked around the accesses.
    unsafe {
        IOSurfaceLock(surface, 0, std::ptr::null_mut());
        let row = IOSurfaceGetBytesPerRow(surface);
        let base = IOSurfaceGetBaseAddress(surface).cast::<u8>();
        for y in 0..SIZE as usize {
            let bytes = std::slice::from_raw_parts_mut(base.add(y * row), SIZE as usize * 4);
            edit(bytes);
            seen.extend_from_slice(bytes);
        }
        IOSurfaceUnlock(surface, 0, std::ptr::null_mut());
    }
    seen
}

unsafe fn texture_of(device: Id, surface: CFTypeRef, usage: u64) -> Id {
    let descriptor = object::make(
        c"MTLTextureDescriptor",
        resource::TextureDescriptor {
            texture_type: 2,
            pixel_format: BGRA8,
            width: SIZE,
            height: SIZE,
            depth: 1,
            mipmap_level_count: 1,
            sample_count: 1,
            array_length: 1,
            storage_mode: 2,
            usage,
        },
    );
    // SAFETY: the device's registered method.
    unsafe {
        let (make, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, CFTypeRef, u64) -> Id>(
            device,
            "newTextureWithDescriptor:iosurface:plane:",
        );
        make(device, sel, descriptor, surface, 0)
    }
}

/// What a pass draws is in the surface once the pass completes, and what the
/// CPU then writes there is what another texture of the surface reads.
#[test]
fn a_surface_and_its_textures_see_each_others_writes() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    const CLEAR: u64 = 2; // MTLLoadActionClear
    let surface = new_surface();
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let drawn = texture_of(device, surface, gpu::USAGE_RENDER_TARGET);
        assert!(!drawn.is_null());
        assert_eq!(send(drawn, "iosurface") as CFTypeRef, surface);
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        // Blue, which is [255, 0, 0, 255] in BGRA.
        let pass = single_target_pass(drawn, CLEAR, [0.0, 0.0, 1.0, 1.0]);
        send_void(render_encoder(command, pass), "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        let shown = pixels(surface, |_| {});
        assert!(shown.chunks(4).all(|pixel| pixel == [255, 0, 0, 255]));

        let written = pixels(surface, |row| {
            for (at, byte) in row.iter_mut().enumerate() {
                *byte = at as u8;
            }
        });
        let read = texture_of(device, surface, gpu::USAGE_SHADER_READ);
        let readback = new_buffer(device, std::ptr::null(), written.len(), 0);
        let command = send(queue, "commandBuffer");
        let blit = send(command, "blitCommandEncoder");
        copy_texture_to_buffer(blit, read, readback, SIZE);
        send_void(blit, "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        let contents = object::body::<resource::Buffer>(readback).inner.contents;
        assert_eq!(std::slice::from_raw_parts(contents, written.len()), written);
    }
}
