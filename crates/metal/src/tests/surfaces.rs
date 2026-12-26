use super::*;
use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{Number, new_array, new_dictionary, new_number};
use iosurface::{
    IOSurfaceCreate, IOSurfaceGetBaseAddress, IOSurfaceGetBaseAddressOfPlane,
    IOSurfaceGetBytesPerRow, IOSurfaceGetBytesPerRowOfPlane, IOSurfaceLock, IOSurfaceUnlock,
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
    // SAFETY: as the caller promises.
    unsafe { texture_of_plane(device, surface, 0, (BGRA8, SIZE), usage) }
}

unsafe fn texture_of_plane(
    device: Id,
    surface: CFTypeRef,
    plane: u64,
    (pixel_format, size): (u64, u64),
    usage: u64,
) -> Id {
    let descriptor = object::make(
        c"MTLTextureDescriptor",
        resource::TextureDescriptor {
            texture_type: 2,
            pixel_format,
            width: size,
            height: size,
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
        make(device, sel, descriptor, surface, plane)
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

const R8: u64 = 10;
const RG8: u64 = 30;

/// Full-size luma and half-size chroma, as a video frame has.
fn new_planar_surface() -> CFTypeRef {
    let dictionary = |entries: &[(&str, CFTypeRef)]| {
        let entries: Vec<_> = entries
            .iter()
            .map(|(name, value)| (foundation::string::from_str(name) as CFTypeRef, *value))
            .collect();
        new_dictionary(
            &entries,
            Policy::from_key_callbacks(),
            Policy::from_type_callbacks(),
            false,
        )
    };
    let number = |value: u64| new_number(Number::Integer(value as i64));
    let plane = |size, element| {
        dictionary(&[
            ("IOSurfacePlaneWidth", number(size)),
            ("IOSurfacePlaneHeight", number(size)),
            ("IOSurfacePlaneBytesPerElement", number(element)),
        ])
    };
    let planes = [plane(SIZE, 1), plane(SIZE / 2, 2)];
    let options = dictionary(&[
        ("IOSurfaceWidth", number(SIZE)),
        ("IOSurfaceHeight", number(SIZE)),
        (
            "IOSurfacePlaneInfo",
            new_array(&planes, Policy::from_type_callbacks(), false),
        ),
    ]);
    // SAFETY: a dictionary of numbers and an array of dictionaries of them.
    unsafe { IOSurfaceCreate(options) }
}

/// The first `length` bytes of each of a plane's `rows` rows.
fn plane_bytes(surface: CFTypeRef, plane: usize, length: usize, rows: usize) -> Vec<u8> {
    const READ_ONLY: u32 = 1;
    let mut seen = Vec::new();
    // SAFETY: a surface this test made, locked around the accesses.
    unsafe {
        IOSurfaceLock(surface, READ_ONLY, std::ptr::null_mut());
        let row = IOSurfaceGetBytesPerRowOfPlane(surface, plane);
        let base = IOSurfaceGetBaseAddressOfPlane(surface, plane).cast::<u8>();
        for y in 0..rows {
            seen.extend_from_slice(std::slice::from_raw_parts(base.add(y * row), length));
        }
        IOSurfaceUnlock(surface, READ_ONLY, std::ptr::null_mut());
    }
    seen
}

/// Each plane has a texture of its own format and size. One plane reaching
/// the surface does not undo what was drawn into the other since.
#[test]
fn the_planes_of_a_surface_are_textures_of_their_own() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    const CLEAR: u64 = 2; // MTLLoadActionClear
    let surface = new_planar_surface();
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let target = gpu::USAGE_RENDER_TARGET;
        let luma = texture_of_plane(device, surface, 0, (R8, SIZE), target);
        let chroma = texture_of_plane(device, surface, 1, (RG8, SIZE / 2), target);
        assert!(!luma.is_null() && !chroma.is_null());
        assert_eq!(send_number_result(chroma, "iosurfacePlane"), 1);
        assert!(texture_of_plane(device, surface, 2, (R8, SIZE), target).is_null());
        let queue = new_command_queue(device, std::ptr::null());
        for level in [1.0, 0.0, 1.0] {
            let commands = [
                (luma, [level, 0.0, 0.0, 1.0]),
                (chroma, [0.0, level, 0.0, 1.0]),
            ]
            .map(|(texture, color)| {
                let command = send(queue, "commandBuffer");
                let pass = single_target_pass(texture, CLEAR, color);
                send_void(render_encoder(command, pass), "endEncoding");
                send_void(command, "commit");
                command
            });
            for command in commands {
                send_void(command, "waitUntilCompleted");
            }
            let byte = (level * 255.0) as u8;
            let size = SIZE as usize;
            assert_eq!(plane_bytes(surface, 0, size, size), vec![byte; size * size]);
            assert_eq!(
                plane_bytes(surface, 1, size, size / 2),
                [0, byte].repeat(size * size / 4)
            );
        }
    }
}
