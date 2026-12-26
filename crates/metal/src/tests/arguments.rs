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

fn encode(device: Id, fields: &[(u64, u64, u64)], offset: u64) -> (Id, Id) {
    let pool = objc::arc::pool_push();
    unsafe {
        let class = objc::class::ptr(objc::class::lookup(c"MTLArgumentDescriptor").unwrap()) as Id;
        let descriptors = fields
            .iter()
            .map(|&(index, ty, count)| {
                let desc = send(class, "argumentDescriptor");
                send_number(desc, "setDataType:", ty);
                send_number(desc, "setIndex:", index);
                send_number(desc, "setArrayLength:", count);
                desc as CFTypeRef
            })
            .collect::<Vec<_>>();
        let array = corefoundation::collections::new_array(
            &descriptors,
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        ) as Id;
        let encoder = argument::new_encoder(device, std::ptr::null(), array);
        assert!(!encoder.is_null());
        objc::arc::release(array);
        objc::arc::pool_pop(pool);
        let length = send_number_result(encoder, "encodedLength");
        let target = new_buffer(device, std::ptr::null(), (offset + length) as usize, 0);
        let (bind, sel) =
            method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(encoder, "setArgumentBuffer:offset:");
        bind(encoder, sel, target, offset);
        (encoder, target)
    }
}

#[test]
fn argument_buffer_pointers_follow_reencoding_and_offsets() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else { return };
    let kernel=kernel_from_source(device,"
        struct Args { device uint* src [[id(1)]]; device uint* dst [[id(4)]]; uint bias [[id(7)]]; };
        kernel void indirect(constant Args& args [[buffer(2)]]) {
            args.dst[0] = args.src[0] + args.bias;
        }","indirect");
    let (writer, args) = encode(
        device,
        &[
            (1, argument::POINTER, 0),
            (4, argument::POINTER, 0),
            (7, metal_translate::MTL_DATA_TYPE_UINT, 0),
        ],
        256,
    );
    unsafe {
        let source = new_buffer(device, std::ptr::null(), 512, 0);
        let target = new_buffer(device, std::ptr::null(), 512, 0);
        let input = object::body_ref::<resource::Buffer>(source).inner.contents;
        input.cast::<u32>().write(10);
        input.add(256).cast::<u32>().write(30);
        let (constant, sel) = method::<unsafe extern "C" fn(Id, Sel, u64) -> *mut u32>(
            writer,
            "constantDataAtIndex:",
        );
        constant(writer, sel, 7).write(12);
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let encoder = send(command, "computeCommandEncoder");
        send_with_object(encoder, "setComputePipelineState:", kernel);
        set_buffer_at(encoder, args, 256, 2);
        for offset in [0, 256] {
            set_buffer_at(writer, source, offset, 1);
            set_buffer_at(writer, target, offset, 4);
            dispatch(encoder, 1);
        }
        objc::arc::release(source);
        send_void(encoder, "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        let output = object::body_ref::<resource::Buffer>(target).inner.contents;
        assert_eq!(output.cast::<u32>().read(), 22);
        assert_eq!(output.add(256).cast::<u32>().read(), 42);
    }
}

#[test]
fn a_function_encoder_writes_the_layout_the_function_reads() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else { return };
    let source = "
        struct Block { float4 pad; uint value; };
        struct Args { constant Block* blocks[2] [[id(2)]]; uint3 bias [[id(5)]]; device uint* dst [[id(9)]]; };
        kernel void indirect(constant Args& args [[buffer(3)]]) {
            args.dst[0] = args.blocks[1]->value + args.bias.z;
        }";
    unsafe {
        let library = source_library(device, source);
        let name = foundation::string::from_str("indirect");
        let function = new_function_with_name(library, std::ptr::null(), name);
        assert!(!function.is_null());
        assert!(argument::new_function_encoder(function, std::ptr::null(), 0).is_null());
        let writer = argument::new_function_encoder(function, std::ptr::null(), 3);
        assert_eq!(send(writer, "device"), device);
        let length = send_number_result(writer, "encodedLength") as usize;
        let args = new_buffer(device, std::ptr::null(), length, 0);
        let (bind, sel) =
            method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(writer, "setArgumentBuffer:offset:");
        bind(writer, sel, args, 0);
        let block = new_buffer(device, std::ptr::null(), 32, 0);
        let output = new_buffer(device, std::ptr::null(), 16, 0);
        let word = |buffer: Id, index: usize| {
            object::body_ref::<resource::Buffer>(buffer)
                .inner
                .contents
                .cast::<u32>()
                .add(index)
        };
        word(block, 4).write(30);
        set_buffer_at(writer, block, 0, 3);
        set_buffer_at(writer, output, 0, 9);
        let (constant, sel) = method::<unsafe extern "C" fn(Id, Sel, u64) -> *mut u32>(
            writer,
            "constantDataAtIndex:",
        );
        constant(writer, sel, 5).add(2).write(12);
        let kernel = kernel_from_source(device, source, "indirect");
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let encoder = send(command, "computeCommandEncoder");
        send_with_object(encoder, "setComputePipelineState:", kernel);
        set_buffer_at(encoder, args, 0, 3);
        dispatch(encoder, 1);
        send_void(encoder, "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        assert_eq!(word(output, 0).read(), 42);
    }
}

#[test]
fn argument_buffer_texture_array_samples_with_indirect_sampler() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else { return };
    let (writer, args) = encode(
        device,
        &[(0, argument::TEXTURE, 2), (3, argument::SAMPLER, 0)],
        0,
    );
    unsafe {
        for i in 0..2 {
            let texture = readable_texture(
                device,
                MTL_TEXTURE_TYPE_2D,
                MTL_PIXEL_FORMAT_RGBA8_UNORM,
                [1, 1, 1],
            );
            replace_region(
                texture,
                [0, 0, 1, 1],
                &[if i == 0 { 0 } else { 255 }, 0, 0, 255],
                4,
            );
            let (set, sel) =
                method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(writer, "setTexture:atIndex:");
            set(writer, sel, texture, i);
        }
        let sampler = resource::new_sampler(
            gpu_of(device).unwrap(),
            &resource::SamplerDescriptor {
                support_argument_buffers: true,
                ..Default::default()
            },
        );
        let (set, sel) =
            method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(writer, "setSamplerState:atIndex:");
        set(writer, sel, sampler, 3);
        let output = new_buffer(device, std::ptr::null(), 16, 0);
        run_source_kernel(device,"
            struct Args { array<texture2d<float>,2> tex [[id(0)]]; sampler s [[id(3)]]; };
            kernel void indirect(constant Args& args [[buffer(0)]], device uint* dst [[buffer(1)]]) {
                dst[0]=uint(args.tex[1].sample(args.s,float2(0.5),level(0.0)).x*255.0);
            }","indirect",&[args,output],1);
        assert_eq!(
            object::body_ref::<resource::Buffer>(output)
                .inner
                .contents
                .cast::<u32>()
                .read(),
            255
        );
    }
}

#[test]
fn argument_buffer_tokens_expire_with_their_resources() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else { return };
    let gpu = gpu_of(device).unwrap();
    let (writer, args) = encode(device, &[(0, argument::POINTER, 0)], 0);
    unsafe {
        let source = new_buffer(device, std::ptr::null(), 16, 0);
        set_buffer_at(writer, source, 0, 0);
        let token = object::body_ref::<resource::Buffer>(args)
            .inner
            .contents
            .cast::<u64>()
            .read();
        assert_ne!(token, 0);
        assert!(argument::resolve(token, argument::Kind::Texture, gpu).is_none());
        objc::arc::release(source);
        assert!(argument::resolve(token, argument::Kind::Buffer, gpu).is_none());
        objc::arc::release(writer);
        objc::arc::release(args);
    }
}

#[test]
fn fragment_argument_buffer_reads_the_preceding_pass() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else { return };
    let fixture = SamplingDraw::new(device);
    let pipeline = resource_draw_pipeline_from(
        device,
        "
        struct In { float4 position [[attribute(0)]]; };
        vertex float4 resource_vertex(In v [[stage_in]]) { return v.position; }
        struct Args { texture2d<float> source [[id(1)]]; };
        fragment float4 resource_fragment(constant Args& a [[buffer(2)]]) {
            return a.source.read(uint2(0));
        }",
    );
    let (writer, args) = encode(device, &[(1, argument::TEXTURE, 0)], 0);
    let source = fixture.target();
    let target = fixture.target();
    unsafe {
        let command = send(fixture.queue, "commandBuffer");
        let clear = render_encoder(command, single_target_pass(source, LOAD_CLEAR, RED));
        send_void(clear, "endEncoding");
        let (set, sel) =
            method::<unsafe extern "C" fn(Id, Sel, Id, u64)>(writer, "setTexture:atIndex:");
        set(writer, sel, source, 1);
        let pass = render_encoder(command, single_target_pass(target, LOAD_CLEAR, BLUE));
        send_with_object(pass, "setRenderPipelineState:", pipeline);
        set_buffer_named(
            pass,
            "setVertexBuffer:offset:atIndex:",
            fixture.vertices,
            0,
            0,
        );
        set_buffer_named(pass, "setFragmentBuffer:offset:atIndex:", args, 0, 2);
        draw(pass, 3);
        send_void(pass, "endEncoding");
        let pixels = fixture.read(command, &[target]);
        assert_all(&pixels[0], RED_PIXEL, "indirect fragment read");
    }
}
