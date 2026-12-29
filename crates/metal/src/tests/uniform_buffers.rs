use super::*;

const SIZE: u64 = 9;

const SOURCE: &str = "struct Out { float4 position [[position]]; };
    struct Shade { uint which; float4 tints[3]; };
    vertex Out corners(constant float4 *positions [[buffer(0)]], uint vertex [[vertex_id]]) {
        Out result; result.position = positions[vertex]; return result;
    }
    fragment float4 shade(constant Shade &shade [[buffer(0)]]) {
        return shade.tints[shade.which];
    }";

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn shade_bytes(which: u32, tints: [[f32; 4]; 3]) -> Vec<u8> {
    let mut bytes = which.to_ne_bytes().to_vec();
    bytes.resize(16, 0);
    bytes.extend(tints.as_flattened().iter().flat_map(|v| v.to_ne_bytes()));
    bytes
}

/// Draws three columns, whose constants start where a uniform buffer can,
/// where it cannot, and in a `-setBytes:` copy.
fn draw_three_columns(device: Id) {
    let gpu = gpu_of(device).expect("a Vulkan device");
    let library = source_library(device, SOURCE);
    let mut error = std::ptr::null_mut();
    // SAFETY: test-owned objects and registered selectors with their declared ABI.
    unsafe {
        let function = |name| {
            new_function_with_name(
                library,
                std::ptr::null(),
                foundation::string::from_str(name),
            )
        };
        let descriptor = send(
            objc::class::ptr(objc::class::lookup(c"MTLRenderPipelineDescriptor").unwrap()) as Id,
            "new",
        );
        send_with_object(descriptor, "setVertexFunction:", function("corners"));
        send_with_object(descriptor, "setFragmentFunction:", function("shade"));
        send_number(
            element_at(send(descriptor, "colorAttachments"), 0),
            "setPixelFormat:",
            BGRA8,
        );
        let pipeline = new_render_pipeline(device, std::ptr::null(), descriptor, &mut error);
        assert!(!pipeline.is_null() && error.is_null());
        let target = resource::new_texture(
            gpu,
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
                usage: gpu::USAGE_RENDER_TARGET,
                swizzle: Default::default(),
            },
        );
        let corners = [
            -1.0f32, -1.0, 0.0, 1.0, 3.0, -1.0, 0.0, 1.0, -1.0, 3.0, 0.0, 1.0,
        ];
        let corners = corners.map(f32::to_ne_bytes);
        let positions = buffer_with_bytes(device, corners.as_flattened());
        // Sixteen bytes past a start any device takes, which Metal takes too.
        const MISPLACED: usize = 256 + 16;
        let mut constants = shade_bytes(2, [GREEN, GREEN, RED]);
        constants.resize(MISPLACED, 0);
        constants.extend(shade_bytes(1, [RED, GREEN, RED]));
        // More than the largest uniform buffer of most devices.
        constants.resize(1 << 20, 0);
        let constants = buffer_with_bytes(device, &constants);
        let readback = new_buffer(device, std::ptr::null(), (SIZE * SIZE * 4) as usize, 0);

        let pass = object::make(
            c"MTLRenderPassDescriptor",
            encoder::RenderPassDescriptor::default(),
        );
        let attachment = element_at(send(pass, "colorAttachments"), 0);
        send_with_object(attachment, "setTexture:", target);
        send_number(attachment, "setLoadAction:", 2);
        send_number(attachment, "setStoreAction:", 1);
        let queue = new_command_queue(device, std::ptr::null());
        let command = send(queue, "commandBuffer");
        let render = render_encoder(command, pass);
        set_buffer_named(render, "setVertexBuffer:offset:atIndex:", positions, 0, 0);
        for column in 0..3 {
            send_with_object(render, "setRenderPipelineState:", pipeline);
            let set = "setFragmentBuffer:offset:atIndex:";
            match column {
                0 => set_buffer_named(render, set, constants, 0, 0),
                1 => set_buffer_named(render, set, constants, MISPLACED as u64, 0),
                _ => set_bytes_named(
                    render,
                    "setFragmentBytes:length:atIndex:",
                    &shade_bytes(0, [BLUE, RED, RED]),
                    0,
                ),
            }
            let scissor = encoder::ScissorRect {
                x: column * SIZE / 3,
                y: 0,
                width: SIZE / 3,
                height: SIZE,
            };
            let (set_scissors, sel) = method::<
                unsafe extern "C" fn(Id, Sel, *const encoder::ScissorRect, u64),
            >(render, "setScissorRects:count:");
            set_scissors(render, sel, &scissor, 1);
            draw(render, 3);
        }
        send_void(render, "endEncoding");
        let blit = send(command, "blitCommandEncoder");
        copy_texture_to_buffer(blit, target, readback, SIZE);
        send_void(blit, "endEncoding");
        send_void(command, "commit");
        send_void(command, "waitUntilCompleted");
        let pixels = buffer_bytes(readback, (SIZE * SIZE * 4) as usize);
        for (at, pixel) in pixels.chunks_exact(4).enumerate() {
            let expected = match at as u64 % SIZE / 3 {
                0 => [0, 0, 255, 255],
                1 => [0, 255, 0, 255],
                _ => [255, 0, 0, 255],
            };
            assert_eq!(pixel, expected, "pixel {at}");
        }

        let state = object::body::<pipeline::RenderPipeline>(pipeline);
        let fragment = pipeline::stage_slot(metal_translate::ir::Stage::Fragment);
        assert!(gpu.limits.max_uniform_buffer_range < 1 << 20);
        assert_eq!(state.plain.slots, [(fragment, 0)]);
        for value in [
            pipeline, descriptor, target, positions, constants, readback, queue, pass,
        ] {
            objc::arc::release(value);
        }
    }
}

#[test]
fn constants_are_read_wherever_they_start() {
    isolate_metal_fixture!();
    if let Some(device) = gpu_device() {
        draw_three_columns(device);
    }
}

#[test]
fn constants_are_read_wherever_they_start_without_push_descriptors() {
    isolate_metal_fixture!();
    if let Some(device) = gpu_device_without_push_descriptors() {
        draw_three_columns(device);
    }
}

#[test]
fn a_kernel_reads_constants_wherever_they_start() {
    isolate_metal_fixture!();
    let Some(device) = gpu_device() else {
        return;
    };
    let library = source_library(
        device,
        "struct Scale { float by; uint3 pad; };
        kernel void scale(constant Scale &scale [[buffer(0)]], device float *out [[buffer(1)]]) {
            out[0] = scale.by;
        }",
    );
    let mut bytes = [0u8; 512];
    bytes[..4].copy_from_slice(&2.0f32.to_ne_bytes());
    bytes[272..276].copy_from_slice(&3.0f32.to_ne_bytes());
    let constants = buffer_with_bytes(device, &bytes);
    let mut error = std::ptr::null_mut();
    // SAFETY: test-owned objects and registered selectors with their declared ABI.
    unsafe {
        let function = new_function_with_name(
            library,
            std::ptr::null(),
            foundation::string::from_str("scale"),
        );
        let pipeline = new_compute_pipeline(device, std::ptr::null(), function, &mut error);
        assert!(!pipeline.is_null());
        let queue = new_command_queue(device, std::ptr::null());
        for (offset, expected) in [(0, 2.0f32), (272, 3.0), (0, 2.0)] {
            let out = buffer_with_bytes(device, &[0; 4]);
            let command = send(queue, "commandBuffer");
            let encoder = send(command, "computeCommandEncoder");
            send_with_object(encoder, "setComputePipelineState:", pipeline);
            set_buffer_at(encoder, constants, offset, 0);
            set_buffer_at(encoder, out, 0, 1);
            dispatch(encoder, 1);
            send_void(encoder, "endEncoding");
            send_void(command, "commit");
            send_void(command, "waitUntilCompleted");
            assert_eq!(buffer_bytes(out, 4), expected.to_ne_bytes());
        }
    }
}
