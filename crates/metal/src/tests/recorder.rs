use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const LENGTH: usize = 16;

/// How long a test holds the recorder before it gives up on being released.
const PATIENCE: Duration = Duration::from_secs(5);

unsafe fn fill(blit: Id, buffer: Id, value: u8) {
    // SAFETY: the caller's blit encoder and a buffer of `LENGTH` bytes.
    unsafe {
        let (fill, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, encoder::NsRange, u8)>(
            blit,
            "fillBuffer:range:value:",
        );
        let whole = encoder::NsRange {
            location: 0,
            length: LENGTH as u64,
        };
        fill(blit, sel, buffer, whole, value);
    }
}

unsafe fn finish(command: Id) {
    // SAFETY: a command buffer of the caller's.
    unsafe {
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        assert_eq!(send_number_result(command, "status"), 4);
    }
}

unsafe fn first_byte(buffer: Id) -> u8 {
    // SAFETY: a shared buffer of the caller's.
    unsafe {
        object::body_ref::<resource::Buffer>(buffer)
            .inner
            .contents
            .read()
    }
}

#[test]
fn an_ended_encoder_has_no_say_in_the_next_one() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let (first, second) = (
            buffer_with_bytes(device, &[0; LENGTH]),
            buffer_with_bytes(device, &[0; LENGTH]),
        );
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let ended = send(command, "blitCommandEncoder");
        fill(ended, first, 1);
        send_void(ended, "endEncoding");
        let open = send(command, "blitCommandEncoder");
        fill(ended, first, 2);
        send_void(ended, "endEncoding");
        fill(open, second, 3);
        send_void(open, "endEncoding");
        finish(command);
        assert_eq!((first_byte(first), first_byte(second)), (1, 3));
    }
}

#[test]
fn calls_after_the_commit_record_nothing() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let buffer = buffer_with_bytes(device, &[0; LENGTH]);
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let open = send(command, "blitCommandEncoder");
        fill(open, buffer, 1);
        send_void(command, "commit");
        fill(open, buffer, 2);
        send_void(open, "endEncoding");
        let late = send(command, "blitCommandEncoder");
        fill(late, buffer, 3);
        send_void(late, "endEncoding");
        send_void(command, "waitUntilCompleted");
        assert_eq!(send_number_result(command, "status"), 4);
        assert_eq!(first_byte(buffer), 1);
    }
}

#[test]
fn a_pass_left_open_is_closed_by_what_follows_it() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    let fixture = SamplingDraw::new(device);
    let targets = [fixture.target(), fixture.target()];
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let command = send(fixture.queue, "commandBuffer");
        for (target, color) in targets.into_iter().zip([RED, BLUE]) {
            render_encoder(command, single_target_pass(target, LOAD_CLEAR, color));
        }
        finish(command);
        let pixels = fixture.read(send(fixture.queue, "commandBuffer"), &targets);
        assert_all(&pixels[0], RED_PIXEL, "before another pass");
        assert_all(&pixels[1], BLUE_PIXEL, "before the commit");
    }
}

#[test]
fn a_command_buffer_outlives_the_recording_it_abandons() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    static RECORDED: AtomicBool = AtomicBool::new(false);
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let buffer = buffer_with_bytes(device, &[0; LENGTH]);
        let held = objc::arc::retain_count(buffer);
        let queue = new_command_queue(device, std::ptr::null());
        let pool = objc::arc::pool_push();
        let command = send(queue, "commandBuffer");
        let blit = send(command, "blitCommandEncoder");
        fill(blit, buffer, 1);
        encoder::call_for_test(blit, || {
            std::thread::sleep(Duration::from_millis(50));
            RECORDED.store(true, Ordering::Release);
        });
        send_void(blit, "endEncoding");
        objc::arc::pool_pop(pool);
        assert!(RECORDED.load(Ordering::Acquire));
        assert_eq!(objc::arc::retain_count(buffer), held);
        assert_eq!(first_byte(buffer), 0);
    }
}

/// A presentation asked for outside a command buffer shows what the commits
/// before it drew, without keeping its caller for them.
#[test]
fn a_direct_presentation_waits_its_turn_behind_a_commit() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    if !encoder::records_on_a_thread() {
        return;
    }
    let gpu = gpu_of(device).expect("a Vulkan device");
    let (release, held) = mpsc::channel::<()>();
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let blit = send(command, "blitCommandEncoder");
        encoder::call_for_test(blit, move || {
            held.recv_timeout(PATIENCE).expect("the recorder released");
        });
        send_void(blit, "endEncoding");
        send_void(command, "commit");
        // No drawable, so its turn only releases it.
        let presented = buffer_with_bytes(device, &[0; LENGTH]);
        let before = objc::arc::retain_count(presented);
        gpu.recorder.present(presented);
        gpu.recorder.present(presented);
        assert_eq!(objc::arc::retain_count(presented), before + 2);
        release.send(()).expect("the recorder waiting");
        gpu.recorder.wait_for_commits();
        assert_eq!(objc::arc::retain_count(presented), before);
        send_void(command, "waitUntilCompleted");
    }
}

#[test]
fn a_commit_as_the_process_exits_fails_rather_than_keeps_its_waiter() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    if !encoder::records_on_a_thread() {
        return;
    }
    // SAFETY: objects this test made, sent the selectors they implement.
    unsafe {
        let queue = new_command_queue(device, std::ptr::null());
        finish(send(queue, "commandBuffer"));
        gpu_of(device).expect("a Vulkan device").recorder.close();
        let command = send(queue, "commandBuffer");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        assert_eq!(send_number_result(command, "status"), 5);
    }
}
