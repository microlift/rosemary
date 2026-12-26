use super::*;

/// `-fillBuffer:range:value:` sets the bytes of its range and no others, and
/// a copy after it in the same encoder sees them.
#[test]
fn a_filled_range_is_what_a_later_copy_reads() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    const LENGTH: usize = 16;
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let start = [1u8; LENGTH];
        let filled = new_buffer_with_bytes(device, std::ptr::null(), start.as_ptr(), LENGTH, 0);
        let copied = new_buffer(device, std::ptr::null(), LENGTH, 0);
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let blit = send(command, "blitCommandEncoder");
        let (fill, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, encoder::NsRange, u8)>(
            blit,
            "fillBuffer:range:value:",
        );
        let range = encoder::NsRange {
            location: 4,
            length: 8,
        };
        fill(blit, sel, filled, range, 7);
        let (copy, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, u64, Id, u64, u64)>(
            blit,
            "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
        );
        copy(blit, sel, filled, 0, copied, 0, LENGTH as u64);
        send_void(blit, "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        let contents = object::body::<resource::Buffer>(copied).inner.contents;
        assert_eq!(
            std::slice::from_raw_parts(contents, LENGTH),
            [1, 1, 1, 1, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1]
        );
    }
}
