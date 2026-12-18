//! `ROSEMARY_RENDER_SCALE` under OpenGL. The guest, told a smaller backing
//! scale, draws that much smaller from the default framebuffer's origin; at
//! `-flushBuffer` that corner is scaled back over the window's content. With
//! `ROSEMARY_UPSCALER=sgsr-ed` the filter is SGSR1's edge-direction variant,
//! the same arithmetic the Vulkan presentation runs; otherwise, or on a
//! context older than GLSL 4.00's `textureGather`, it is a linear blit.

use std::cell::RefCell;
use std::ffi::{CStr, c_void};

use crate::opengl::chrome_blit::{content_viewport, scaled_from_origin};

const READ_FRAMEBUFFER: u32 = 0x8CA8;
const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
const DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const COLOR_ATTACHMENT0: u32 = 0x8CE0;
const COLOR_BUFFER_BIT: u32 = 0x4000;
const DRAW_BUFFER: u32 = 0x0C01;
const READ_BUFFER: u32 = 0x0C02;
const DOUBLEBUFFER: u32 = 0x0C32;
const BACK: u32 = 0x0405;
const FRONT: u32 = 0x0404;
const TEXTURE_2D: u32 = 0x0DE1;
const TEXTURE0: u32 = 0x84C0;
const ACTIVE_TEXTURE: u32 = 0x84E0;
const TEXTURE_BINDING_2D: u32 = 0x8069;
const SAMPLER_BINDING: u32 = 0x8919;
const TEXTURE_MIN_FILTER: u32 = 0x2801;
const TEXTURE_MAG_FILTER: u32 = 0x2800;
const TEXTURE_WRAP_S: u32 = 0x2802;
const TEXTURE_WRAP_T: u32 = 0x2803;
const CLAMP_TO_EDGE: i32 = 0x812F;
const LINEAR: u32 = 0x2601;
const NEAREST: u32 = 0x2600;
const RGBA8: i32 = 0x8058;
const RGBA: u32 = 0x1908;
const UNSIGNED_BYTE: u32 = 0x1401;
const VIEWPORT: u32 = 0x0BA2;
const COLOR_WRITEMASK: u32 = 0x0C23;
const CURRENT_PROGRAM: u32 = 0x8B8D;
const VERTEX_ARRAY_BINDING: u32 = 0x85B5;
const FRAGMENT_SHADER: u32 = 0x8B30;
const VERTEX_SHADER: u32 = 0x8B31;
const COMPILE_STATUS: u32 = 0x8B81;
const LINK_STATUS: u32 = 0x8B82;
const TRIANGLES: u32 = 0x0004;
const MAJOR_VERSION: u32 = 0x821B;

/// Capabilities that would change what the pass writes, off while it runs.
const DISABLED: [u32; 7] = [
    0x0C11, // SCISSOR_TEST: also clips a blit
    0x0BE2, // BLEND
    0x0B71, // DEPTH_TEST
    0x0B90, // STENCIL_TEST
    0x0B44, // CULL_FACE
    0x8C89, // RASTERIZER_DISCARD
    0x8DB9, // FRAMEBUFFER_SRGB: the frame is already encoded
];

/// SGSR's `textureGather` is GLSL 4.00.
const SGSR_GL_MAJOR: i32 = 4;

const VERTEX: &str = "#version 400 core
void main() {
    vec2 corner = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT_HEAD: &str = "#version 400 core
#define STUD_SGSR_EDGE_DIRECTION
uniform sampler2D src;
";

const SGSR: &str = include_str!("../../metal/upscale/sgsr.glsl");

const FRAGMENT_MAIN: &str = "
// The source's texel size in xy and size in zw, as the reference takes it.
uniform highp vec4 viewport_info;
// The destination's origin in xy and reciprocal size in zw.
uniform highp vec4 dest;
out vec4 frag_color;
void main() {
    highp vec2 uv = (gl_FragCoord.xy - dest.xy) * dest.zw;
    frag_color = vec4(sgsr(uv, viewport_info), 1.0);
}
";

#[allow(non_snake_case)]
struct Gl {
    GetIntegerv: unsafe extern "C" fn(u32, *mut i32),
    GetBooleanv: unsafe extern "C" fn(u32, *mut u8),
    IsEnabled: unsafe extern "C" fn(u32) -> u8,
    Enable: unsafe extern "C" fn(u32),
    Disable: unsafe extern "C" fn(u32),
    Viewport: unsafe extern "C" fn(i32, i32, i32, i32),
    ColorMask: unsafe extern "C" fn(u8, u8, u8, u8),
    DrawBuffer: unsafe extern "C" fn(u32),
    ReadBuffer: unsafe extern "C" fn(u32),
    GenTextures: unsafe extern "C" fn(i32, *mut u32),
    DeleteTextures: unsafe extern "C" fn(i32, *const u32),
    BindTexture: unsafe extern "C" fn(u32, u32),
    ActiveTexture: unsafe extern "C" fn(u32),
    BindSampler: Option<unsafe extern "C" fn(u32, u32)>,
    TexParameteri: unsafe extern "C" fn(u32, u32, i32),
    TexImage2D: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void),
    GenFramebuffers: unsafe extern "C" fn(i32, *mut u32),
    DeleteFramebuffers: unsafe extern "C" fn(i32, *const u32),
    BindFramebuffer: unsafe extern "C" fn(u32, u32),
    FramebufferTexture2D: unsafe extern "C" fn(u32, u32, u32, u32, i32),
    CheckFramebufferStatus: unsafe extern "C" fn(u32) -> u32,
    BlitFramebuffer: unsafe extern "C" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32),
    CreateShader: unsafe extern "C" fn(u32) -> u32,
    ShaderSource: unsafe extern "C" fn(u32, i32, *const *const u8, *const i32),
    CompileShader: unsafe extern "C" fn(u32),
    GetShaderiv: unsafe extern "C" fn(u32, u32, *mut i32),
    GetShaderInfoLog: unsafe extern "C" fn(u32, i32, *mut i32, *mut u8),
    DeleteShader: unsafe extern "C" fn(u32),
    CreateProgram: unsafe extern "C" fn() -> u32,
    AttachShader: unsafe extern "C" fn(u32, u32),
    LinkProgram: unsafe extern "C" fn(u32),
    GetProgramiv: unsafe extern "C" fn(u32, u32, *mut i32),
    GetUniformLocation: unsafe extern "C" fn(u32, *const u8) -> i32,
    UseProgram: unsafe extern "C" fn(u32),
    Uniform1i: unsafe extern "C" fn(i32, i32),
    Uniform4f: unsafe extern "C" fn(i32, f32, f32, f32, f32),
    GenVertexArrays: unsafe extern "C" fn(i32, *mut u32),
    BindVertexArray: unsafe extern "C" fn(u32),
    DrawArrays: unsafe extern "C" fn(u32, i32, i32),
}

impl Gl {
    fn load() -> Option<Gl> {
        fn get<T>(name: &CStr) -> Option<T> {
            let found = sdl3::video::gl_proc_address(name)?;
            assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
            // SAFETY: the caller names the prototype GL declares for it.
            Some(unsafe { std::mem::transmute_copy(&found) })
        }
        Some(Gl {
            GetIntegerv: get(c"glGetIntegerv")?,
            GetBooleanv: get(c"glGetBooleanv")?,
            IsEnabled: get(c"glIsEnabled")?,
            Enable: get(c"glEnable")?,
            Disable: get(c"glDisable")?,
            Viewport: get(c"glViewport")?,
            ColorMask: get(c"glColorMask")?,
            DrawBuffer: get(c"glDrawBuffer")?,
            ReadBuffer: get(c"glReadBuffer")?,
            GenTextures: get(c"glGenTextures")?,
            DeleteTextures: get(c"glDeleteTextures")?,
            BindTexture: get(c"glBindTexture")?,
            ActiveTexture: get(c"glActiveTexture")?,
            BindSampler: get(c"glBindSampler"),
            TexParameteri: get(c"glTexParameteri")?,
            TexImage2D: get(c"glTexImage2D")?,
            GenFramebuffers: get(c"glGenFramebuffers")?,
            DeleteFramebuffers: get(c"glDeleteFramebuffers")?,
            BindFramebuffer: get(c"glBindFramebuffer")?,
            FramebufferTexture2D: get(c"glFramebufferTexture2D")?,
            CheckFramebufferStatus: get(c"glCheckFramebufferStatus")?,
            BlitFramebuffer: get(c"glBlitFramebuffer")?,
            CreateShader: get(c"glCreateShader")?,
            ShaderSource: get(c"glShaderSource")?,
            CompileShader: get(c"glCompileShader")?,
            GetShaderiv: get(c"glGetShaderiv")?,
            GetShaderInfoLog: get(c"glGetShaderInfoLog")?,
            DeleteShader: get(c"glDeleteShader")?,
            CreateProgram: get(c"glCreateProgram")?,
            AttachShader: get(c"glAttachShader")?,
            LinkProgram: get(c"glLinkProgram")?,
            GetProgramiv: get(c"glGetProgramiv")?,
            GetUniformLocation: get(c"glGetUniformLocation")?,
            UseProgram: get(c"glUseProgram")?,
            Uniform1i: get(c"glUniform1i")?,
            Uniform4f: get(c"glUniform4f")?,
            GenVertexArrays: get(c"glGenVertexArrays")?,
            BindVertexArray: get(c"glBindVertexArray")?,
            DrawArrays: get(c"glDrawArrays")?,
        })
    }
}

fn sgsr_chosen() -> bool {
    static CHOSEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHOSEN.get_or_init(|| {
        let chosen = std::env::var("ROSEMARY_UPSCALER").ok();
        if chosen.as_deref().is_some_and(|name| name != "sgsr-ed") {
            eprintln!("rosemary: appkit: OpenGL upscales with sgsr-ed only; {chosen:?} is a linear blit here");
        }
        chosen.as_deref() == Some("sgsr-ed")
    })
}

/// SGSR's program and the vertex array it draws with; `None` when it cannot
/// build in this context, which then blits.
struct Program {
    program: u32,
    vertex_array: u32,
    viewport_info: i32,
    dest: i32,
}

/// What one context made: GL objects do not travel between contexts.
struct Cached {
    context: usize,
    program: Option<Program>,
    texture: u32,
    framebuffer: u32,
    size: (i32, i32),
}

thread_local! {
    static CACHED: RefCell<Vec<Cached>> = const { RefCell::new(Vec::new()) };
}

/// Scale the guest's smaller frame in `window`'s default framebuffer up over
/// `object`'s content. The window's context is current.
pub(crate) fn upscale(object: objc::object::Id, window: sdl3::Window) {
    let scale = crate::render_scale();
    if scale >= 1.0 {
        return;
    }
    let context = sdl3::video::gl_current_context();
    let Some((dest, _)) = (!context.is_null())
        .then(|| content_viewport(object, window))
        .flatten()
    else {
        return;
    };
    let source = scaled_from_origin(dest, scale);
    static GL: std::sync::OnceLock<Option<Gl>> = std::sync::OnceLock::new();
    let Some(gl) = GL.get_or_init(Gl::load) else {
        return;
    };
    CACHED.with_borrow_mut(|cached| {
        let index = match cached.iter().position(|c| c.context == context as usize) {
            Some(index) => index,
            None => {
                // SAFETY: the context is current on this thread.
                let program = sgsr_chosen().then(|| unsafe { build(gl) }).flatten();
                cached.push(Cached {
                    context: context as usize,
                    program,
                    texture: 0,
                    framebuffer: 0,
                    size: (0, 0),
                });
                cached.len() - 1
            }
        };
        // SAFETY: as above; every state changed is restored.
        unsafe { run(gl, &mut cached[index], source, dest) };
    });
}

unsafe fn build(gl: &Gl) -> Option<Program> {
    unsafe {
        let mut major = 0;
        (gl.GetIntegerv)(MAJOR_VERSION, &mut major);
        if major < SGSR_GL_MAJOR {
            eprintln!(
                "rosemary: appkit: OpenGL {major} has no textureGather; upscaling with a linear blit"
            );
            return None;
        }
        let fragment = [FRAGMENT_HEAD, SGSR, FRAGMENT_MAIN].concat();
        let vertex = compile(gl, VERTEX_SHADER, VERTEX)?;
        let Some(fragment) = compile(gl, FRAGMENT_SHADER, &fragment) else {
            (gl.DeleteShader)(vertex);
            return None;
        };
        let program = (gl.CreateProgram)();
        (gl.AttachShader)(program, vertex);
        (gl.AttachShader)(program, fragment);
        (gl.LinkProgram)(program);
        (gl.DeleteShader)(vertex);
        (gl.DeleteShader)(fragment);
        let mut linked = 0;
        (gl.GetProgramiv)(program, LINK_STATUS, &mut linked);
        if linked == 0 {
            eprintln!(
                "rosemary: appkit: the OpenGL SGSR program did not link; upscaling with a linear blit"
            );
            return None;
        }
        let mut vertex_array = 0;
        (gl.GenVertexArrays)(1, &mut vertex_array);
        let mut previous = 0;
        (gl.GetIntegerv)(CURRENT_PROGRAM, &mut previous);
        (gl.UseProgram)(program);
        (gl.Uniform1i)((gl.GetUniformLocation)(program, c"src".as_ptr().cast()), 0);
        (gl.UseProgram)(previous as u32);
        Some(Program {
            program,
            vertex_array,
            viewport_info: (gl.GetUniformLocation)(program, c"viewport_info".as_ptr().cast()),
            dest: (gl.GetUniformLocation)(program, c"dest".as_ptr().cast()),
        })
    }
}

unsafe fn compile(gl: &Gl, kind: u32, text: &str) -> Option<u32> {
    unsafe {
        let shader = (gl.CreateShader)(kind);
        let length = text.len() as i32;
        (gl.ShaderSource)(shader, 1, &text.as_ptr(), &length);
        (gl.CompileShader)(shader);
        let mut compiled = 0;
        (gl.GetShaderiv)(shader, COMPILE_STATUS, &mut compiled);
        if compiled != 0 {
            return Some(shader);
        }
        let mut log = [0u8; 1024];
        let mut written = 0;
        (gl.GetShaderInfoLog)(shader, log.len() as i32, &mut written, log.as_mut_ptr());
        let log = String::from_utf8_lossy(&log[..written.clamp(0, log.len() as i32) as usize]);
        eprintln!(
            "rosemary: appkit: the OpenGL SGSR shader did not compile ({log}); upscaling with a linear blit"
        );
        (gl.DeleteShader)(shader);
        None
    }
}

/// Copy `source` out of the default framebuffer, then fill `dest` from it.
unsafe fn run(
    gl: &Gl,
    cached: &mut Cached,
    source: (i32, i32, i32, i32),
    dest: (i32, i32, i32, i32),
) {
    unsafe {
        let mut draw = 0;
        let mut read = 0;
        let mut viewport = [0; 4];
        let mut mask = [0u8; 4];
        (gl.GetIntegerv)(DRAW_FRAMEBUFFER_BINDING, &mut draw);
        (gl.GetIntegerv)(READ_FRAMEBUFFER_BINDING, &mut read);
        (gl.GetIntegerv)(VIEWPORT, viewport.as_mut_ptr());
        (gl.GetBooleanv)(COLOR_WRITEMASK, mask.as_mut_ptr());
        let enabled = DISABLED.map(|cap| (gl.IsEnabled)(cap) != 0);
        for cap in DISABLED {
            (gl.Disable)(cap);
        }
        (gl.ColorMask)(1, 1, 1, 1);

        // The default framebuffer's buffers, read back as they are put back.
        (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, 0);
        (gl.BindFramebuffer)(READ_FRAMEBUFFER, 0);
        let mut draw_buffer = 0;
        let mut read_buffer = 0;
        let mut double = 0;
        (gl.GetIntegerv)(DRAW_BUFFER, &mut draw_buffer);
        (gl.GetIntegerv)(READ_BUFFER, &mut read_buffer);
        (gl.GetIntegerv)(DOUBLEBUFFER, &mut double);
        let back = if double != 0 { BACK } else { FRONT };
        (gl.DrawBuffer)(back);
        (gl.ReadBuffer)(back);

        if ensure_target(gl, cached, (source.2, source.3)) {
            (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, cached.framebuffer);
            (gl.BlitFramebuffer)(
                source.0,
                source.1,
                source.0 + source.2,
                source.1 + source.3,
                0,
                0,
                source.2,
                source.3,
                COLOR_BUFFER_BIT,
                NEAREST,
            );
            (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, 0);
            match &cached.program {
                Some(program) => draw_sgsr(gl, program, cached.texture, (source.2, source.3), dest),
                None => {
                    (gl.BindFramebuffer)(READ_FRAMEBUFFER, cached.framebuffer);
                    (gl.BlitFramebuffer)(
                        0,
                        0,
                        source.2,
                        source.3,
                        dest.0,
                        dest.1,
                        dest.0 + dest.2,
                        dest.1 + dest.3,
                        COLOR_BUFFER_BIT,
                        LINEAR,
                    );
                    (gl.BindFramebuffer)(READ_FRAMEBUFFER, 0);
                }
            }
        }

        (gl.DrawBuffer)(draw_buffer as u32);
        (gl.ReadBuffer)(read_buffer as u32);
        (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, draw as u32);
        (gl.BindFramebuffer)(READ_FRAMEBUFFER, read as u32);
        (gl.Viewport)(viewport[0], viewport[1], viewport[2], viewport[3]);
        (gl.ColorMask)(mask[0], mask[1], mask[2], mask[3]);
        for (cap, on) in DISABLED.into_iter().zip(enabled) {
            if on {
                (gl.Enable)(cap);
            }
        }
    }
}

/// The texture the guest's frame is copied into, at `size`.
unsafe fn ensure_target(gl: &Gl, cached: &mut Cached, size: (i32, i32)) -> bool {
    if cached.framebuffer != 0 && cached.size == size {
        return true;
    }
    unsafe {
        if cached.framebuffer != 0 {
            (gl.DeleteFramebuffers)(1, &cached.framebuffer);
            (gl.DeleteTextures)(1, &cached.texture);
            cached.framebuffer = 0;
        }
        let mut active = 0;
        let mut bound = 0;
        (gl.GetIntegerv)(ACTIVE_TEXTURE, &mut active);
        (gl.ActiveTexture)(TEXTURE0);
        (gl.GetIntegerv)(TEXTURE_BINDING_2D, &mut bound);
        (gl.GenTextures)(1, &mut cached.texture);
        (gl.BindTexture)(TEXTURE_2D, cached.texture);
        (gl.TexImage2D)(
            TEXTURE_2D,
            0,
            RGBA8,
            size.0,
            size.1,
            0,
            RGBA,
            UNSIGNED_BYTE,
            std::ptr::null(),
        );
        // SGSR's base sample is bilinear, as the reference's sampler is.
        (gl.TexParameteri)(TEXTURE_2D, TEXTURE_MIN_FILTER, LINEAR as i32);
        (gl.TexParameteri)(TEXTURE_2D, TEXTURE_MAG_FILTER, LINEAR as i32);
        (gl.TexParameteri)(TEXTURE_2D, TEXTURE_WRAP_S, CLAMP_TO_EDGE);
        (gl.TexParameteri)(TEXTURE_2D, TEXTURE_WRAP_T, CLAMP_TO_EDGE);
        (gl.BindTexture)(TEXTURE_2D, bound as u32);
        (gl.ActiveTexture)(active as u32);
        (gl.GenFramebuffers)(1, &mut cached.framebuffer);
        (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, cached.framebuffer);
        (gl.FramebufferTexture2D)(
            DRAW_FRAMEBUFFER,
            COLOR_ATTACHMENT0,
            TEXTURE_2D,
            cached.texture,
            0,
        );
        let complete = (gl.CheckFramebufferStatus)(DRAW_FRAMEBUFFER) == FRAMEBUFFER_COMPLETE;
        (gl.BindFramebuffer)(DRAW_FRAMEBUFFER, 0);
        cached.size = size;
        complete
    }
}

unsafe fn draw_sgsr(
    gl: &Gl,
    program: &Program,
    texture: u32,
    size: (i32, i32),
    dest: (i32, i32, i32, i32),
) {
    unsafe {
        let mut previous_program = 0;
        let mut previous_array = 0;
        let mut active = 0;
        let mut bound = 0;
        let mut sampler = 0;
        (gl.GetIntegerv)(CURRENT_PROGRAM, &mut previous_program);
        (gl.GetIntegerv)(VERTEX_ARRAY_BINDING, &mut previous_array);
        (gl.GetIntegerv)(ACTIVE_TEXTURE, &mut active);
        (gl.ActiveTexture)(TEXTURE0);
        (gl.GetIntegerv)(TEXTURE_BINDING_2D, &mut bound);
        if let Some(bind) = gl.BindSampler {
            // A guest's sampler object would override the texture's filtering.
            (gl.GetIntegerv)(SAMPLER_BINDING, &mut sampler);
            bind(0, 0);
        }
        (gl.BindTexture)(TEXTURE_2D, texture);
        (gl.UseProgram)(program.program);
        (gl.BindVertexArray)(program.vertex_array);
        (gl.Uniform4f)(
            program.viewport_info,
            1.0 / size.0 as f32,
            1.0 / size.1 as f32,
            size.0 as f32,
            size.1 as f32,
        );
        (gl.Uniform4f)(
            program.dest,
            dest.0 as f32,
            dest.1 as f32,
            1.0 / dest.2 as f32,
            1.0 / dest.3 as f32,
        );
        (gl.Viewport)(dest.0, dest.1, dest.2, dest.3);
        (gl.DrawArrays)(TRIANGLES, 0, 3);
        (gl.BindVertexArray)(previous_array as u32);
        (gl.UseProgram)(previous_program as u32);
        (gl.BindTexture)(TEXTURE_2D, bound as u32);
        if let Some(bind) = gl.BindSampler {
            bind(0, sampler as u32);
        }
        (gl.ActiveTexture)(active as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_draws_a_scaled_corner_of_the_content() {
        assert_eq!(
            scaled_from_origin((0, 0, 1920, 1080), 0.5),
            (0, 0, 960, 540)
        );
        assert_eq!(
            scaled_from_origin((10, 20, 1000, 800), 0.67),
            (10, 20, 670, 536)
        );
        assert_eq!(
            scaled_from_origin((0, 0, 1920, 1080), 1.0),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn the_shared_sgsr_arithmetic_is_embedded() {
        assert!(SGSR.contains("vec3 sgsr(highp vec2 uv, highp vec4 viewport)"));
    }
}
