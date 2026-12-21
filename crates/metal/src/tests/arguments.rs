use super::*;
use std::ptr::null_mut;

#[test]
fn vulkan_argument_encoder_writes_the_selected_element() {
    isolate_metal_fixture!();
    if let Some(device) = gpu_device() {
        check_arguments(device);
        check_texture_and_sampler(device);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_argument_encoder_writes_the_selected_element() {
    if !sdl3::isolated::run_here_with_env(&[("ROSEMARY_METAL_BACKEND", "native")]) {
        return;
    }
    let device = unsafe { MTLCreateSystemDefaultDevice() };
    if device.is_null() {
        eprintln!("no native Metal device");
        return;
    }
    check_arguments(device);
    check_texture_and_sampler(device);
}

fn check_arguments(device: Id) {
    let pool = objc::arc::pool_push();
    unsafe {
        let class = objc::class::ptr(objc::class::lookup(c"MTLArgumentDescriptor").unwrap()) as Id;
        let pointers = send(class, "argumentDescriptor");
        assert_eq!(
            send_number_result(pointers, "textureType"),
            MTL_TEXTURE_TYPE_2D
        );
        send_number(pointers, "setDataType:", argument::POINTER);
        send_number(pointers, "setIndex:", 2);
        send_number(pointers, "setArrayLength:", 2);
        let scalar = send(class, "argumentDescriptor");
        send_number(scalar, "setDataType:", metal_translate::MTL_DATA_TYPE_UINT);
        send_number(scalar, "setIndex:", 6);
        let array = corefoundation::collections::new_array(
            &[pointers as CFTypeRef, scalar as CFTypeRef],
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        ) as Id;
        let (create, sel) = method::<unsafe extern "C" fn(Id, Sel, Id) -> Id>(
            device,
            "newArgumentEncoderWithArguments:",
        );
        let encoder = create(device, sel, array);
        assert!(!encoder.is_null());
        objc::arc::release(array);
        objc::arc::pool_pop(pool);
        assert_eq!(send(encoder, "device"), device);
        let length = send_number_result(encoder, "encodedLength");
        let align = send_number_result(encoder, "alignment");
        assert!(align.is_power_of_two() && length.is_multiple_of(align));
        let (allocate, sel) = method::<unsafe extern "C" fn(Id, Sel, usize, u64) -> Id>(
            device,
            "newBufferWithLength:options:",
        );
        let target = allocate(device, sel, (length * 2) as usize, 0);
        let data = allocate(device, sel, 64, 0);
        assert!(!target.is_null() && !data.is_null());
        let (contents, sel) =
            method::<unsafe extern "C" fn(Id, Sel) -> *mut u8>(target, "contents");
        let bytes = contents(target, sel);
        let (bind, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, u64, u64)>(
            encoder,
            "setArgumentBuffer:startOffset:arrayElement:",
        );
        bind(encoder, sel, target, 0, 1);
        let (constant, at) = method::<unsafe extern "C" fn(Id, Sel, u64) -> *mut u32>(
            encoder,
            "constantDataAtIndex:",
        );
        assert!(constant(encoder, at, 4).is_null());
        let value = constant(encoder, at, 6);
        assert!(!value.is_null());
        value.write(42);
        let (set, range) = method::<unsafe extern "C" fn(Id, Sel, *const Id, *const u64, u64, u64)>(
            encoder,
            "setBuffers:offsets:withRange:",
        );
        set(
            encoder,
            range,
            [data, data].as_ptr(),
            [0, 16].as_ptr(),
            2,
            2,
        );
        let first = std::slice::from_raw_parts(bytes, length as usize);
        assert!(first.iter().all(|&b| b == 0));
        let second = bytes.add(length as usize);
        assert_ne!(second.cast::<u64>().read(), 0);
        assert_eq!(value.read(), 42);
        if object::is_kind(device, c"RosemaryMTLDevice") {
            assert_eq!(length, 40);
            assert_eq!(second.cast::<u64>().add(3).read(), 16);
            assert_eq!(value, second.add(32).cast());
        }
        bind(encoder, sel, target, 0, 2);
        assert!(constant(encoder, at, 6).is_null());
        bind(encoder, sel, target, 0, 0);
        assert!(!constant(encoder, at, 6).is_null());
        bind(encoder, sel, null_mut(), 0, 0);
        assert!(constant(encoder, at, 6).is_null());
        for id in [encoder, target, data] {
            objc::arc::release(id)
        }
    }
}

fn check_texture_and_sampler(device: Id) {
    let pool = objc::arc::pool_push();
    unsafe {
        let class = objc::class::ptr(objc::class::lookup(c"MTLArgumentDescriptor").unwrap()) as Id;
        let image = send(class, "argumentDescriptor");
        let state = send(class, "argumentDescriptor");
        send_number(image, "setDataType:", argument::TEXTURE);
        send_number(state, "setDataType:", argument::SAMPLER);
        send_number(state, "setIndex:", 1);
        let array = corefoundation::collections::new_array(
            &[image as CFTypeRef, state as CFTypeRef],
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        ) as Id;
        let create = |selector: &str, desc: Id| {
            let (new, sel) = method::<unsafe extern "C" fn(Id, Sel, Id) -> Id>(device, selector);
            let id = new(device, sel, desc);
            assert!(!id.is_null(), "{selector}");
            id
        };
        let encoder = create("newArgumentEncoderWithArguments:", array);
        let class = objc::class::ptr(objc::class::lookup(c"MTLTextureDescriptor").unwrap()) as Id;
        let (make, sel) = method::<unsafe extern "C" fn(Id, Sel, u64, u64, u64, bool) -> Id>(
            class,
            "texture2DDescriptorWithPixelFormat:width:height:mipmapped:",
        );
        let texture = create(
            "newTextureWithDescriptor:",
            make(class, sel, MTL_PIXEL_FORMAT_RGBA8_UNORM, 1, 1, false),
        );
        let class = objc::class::ptr(objc::class::lookup(c"MTLSamplerDescriptor").unwrap()) as Id;
        let desc = send(send(class, "alloc"), "init");
        let (enable, sel) =
            method::<unsafe extern "C" fn(Id, Sel, bool)>(desc, "setSupportArgumentBuffers:");
        enable(desc, sel, true);
        let sampler = create("newSamplerStateWithDescriptor:", desc);
        let length = send_number_result(encoder, "encodedLength") as usize;
        let (allocate, sel) = method::<unsafe extern "C" fn(Id, Sel, usize, u64) -> Id>(
            device,
            "newBufferWithLength:options:",
        );
        let target = allocate(device, sel, length, 0);
        assert!(!target.is_null());
        let (contents, sel) =
            method::<unsafe extern "C" fn(Id, Sel) -> *mut u8>(target, "contents");
        let bytes = contents(target, sel);
        let (bind, sel) =
            method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(encoder, "setArgumentBuffer:offset:");
        bind(encoder, sel, target, 0);
        for (selector, resource, index) in [
            ("setTexture:atIndex:", texture, 0),
            ("setSamplerState:atIndex:", sampler, 1),
        ] {
            let (set, sel) = method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(encoder, selector);
            let before = std::slice::from_raw_parts(bytes, length).to_vec();
            set(encoder, sel, resource, index);
            assert_ne!(
                std::slice::from_raw_parts(bytes, length),
                before,
                "{selector}"
            );
        }
        for id in [encoder, target, texture, sampler, desc, array] {
            objc::arc::release(id)
        }
        objc::arc::pool_pop(pool);
    }
}
