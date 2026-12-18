//! Converting DMA-BUF frames to YUV on a GPU, with EGL and OpenGL ES 3. A
//! frame is imported as an EGL image, which costs no copy, and drawn into
//! planes of the picture's size: luma and interleaved chroma (NV12) in
//! 4:2:0, or three full planes in 4:4:4. The shaders do what the CPU
//! conversion does (`Picture::convert`): the BT.709 limited-range matrix
//! with the same coefficients, bilinear sampling when a frame is scaled
//! down, and chroma averaged over each 2x2 block.
//!
//! The planes are drawn into textures of the converter's own, which NVENC
//! copies from or which are read back into memory, or into the planes of a
//! buffer someone else allocated, such as a VA-API surface, imported as EGL
//! images too.
//!
//! The GPU is a CUDA device, through NVIDIA's EGL, or the device of a DRM
//! render node: EGL's device of that node (`EGL_EXT_device_drm_render_node`,
//! or `EGL_EXT_device_drm` and the node's primary node), or failing that
//! GBM's platform on the node.
//!
//! `libEGL.so.1` is loaded when first needed; OpenGL ES functions come from
//! `eglGetProcAddress`, which libglvnd and every current driver answer for
//! core functions too.
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, bail};
use meshrmm_protocol::ChromaMode;

use crate::remote::linux::dmabuf::{
    DRM_FORMAT_GR88, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_R8, DRM_FORMAT_RG88, DmaBufFormat,
    DmaBufFrame, RGB_FORMATS,
};

type EglDisplay = *mut c_void;
type EglContext = *mut c_void;
type EglImage = *mut c_void;
type EglDevice = *mut c_void;
type EglBoolean = c_uint;
type EglInt = i32;
type EglAttrib = isize;

const EGL_NONE: EglInt = 0x3038;
const EGL_EXTENSIONS: EglInt = 0x3055;
const EGL_WIDTH: EglInt = 0x3057;
const EGL_HEIGHT: EglInt = 0x3056;
const EGL_OPENGL_ES_API: c_uint = 0x30A0;
const EGL_CONTEXT_MAJOR_VERSION: EglInt = 0x3098;
const EGL_CONTEXT_MINOR_VERSION: EglInt = 0x30FB;
const EGL_PLATFORM_DEVICE_EXT: c_uint = 0x313F;
const EGL_CUDA_DEVICE_NV: EglInt = 0x323A;
const EGL_DRM_DEVICE_FILE_EXT: EglInt = 0x3233;
const EGL_DRM_RENDER_NODE_FILE_EXT: EglInt = 0x3377;
const EGL_PLATFORM_GBM_KHR: c_uint = 0x31D7;
const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: EglInt = 0x3271;
const EGL_IMAGE_PRESERVED_KHR: EglInt = 0x30D2;
/// Each plane's descriptor, offset, pitch and the modifier's two halves.
const EGL_PLANE_ATTRIBUTES: [[EglInt; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE0: c_uint = 0x84C0;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_LINEAR: c_int = 0x2601;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_R8: c_uint = 0x8229;
const GL_RG8: c_uint = 0x822B;
const GL_RGBA8: c_uint = 0x8058;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_TRIANGLES: c_uint = 0x0004;
const GL_PACK_ALIGNMENT: c_uint = 0x0D05;
const GL_READ_FRAMEBUFFER: c_uint = 0x8CA8;
const GL_RED: c_uint = 0x1903;
const GL_RG: c_uint = 0x8227;
const GL_IMPLEMENTATION_COLOR_READ_TYPE: c_uint = 0x8B9A;
const GL_IMPLEMENTATION_COLOR_READ_FORMAT: c_uint = 0x8B9B;
const GL_NO_ERROR: c_uint = 0;

/// The EGL functions used, loaded once for the life of the process.
struct Egl {
    _library: libloading::Library,
    get_error: unsafe extern "C" fn() -> EglInt,
    initialize: unsafe extern "C" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBoolean,
    query_string: unsafe extern "C" fn(EglDisplay, EglInt) -> *const c_char,
    bind_api: unsafe extern "C" fn(c_uint) -> EglBoolean,
    create_context:
        unsafe extern "C" fn(EglDisplay, *mut c_void, EglContext, *const EglInt) -> EglContext,
    destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean,
    make_current:
        unsafe extern "C" fn(EglDisplay, *mut c_void, *mut c_void, EglContext) -> EglBoolean,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    query_devices: unsafe extern "C" fn(EglInt, *mut EglDevice, *mut EglInt) -> EglBoolean,
    query_device_attrib: unsafe extern "C" fn(EglDevice, EglInt, *mut EglAttrib) -> EglBoolean,
    query_device_string: unsafe extern "C" fn(EglDevice, EglInt) -> *const c_char,
    get_platform_display: unsafe extern "C" fn(c_uint, *mut c_void, *const EglInt) -> EglDisplay,
    create_image: unsafe extern "C" fn(
        EglDisplay,
        EglContext,
        c_uint,
        *mut c_void,
        *const EglInt,
    ) -> EglImage,
    destroy_image: unsafe extern "C" fn(EglDisplay, EglImage) -> EglBoolean,
    query_dmabuf_modifiers: unsafe extern "C" fn(
        EglDisplay,
        EglInt,
        EglInt,
        *mut u64,
        *mut EglBoolean,
        *mut EglInt,
    ) -> EglBoolean,
    query_dmabuf_formats:
        unsafe extern "C" fn(EglDisplay, EglInt, *mut EglInt, *mut EglInt) -> EglBoolean,
}

// SAFETY: the function pointers are plain C functions, callable from any
// thread; EGL's own rules about current contexts are kept by the callers.
unsafe impl Send for Egl {}
unsafe impl Sync for Egl {}

fn egl() -> anyhow::Result<&'static Egl> {
    static EGL: OnceLock<Result<Egl, String>> = OnceLock::new();
    EGL.get_or_init(|| load_egl().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// The function pointer `F` at `address`, from eglGetProcAddress.
///
/// # Safety
///
/// `address` is a function whose signature `F` gives.
unsafe fn function_pointer<F: Copy>(address: *mut c_void) -> F {
    const { assert!(std::mem::size_of::<F>() == std::mem::size_of::<*mut c_void>()) };
    // SAFETY: `F` is a function pointer of the same size, as the caller
    // promises.
    unsafe { std::mem::transmute_copy(&address) }
}

fn load_egl() -> anyhow::Result<Egl> {
    // SAFETY: loading libEGL runs its initializers, which have no
    // preconditions.
    let library = unsafe { libloading::Library::new("libEGL.so.1") }
        .context("EGL (libEGL.so.1) is not installed")?;
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the symbol has the signature of the field it is stored in.
            *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                .context(concat!("libEGL has no ", $name))?
        };
    }
    let get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void =
        symbol!("eglGetProcAddress");
    macro_rules! extension {
        ($name:literal) => {{
            // SAFETY: eglGetProcAddress takes a NUL-terminated name.
            let address = unsafe { get_proc_address(concat!($name, "\0").as_ptr().cast()) };
            if address.is_null() {
                bail!(concat!("EGL has no ", $name));
            }
            // SAFETY: the address is of the extension function of that
            // name, whose signature the field it is stored in gives.
            unsafe { function_pointer(address) }
        }};
    }
    Ok(Egl {
        get_error: symbol!("eglGetError"),
        initialize: symbol!("eglInitialize"),
        query_string: symbol!("eglQueryString"),
        bind_api: symbol!("eglBindAPI"),
        create_context: symbol!("eglCreateContext"),
        destroy_context: symbol!("eglDestroyContext"),
        make_current: symbol!("eglMakeCurrent"),
        get_proc_address,
        query_devices: extension!("eglQueryDevicesEXT"),
        query_device_attrib: extension!("eglQueryDeviceAttribEXT"),
        query_device_string: extension!("eglQueryDeviceStringEXT"),
        get_platform_display: extension!("eglGetPlatformDisplayEXT"),
        create_image: extension!("eglCreateImageKHR"),
        destroy_image: extension!("eglDestroyImageKHR"),
        query_dmabuf_modifiers: extension!("eglQueryDmaBufModifiersEXT"),
        query_dmabuf_formats: extension!("eglQueryDmaBufFormatsEXT"),
        _library: library,
    })
}

/// The OpenGL ES functions used, from the context's driver.
struct Gl {
    get_error: unsafe extern "C" fn() -> c_uint,
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    active_texture: unsafe extern "C" fn(c_uint),
    tex_parameteri: unsafe extern "C" fn(c_uint, c_uint, c_int),
    tex_storage_2d: unsafe extern "C" fn(c_uint, c_int, c_uint, c_int, c_int),
    #[cfg(test)]
    blit_framebuffer: unsafe extern "C" fn(
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
    ),
    #[cfg(test)]
    tex_sub_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    image_target_texture: unsafe extern "C" fn(c_uint, EglImage),
    gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    framebuffer_texture_2d: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    draw_buffers: unsafe extern "C" fn(c_int, *const c_uint),
    viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    create_shader: unsafe extern "C" fn(c_uint) -> c_uint,
    shader_source: unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int),
    compile_shader: unsafe extern "C" fn(c_uint),
    get_shaderiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_shader_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_shader: unsafe extern "C" fn(c_uint),
    create_program: unsafe extern "C" fn() -> c_uint,
    attach_shader: unsafe extern "C" fn(c_uint, c_uint),
    link_program: unsafe extern "C" fn(c_uint),
    get_programiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_program_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_program: unsafe extern "C" fn(c_uint),
    use_program: unsafe extern "C" fn(c_uint),
    get_uniform_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int,
    uniform1i: unsafe extern "C" fn(c_int, c_int),
    uniform2f: unsafe extern "C" fn(c_int, f32, f32),
    gen_vertex_arrays: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_vertex_arrays: unsafe extern "C" fn(c_int, *const c_uint),
    bind_vertex_array: unsafe extern "C" fn(c_uint),
    draw_arrays: unsafe extern "C" fn(c_uint, c_int, c_int),
    pixel_storei: unsafe extern "C" fn(c_uint, c_int),
    read_pixels: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
    read_buffer: unsafe extern "C" fn(c_uint),
    get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    finish: unsafe extern "C" fn(),
}

impl Gl {
    fn load(egl: &Egl) -> anyhow::Result<Self> {
        macro_rules! function {
            ($name:literal) => {{
                // SAFETY: eglGetProcAddress takes a NUL-terminated name.
                let address =
                    unsafe { (egl.get_proc_address)(concat!($name, "\0").as_ptr().cast()) };
                if address.is_null() {
                    bail!(concat!("OpenGL ES has no ", $name));
                }
                // SAFETY: the address is of the OpenGL ES function of that
                // name, whose signature the field it is stored in gives.
                unsafe { function_pointer(address) }
            }};
        }
        Ok(Self {
            get_error: function!("glGetError"),
            gen_textures: function!("glGenTextures"),
            delete_textures: function!("glDeleteTextures"),
            bind_texture: function!("glBindTexture"),
            active_texture: function!("glActiveTexture"),
            tex_parameteri: function!("glTexParameteri"),
            tex_storage_2d: function!("glTexStorage2D"),
            #[cfg(test)]
            blit_framebuffer: function!("glBlitFramebuffer"),
            #[cfg(test)]
            tex_sub_image_2d: function!("glTexSubImage2D"),
            image_target_texture: function!("glEGLImageTargetTexture2DOES"),
            gen_framebuffers: function!("glGenFramebuffers"),
            delete_framebuffers: function!("glDeleteFramebuffers"),
            bind_framebuffer: function!("glBindFramebuffer"),
            framebuffer_texture_2d: function!("glFramebufferTexture2D"),
            check_framebuffer_status: function!("glCheckFramebufferStatus"),
            draw_buffers: function!("glDrawBuffers"),
            viewport: function!("glViewport"),
            create_shader: function!("glCreateShader"),
            shader_source: function!("glShaderSource"),
            compile_shader: function!("glCompileShader"),
            get_shaderiv: function!("glGetShaderiv"),
            get_shader_info_log: function!("glGetShaderInfoLog"),
            delete_shader: function!("glDeleteShader"),
            create_program: function!("glCreateProgram"),
            attach_shader: function!("glAttachShader"),
            link_program: function!("glLinkProgram"),
            get_programiv: function!("glGetProgramiv"),
            get_program_info_log: function!("glGetProgramInfoLog"),
            delete_program: function!("glDeleteProgram"),
            use_program: function!("glUseProgram"),
            get_uniform_location: function!("glGetUniformLocation"),
            uniform1i: function!("glUniform1i"),
            uniform2f: function!("glUniform2f"),
            gen_vertex_arrays: function!("glGenVertexArrays"),
            delete_vertex_arrays: function!("glDeleteVertexArrays"),
            bind_vertex_array: function!("glBindVertexArray"),
            draw_arrays: function!("glDrawArrays"),
            pixel_storei: function!("glPixelStorei"),
            read_pixels: function!("glReadPixels"),
            read_buffer: function!("glReadBuffer"),
            get_integerv: function!("glGetIntegerv"),
            finish: function!("glFinish"),
        })
    }
}

/// Which GPU to convert on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Device {
    /// The CUDA device of this ordinal, through NVIDIA's EGL.
    Cuda(i32),
    /// The GPU of this render node, such as `/dev/dri/renderD128`.
    RenderNode(PathBuf),
    /// The GPU of this render node through GBM's platform only, which
    /// [`Device::RenderNode`] falls back to: for tests of that fallback.
    #[cfg(test)]
    Gbm(PathBuf),
}

/// A program and the locations of its uniforms.
struct Program {
    id: c_uint,
    /// Source texels per picture pixel.
    scale: c_int,
    /// The source's size in texels.
    size: c_int,
    grayscale: c_int,
    /// Whether to write the chroma's two differences the other way round.
    swap: c_int,
}

/// One drawing of a picture: `program` into the first `outputs`
/// attachments of `framebuffer`, over a viewport of this size.
#[derive(Clone, Copy)]
struct Pass<'a> {
    program: &'a Program,
    framebuffer: c_uint,
    viewport: (u32, u32),
    outputs: usize,
    swap: bool,
}

/// A frame imported as a texture, kept while its buffer comes back.
struct Import {
    key: ImportKey,
    image: EglImage,
    texture: c_uint,
}

/// What identifies an imported buffer: the DMA-BUFs' inodes, unique to
/// each buffer while it lives, and how they are laid out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportKey {
    fourcc: u32,
    modifier: u64,
    width: u32,
    height: u32,
    planes: Vec<(u64, u32, u32)>,
}

/// The most buffers kept imported; a compositor's screencast cycles
/// through a few.
const MAX_IMPORTS: usize = 8;

/// The planes of a buffer someone else allocated, imported to draw into,
/// kept while the buffer is in use.
struct Destination {
    /// Which buffer: the caller's name for it, never reused.
    key: u64,
    images: Vec<EglImage>,
    textures: Vec<c_uint>,
    framebuffers: Vec<c_uint>,
    /// Each plane's size.
    sizes: Vec<(u32, u32)>,
    /// Whether the chroma plane was imported as `RG88`, by a driver that
    /// imports no `GR88`.
    swapped: bool,
}

/// The most such buffers kept imported: an encoder's pictures take turns.
const MAX_DESTINATIONS: usize = 4;

/// Textures a picture is drawn into, kept while its size stays.
pub(super) struct Targets {
    pub width: u32,
    pub height: u32,
    pub chroma: ChromaMode,
    /// Which set of textures these are: names are reused once deleted,
    /// so only this tells a new set from an old one.
    pub generation: u64,
    /// Luma, then NV12's chroma or 4:4:4's U and V.
    pub textures: Vec<c_uint>,
    framebuffers: Vec<c_uint>,
}

/// The planes of a picture drawn on the GPU, ready to copy: each texture
/// with its width in bytes and its height.
pub(super) struct Planes<'a> {
    pub targets: &'a Targets,
}

/// Imports DMA-BUF frames and converts them on one GPU.
pub(super) struct Converter {
    egl: &'static Egl,
    gl: Gl,
    display: EglDisplay,
    context: EglContext,
    formats: Vec<DmaBufFormat>,
    /// Every format the GPU imports.
    importable: Vec<u32>,
    luma: Program,
    chroma: Program,
    full: Program,
    copy: Program,
    vertex_array: c_uint,
    imports: Vec<Import>,
    targets: Option<Targets>,
    /// How many sets of targets were made.
    generations: u64,
    /// An RGBA texture and framebuffer to read frames back through.
    readback: Option<(u32, u32, c_uint, c_uint)>,
    /// Buffers drawn into, the most recently used last.
    destinations: Vec<Destination>,
    /// Pixels read back in a format other than the plane's.
    scratch: Vec<u8>,
    /// Interleaved chroma read back, before it is split.
    interleaved: Vec<u8>,
}

// SAFETY: the context is made current on the calling thread for each call
// and released after it, and the converter is used by one thread at a
// time.
unsafe impl Send for Converter {}

const VERTEX_SHADER: &str = "#version 300 es
void main() {
    // A triangle that covers the viewport.
    vec2 corner = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
";

/// What every fragment shader starts with: the source, sampled at a
/// picture position, and the matrix. `scale` is source texels per picture
/// pixel and `size` the source's size, so a picture position maps to a
/// source position as the CPU's bilinear scaling maps it, and to the
/// texel itself when nothing is scaled.
const FRAGMENT_PRELUDE: &str = "#version 300 es
precision highp float;
uniform highp sampler2D source;
uniform vec2 scale;
uniform vec2 size;
uniform int grayscale;
vec3 rgb(vec2 position) {
    return texture(source, position * scale / size).rgb;
}
// BT.709, limited range, with the CPU conversion's coefficients.
float luma(vec3 c) {
    return dot(c, vec3(47.0, 157.0, 16.0)) / 256.0 + 16.0 / 255.0;
}
vec2 chroma(vec3 c) {
    if (grayscale != 0) {
        return vec2(128.0 / 255.0);
    }
    return vec2(dot(c, vec3(-26.0, -87.0, 112.0)), dot(c, vec3(112.0, -102.0, -10.0))) / 256.0
        + 128.0 / 255.0;
}
";

const LUMA_SHADER: &str = "
layout(location = 0) out float y;
void main() {
    y = luma(rgb(gl_FragCoord.xy));
}
";

/// NV12's chroma: each pixel covers a 2x2 block of picture pixels, whose
/// colours are averaged, as the CPU averages them.
/// `swap` writes the red difference first, into a plane imported as
/// `RG88`, which names its bytes the other way round from `GR88`.
const CHROMA_SHADER: &str = "
uniform int swap;
layout(location = 0) out vec2 uv;
void main() {
    vec2 centre = gl_FragCoord.xy * 2.0;
    vec3 sum = rgb(centre + vec2(-0.5, -0.5)) + rgb(centre + vec2(0.5, -0.5))
        + rgb(centre + vec2(-0.5, 0.5)) + rgb(centre + vec2(0.5, 0.5));
    uv = chroma(sum / 4.0);
    if (swap != 0) {
        uv = uv.yx;
    }
}
";

const FULL_SHADER: &str = "
layout(location = 0) out float y;
layout(location = 1) out float u;
layout(location = 2) out float v;
void main() {
    vec3 c = rgb(gl_FragCoord.xy);
    y = luma(c);
    vec2 uv = chroma(c);
    u = uv.x;
    v = uv.y;
}
";

const COPY_SHADER: &str = "
layout(location = 0) out vec4 pixel;
void main() {
    pixel = vec4(rgb(gl_FragCoord.xy), 1.0);
}
";

impl Converter {
    /// A converter on `device`, which must offer EGL's DMA-BUF import with
    /// modifiers and OpenGL ES 3.
    pub(super) fn new(device: &Device) -> anyhow::Result<Self> {
        let egl = egl()?;
        let display = initialized_display(egl, device)?;
        let close = |error: anyhow::Error| error;
        let extensions = display_extensions(egl, display);
        for needed in [
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
            "EGL_KHR_surfaceless_context",
            "EGL_KHR_no_config_context",
        ] {
            if !extensions.split(' ').any(|extension| extension == needed) {
                return Err(close(anyhow::anyhow!("EGL on this GPU has no {needed}")));
            }
        }
        // SAFETY: EGL_OPENGL_ES_API is a valid API.
        if unsafe { (egl.bind_api)(EGL_OPENGL_ES_API) } == 0 {
            return Err(close(anyhow::anyhow!("EGL offers no OpenGL ES")));
        }
        let attributes = [
            EGL_CONTEXT_MAJOR_VERSION,
            3,
            EGL_CONTEXT_MINOR_VERSION,
            0,
            EGL_NONE,
        ];
        // SAFETY: no config is needed (EGL_KHR_no_config_context), and the
        // attribute list ends with EGL_NONE.
        let context = unsafe {
            (egl.create_context)(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        if context.is_null() {
            return Err(close(anyhow::anyhow!(
                "EGL could not create an OpenGL ES 3 context (error {:#x})",
                // SAFETY: no preconditions.
                unsafe { (egl.get_error)() }
            )));
        }
        let (formats, importable) = match query_formats(egl, display) {
            Ok(formats) => formats,
            Err(error) => {
                // SAFETY: the context belongs to the display.
                unsafe { (egl.destroy_context)(display, context) };
                return Err(close(error));
            }
        };
        let current = Current::make(egl, display, context).map_err(|error| {
            // SAFETY: as above.
            unsafe { (egl.destroy_context)(display, context) };
            close(error)
        })?;
        let built = (|| {
            let gl = Gl::load(egl)?;
            let vertex = compile(&gl, GL_VERTEX_SHADER, VERTEX_SHADER)?;
            let programs = [LUMA_SHADER, CHROMA_SHADER, FULL_SHADER, COPY_SHADER]
                .map(|shader| link(&gl, vertex, shader));
            // SAFETY: the shader is no longer needed once linked.
            unsafe { (gl.delete_shader)(vertex) };
            let [luma, chroma, full, copy] = programs;
            let mut vertex_array = 0;
            // SAFETY: the context is current.
            unsafe { (gl.gen_vertex_arrays)(1, &mut vertex_array) };
            anyhow::Ok((gl, luma?, chroma?, full?, copy?, vertex_array))
        })();
        drop(current);
        let (gl, luma, chroma, full, copy, vertex_array) = built.map_err(|error| {
            // SAFETY: the context belongs to the display.
            unsafe { (egl.destroy_context)(display, context) };
            close(error)
        })?;
        Ok(Self {
            egl,
            gl,
            display,
            context,
            formats,
            importable,
            luma,
            chroma,
            full,
            copy,
            vertex_array,
            imports: Vec::new(),
            targets: None,
            generations: 0,
            readback: None,
            destinations: Vec::new(),
            scratch: Vec::new(),
            interleaved: Vec::new(),
        })
    }

    /// The formats and modifiers this GPU imports and samples.
    pub(super) fn formats(&self) -> &[DmaBufFormat] {
        &self.formats
    }

    /// Makes the converter's context current on this thread until the
    /// guard is dropped.
    fn current(&self) -> anyhow::Result<Current> {
        Current::make(self.egl, self.display, self.context)
    }

    /// Runs `run` with the converter's context current.
    pub(super) fn with_current<T>(&self, run: impl FnOnce() -> T) -> anyhow::Result<T> {
        let _current = self.current()?;
        Ok(run())
    }

    /// Draws `frame` into planes of `width` by `height` in `chroma`, and
    /// hands them to `copy` while the context is still current. The planes
    /// are finished drawing before `copy` runs.
    pub(super) fn convert<T>(
        &mut self,
        frame: &DmaBufFrame<'_>,
        (width, height): (u32, u32),
        chroma: ChromaMode,
        grayscale: bool,
        copy: impl FnOnce(Planes<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _current = self.current()?;
        self.draw_targets(frame, (width, height), chroma, grayscale)?;
        copy(Planes {
            targets: self.targets.as_ref().expect("drawn above"),
        })
    }

    /// Converts `frame` as [`convert`](Self::convert) does and reads the
    /// planes back into `planes`, luma first, each packed row after row:
    /// what the CPU conversion would have written.
    pub(super) fn convert_to_memory(
        &mut self,
        frame: &DmaBufFrame<'_>,
        (width, height): (u32, u32),
        chroma: ChromaMode,
        grayscale: bool,
        planes: [&mut Vec<u8>; 3],
    ) -> anyhow::Result<()> {
        let _current = self.current()?;
        self.draw_targets(frame, (width, height), chroma, grayscale)?;
        let targets = self.targets.as_ref().expect("drawn above");
        let [y, u, v] = planes;
        let gl = &self.gl;
        let scratch = &mut self.scratch;
        read_plane(
            gl,
            targets.framebuffers[0],
            0,
            (width, height),
            1,
            y,
            scratch,
        )?;
        match chroma {
            ChromaMode::Yuv420 => {
                let mut interleaved = std::mem::take(&mut self.interleaved);
                let size = (width / 2, height / 2);
                let read = read_plane(
                    gl,
                    targets.framebuffers[1],
                    0,
                    size,
                    2,
                    &mut interleaved,
                    scratch,
                );
                u.clear();
                v.clear();
                for pair in interleaved.chunks_exact(2) {
                    u.push(pair[0]);
                    v.push(pair[1]);
                }
                self.interleaved = interleaved;
                read?;
            }
            ChromaMode::Yuv444 => {
                read_plane(
                    gl,
                    targets.framebuffers[0],
                    1,
                    (width, height),
                    1,
                    u,
                    scratch,
                )?;
                read_plane(
                    gl,
                    targets.framebuffers[0],
                    2,
                    (width, height),
                    1,
                    v,
                    scratch,
                )?;
            }
        }
        check_error(&self.gl, "reading the picture back")
    }

    /// Draws `frame` into the planes of a buffer someone else allocated: a
    /// 4:2:0 picture of `width` by `height`, its luma into `planes[0]`
    /// (`R8`) and its interleaved chroma into `planes[1]` (`GR88`, blue
    /// difference first). Planes larger than the picture, as an encoder's
    /// surfaces aligned to its blocks are, are filled to their edges with
    /// the picture's last column and row. `key` names the buffer, whose
    /// planes stay imported while it is drawn into again.
    pub(super) fn convert_into(
        &mut self,
        frame: &DmaBufFrame<'_>,
        (width, height): (u32, u32),
        grayscale: bool,
        key: u64,
        planes: [&DmaBufFrame<'_>; 2],
    ) -> anyhow::Result<()> {
        let _current = self.current()?;
        let source = self.import(frame)?;
        let index = self.destination(key, planes)?;
        let destination = &self.destinations[index];
        let passes = [
            Pass {
                program: &self.luma,
                framebuffer: destination.framebuffers[0],
                viewport: destination.sizes[0],
                outputs: 1,
                swap: false,
            },
            Pass {
                program: &self.chroma,
                framebuffer: destination.framebuffers[1],
                viewport: destination.sizes[1],
                outputs: 1,
                swap: destination.swapped,
            },
        ];
        self.draw(source, frame, (width, height), grayscale, &passes)
    }

    /// Imports `frame` and draws it into the converter's own planes.
    fn draw_targets(
        &mut self,
        frame: &DmaBufFrame<'_>,
        (width, height): (u32, u32),
        chroma: ChromaMode,
        grayscale: bool,
    ) -> anyhow::Result<()> {
        let source = self.import(frame)?;
        self.prepare_targets(width, height, chroma)?;
        let targets = self.targets.as_ref().expect("prepared above");
        let pass = |program, framebuffer, viewport, outputs| Pass {
            program,
            framebuffer,
            viewport,
            outputs,
            swap: false,
        };
        let passes = match chroma {
            ChromaMode::Yuv420 => vec![
                pass(&self.luma, targets.framebuffers[0], (width, height), 1),
                pass(
                    &self.chroma,
                    targets.framebuffers[1],
                    (width / 2, height / 2),
                    1,
                ),
            ],
            ChromaMode::Yuv444 => vec![pass(
                &self.full,
                targets.framebuffers[0],
                (width, height),
                3,
            )],
        };
        self.draw(source, frame, (width, height), grayscale, &passes)
    }

    /// Draws the imported `source`, which is `frame`, as a picture of
    /// `width` by `height`, in `passes`, then waits for the GPU.
    fn draw(
        &self,
        source: c_uint,
        frame: &DmaBufFrame<'_>,
        (width, height): (u32, u32),
        grayscale: bool,
        passes: &[Pass<'_>],
    ) -> anyhow::Result<()> {
        let gl = &self.gl;
        // The source's extent: the frame, or when it is only cropped to
        // even sides, as the CPU conversion does, the cropped part.
        let scaled = (width, height) != (frame.width & !1, frame.height & !1);
        let extent = if scaled {
            (frame.width, frame.height)
        } else {
            (width, height)
        };
        let scale = (
            extent.0 as f32 / width as f32,
            extent.1 as f32 / height as f32,
        );
        // SAFETY: the context is current, and every object is this
        // context's.
        unsafe {
            (gl.bind_vertex_array)(self.vertex_array);
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, source);
            for pass in passes {
                let Pass {
                    program,
                    framebuffer,
                    viewport: (width, height),
                    outputs,
                    swap,
                } = *pass;
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
                let buffers: Vec<c_uint> = (0..outputs as c_uint)
                    .map(|index| GL_COLOR_ATTACHMENT0 + index)
                    .collect();
                (gl.draw_buffers)(buffers.len() as c_int, buffers.as_ptr());
                (gl.viewport)(0, 0, width as c_int, height as c_int);
                (gl.use_program)(program.id);
                (gl.uniform2f)(program.scale, scale.0, scale.1);
                (gl.uniform2f)(program.size, frame.width as f32, frame.height as f32);
                (gl.uniform1i)(program.grayscale, c_int::from(grayscale));
                (gl.uniform1i)(program.swap, c_int::from(swap));
                (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
            }
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (gl.finish)();
        }
        check_error(gl, "converting a frame")
    }

    /// Reads `frame` back into `pixels` as RGBX rows of `width * 4` bytes.
    pub(super) fn read(
        &mut self,
        frame: &DmaBufFrame<'_>,
        pixels: &mut Vec<u8>,
    ) -> anyhow::Result<()> {
        let _current = self.current()?;
        let source = self.import(frame)?;
        let (width, height) = (frame.width, frame.height);
        if self
            .readback
            .is_none_or(|(w, h, _, _)| (w, h) != (width, height))
        {
            if let Some((_, _, texture, framebuffer)) = self.readback.take() {
                // SAFETY: the objects are this context's.
                unsafe {
                    (self.gl.delete_framebuffers)(1, &framebuffer);
                    (self.gl.delete_textures)(1, &texture);
                }
            }
            let (texture, framebuffer) = target(&self.gl, GL_RGBA8, width, height)?;
            self.readback = Some((width, height, texture, framebuffer));
        }
        let (_, _, _, framebuffer) = self.readback.expect("created above");
        let gl = &self.gl;
        pixels.resize(width as usize * height as usize * 4, 0);
        // SAFETY: the context is current, the objects are its own, and
        // `pixels` holds the whole picture at an alignment of 4.
        unsafe {
            (gl.bind_vertex_array)(self.vertex_array);
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, source);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
            let buffer = GL_COLOR_ATTACHMENT0;
            (gl.draw_buffers)(1, &buffer);
            (gl.viewport)(0, 0, width as c_int, height as c_int);
            (gl.use_program)(self.copy.id);
            (gl.uniform2f)(self.copy.scale, 1.0, 1.0);
            (gl.uniform2f)(self.copy.size, width as f32, height as f32);
            (gl.uniform1i)(self.copy.grayscale, 0);
            (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
            (gl.pixel_storei)(GL_PACK_ALIGNMENT, 4);
            (gl.read_pixels)(
                0,
                0,
                width as c_int,
                height as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels.as_mut_ptr().cast(),
            );
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        }
        check_error(gl, "reading a frame back")
    }

    /// The texture `frame` is imported as, importing it unless it already
    /// was. The context must be current.
    fn import(&mut self, frame: &DmaBufFrame<'_>) -> anyhow::Result<c_uint> {
        if frame.planes.is_empty() || frame.planes.len() > 4 {
            bail!("a DMA-BUF frame has {} planes", frame.planes.len());
        }
        let key = ImportKey {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
            width: frame.width,
            height: frame.height,
            planes: frame
                .planes
                .iter()
                .map(|plane| (inode(plane.fd.as_raw_fd()), plane.offset, plane.stride))
                .collect(),
        };
        if let Some(index) = self.imports.iter().position(|import| import.key == key) {
            // The most recently used last.
            let import = self.imports.remove(index);
            let texture = import.texture;
            self.imports.push(import);
            return Ok(texture);
        }
        if self.imports.len() >= MAX_IMPORTS {
            let oldest = self.imports.remove(0);
            self.release(oldest);
        }
        let image = self.create_image(frame)?;
        let gl = &self.gl;
        let mut texture = 0;
        // SAFETY: the context is current, and the image was just created.
        unsafe {
            (gl.gen_textures)(1, &mut texture);
            (gl.bind_texture)(GL_TEXTURE_2D, texture);
            (gl.image_target_texture)(GL_TEXTURE_2D, image);
            for (parameter, value) in [
                (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
                (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                (gl.tex_parameteri)(GL_TEXTURE_2D, parameter, value);
            }
        }
        let import = Import {
            key,
            image,
            texture,
        };
        if let Err(error) = check_error(gl, "importing a DMA-BUF") {
            self.release(import);
            return Err(error);
        }
        self.imports.push(import);
        Ok(texture)
    }

    /// The index of the destination `key` in `destinations`, importing
    /// `planes` for it unless they already are.
    fn destination(&mut self, key: u64, planes: [&DmaBufFrame<'_>; 2]) -> anyhow::Result<usize> {
        if let Some(index) = self.destinations.iter().position(|known| known.key == key) {
            let destination = self.destinations.remove(index);
            self.destinations.push(destination);
            return Ok(self.destinations.len() - 1);
        }
        if self.destinations.len() >= MAX_DESTINATIONS {
            let oldest = self.destinations.remove(0);
            self.release_destination(oldest);
        }
        let mut destination = Destination {
            key,
            images: Vec::new(),
            textures: Vec::new(),
            framebuffers: Vec::new(),
            sizes: Vec::new(),
            swapped: false,
        };
        let made = (|| {
            for (plane, fourcc) in planes.into_iter().zip([DRM_FORMAT_R8, DRM_FORMAT_GR88]) {
                if plane.fourcc != fourcc {
                    bail!(
                        "a picture's plane is format {:#x}, not {fourcc:#x}",
                        plane.fourcc
                    );
                }
                // The same bytes, their channels named the other way round.
                let mut plane = *plane;
                if fourcc == DRM_FORMAT_GR88
                    && !self.importable.contains(&DRM_FORMAT_GR88)
                    && self.importable.contains(&DRM_FORMAT_RG88)
                {
                    plane.fourcc = DRM_FORMAT_RG88;
                    destination.swapped = true;
                }
                self.renderable(plane.fourcc, plane.modifier)?;
                let image = self.create_image(&plane)?;
                destination.images.push(image);
                let gl = &self.gl;
                let mut texture = 0;
                let mut framebuffer = 0;
                // SAFETY: the context is current, and the image was just
                // created.
                unsafe {
                    (gl.gen_textures)(1, &mut texture);
                    (gl.bind_texture)(GL_TEXTURE_2D, texture);
                    (gl.image_target_texture)(GL_TEXTURE_2D, image);
                    destination.textures.push(texture);
                    (gl.gen_framebuffers)(1, &mut framebuffer);
                    (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
                    (gl.framebuffer_texture_2d)(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        texture,
                        0,
                    );
                    destination.framebuffers.push(framebuffer);
                }
                destination.sizes.push((plane.width, plane.height));
                complete(gl)?;
                check_error(gl, "importing a picture's plane")?;
            }
            anyhow::Ok(())
        })();
        if let Err(error) = made {
            self.release_destination(destination);
            return Err(error);
        }
        self.destinations.push(destination);
        Ok(self.destinations.len() - 1)
    }

    /// Fails when this GPU imports `fourcc` with `modifier` only to sample,
    /// not to draw into.
    fn renderable(&self, fourcc: u32, modifier: u64) -> anyhow::Result<()> {
        if modifier == DRM_FORMAT_MOD_INVALID {
            return Ok(());
        }
        let modifiers = query_modifiers(self.egl, self.display, fourcc);
        if modifiers.contains(&(modifier, true)) && !modifiers.contains(&(modifier, false)) {
            bail!("this GPU only samples format {fourcc:#x} with modifier {modifier:#x}");
        }
        Ok(())
    }

    fn release_destination(&self, destination: Destination) {
        // SAFETY: the objects are this converter's, and the context is
        // current.
        unsafe {
            (self.gl.delete_framebuffers)(
                destination.framebuffers.len() as c_int,
                destination.framebuffers.as_ptr(),
            );
            (self.gl.delete_textures)(
                destination.textures.len() as c_int,
                destination.textures.as_ptr(),
            );
            for image in destination.images {
                (self.egl.destroy_image)(self.display, image);
            }
        }
    }

    /// Stops drawing into the buffer `key` names, which is going away.
    pub(super) fn forget(&mut self, key: u64) {
        if let Some(index) = self.destinations.iter().position(|known| known.key == key)
            && let Ok(_current) = self.current()
        {
            let destination = self.destinations.remove(index);
            self.release_destination(destination);
        }
    }

    /// `frame` as an EGL image.
    fn create_image(&self, frame: &DmaBufFrame<'_>) -> anyhow::Result<EglImage> {
        let mut attributes = vec![
            EGL_WIDTH,
            frame.width as EglInt,
            EGL_HEIGHT,
            frame.height as EglInt,
            EGL_LINUX_DRM_FOURCC_EXT,
            frame.fourcc as EglInt,
            EGL_IMAGE_PRESERVED_KHR,
            1,
        ];
        for (plane, names) in frame.planes.iter().zip(EGL_PLANE_ATTRIBUTES) {
            attributes.extend([
                names[0],
                plane.fd.as_raw_fd(),
                names[1],
                plane.offset as EglInt,
                names[2],
                plane.stride as EglInt,
            ]);
            if frame.modifier != DRM_FORMAT_MOD_INVALID {
                attributes.extend([
                    names[3],
                    (frame.modifier & 0xffff_ffff) as u32 as EglInt,
                    names[4],
                    (frame.modifier >> 32) as u32 as EglInt,
                ]);
            }
        }
        attributes.push(EGL_NONE);
        // SAFETY: the attribute list ends with EGL_NONE and names open
        // descriptors; EGL takes its own references to the buffers.
        let image = unsafe {
            (self.egl.create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        if image.is_null() {
            bail!(
                "EGL could not import a {}x{} DMA-BUF of format {:#x} and modifier {:#x} (error {:#x})",
                frame.width,
                frame.height,
                frame.fourcc,
                frame.modifier,
                // SAFETY: no preconditions.
                unsafe { (self.egl.get_error)() }
            );
        }
        Ok(image)
    }

    /// The modifiers this GPU draws `fourcc` buffers in.
    #[cfg(test)]
    pub(super) fn renderable_modifiers(&self, fourcc: u32) -> Vec<u64> {
        query_modifiers(self.egl, self.display, fourcc)
            .into_iter()
            .filter(|&(_, external)| !external)
            .map(|(modifier, _)| modifier)
            .collect()
    }

    /// Fills `frame`'s buffer with `rgba`, rows of red, green, blue and
    /// alpha, by drawing it on the GPU: tests fill buffers whose layout
    /// only the GPU knows this way. NVIDIA takes no pixels into a DMA-BUF
    /// texture, so they go into a texture of their own and are blitted.
    #[cfg(test)]
    pub(super) fn fill(&mut self, frame: &DmaBufFrame<'_>, rgba: &[u8]) -> anyhow::Result<()> {
        const GL_READ_FRAMEBUFFER: c_uint = 0x8CA8;
        const GL_DRAW_FRAMEBUFFER: c_uint = 0x8CA9;
        const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
        const GL_NEAREST: c_uint = 0x2600;
        let _current = self.current()?;
        let image = self.create_image(frame)?;
        let gl = &self.gl;
        let (width, height) = (frame.width as c_int, frame.height as c_int);
        let (source, read) = target(gl, GL_RGBA8, frame.width, frame.height)?;
        let mut texture = 0;
        let mut draw = 0;
        // SAFETY: the context is current, the image and the source were
        // just made, and `rgba` holds the whole picture.
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, source);
            (gl.tex_sub_image_2d)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                width,
                height,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                rgba.as_ptr().cast(),
            );
            (gl.gen_textures)(1, &mut texture);
            (gl.bind_texture)(GL_TEXTURE_2D, texture);
            (gl.image_target_texture)(GL_TEXTURE_2D, image);
            (gl.gen_framebuffers)(1, &mut draw);
            (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, draw);
            (gl.framebuffer_texture_2d)(
                GL_DRAW_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                texture,
                0,
            );
            (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, read);
            (gl.blit_framebuffer)(
                0,
                0,
                width,
                height,
                0,
                0,
                width,
                height,
                GL_COLOR_BUFFER_BIT,
                GL_NEAREST,
            );
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (gl.finish)();
        }
        let filled = check_error(gl, "filling a buffer");
        // SAFETY: made above; nothing uses them any more.
        unsafe {
            (gl.delete_framebuffers)(1, &draw);
            (gl.delete_framebuffers)(1, &read);
            (gl.delete_textures)(1, &texture);
            (gl.delete_textures)(1, &source);
            (self.egl.destroy_image)(self.display, image);
        }
        filled
    }

    fn release(&self, import: Import) {
        // SAFETY: the texture and image are this converter's, and the
        // context is current.
        unsafe {
            (self.gl.delete_textures)(1, &import.texture);
            (self.egl.destroy_image)(self.display, import.image);
        }
    }

    /// Makes the textures a picture of `width` by `height` in `chroma` is
    /// drawn into, unless they are already that size.
    fn prepare_targets(
        &mut self,
        width: u32,
        height: u32,
        chroma: ChromaMode,
    ) -> anyhow::Result<()> {
        if self.targets.as_ref().is_some_and(|targets| {
            (targets.width, targets.height, targets.chroma) == (width, height, chroma)
        }) {
            return Ok(());
        }
        if let Some(targets) = self.targets.take() {
            self.delete_targets(targets);
        }
        self.generations += 1;
        let gl = &self.gl;
        let mut targets = Targets {
            width,
            height,
            chroma,
            generation: self.generations,
            textures: Vec::new(),
            framebuffers: Vec::new(),
        };
        let made = (|| {
            match chroma {
                ChromaMode::Yuv420 => {
                    for (format, width, height) in
                        [(GL_R8, width, height), (GL_RG8, width / 2, height / 2)]
                    {
                        let (texture, framebuffer) = target(gl, format, width, height)?;
                        targets.textures.push(texture);
                        targets.framebuffers.push(framebuffer);
                    }
                }
                ChromaMode::Yuv444 => {
                    // One framebuffer that draws all three planes at once.
                    let mut framebuffer = 0;
                    // SAFETY: the context is current.
                    unsafe {
                        (gl.gen_framebuffers)(1, &mut framebuffer);
                        (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
                    }
                    targets.framebuffers.push(framebuffer);
                    for index in 0..3 {
                        let texture = texture(gl, GL_R8, width, height);
                        // SAFETY: as above; the texture was just made.
                        unsafe {
                            (gl.framebuffer_texture_2d)(
                                GL_FRAMEBUFFER,
                                GL_COLOR_ATTACHMENT0 + index,
                                GL_TEXTURE_2D,
                                texture,
                                0,
                            );
                        }
                        targets.textures.push(texture);
                    }
                    complete(gl)?;
                }
            }
            check_error(gl, "creating the picture's planes")
        })();
        if let Err(error) = made {
            self.delete_targets(targets);
            return Err(error);
        }
        self.targets = Some(targets);
        Ok(())
    }

    fn delete_targets(&self, targets: Targets) {
        // SAFETY: the objects are this context's, which is current.
        unsafe {
            (self.gl.delete_framebuffers)(
                targets.framebuffers.len() as c_int,
                targets.framebuffers.as_ptr(),
            );
            (self.gl.delete_textures)(targets.textures.len() as c_int, targets.textures.as_ptr());
        }
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        if let Ok(current) = self.current() {
            for import in std::mem::take(&mut self.imports) {
                self.release(import);
            }
            for destination in std::mem::take(&mut self.destinations) {
                self.release_destination(destination);
            }
            if let Some(targets) = self.targets.take() {
                self.delete_targets(targets);
            }
            let gl = &self.gl;
            // SAFETY: the objects are this context's, which is current.
            unsafe {
                if let Some((_, _, texture, framebuffer)) = self.readback.take() {
                    (gl.delete_framebuffers)(1, &framebuffer);
                    (gl.delete_textures)(1, &texture);
                }
                (gl.delete_vertex_arrays)(1, &self.vertex_array);
                for program in [&self.luma, &self.chroma, &self.full, &self.copy] {
                    (gl.delete_program)(program.id);
                }
            }
            drop(current);
        }
        // SAFETY: nothing uses the context any more. The display stays
        // initialized for other converters, which EGL gives the same one.
        unsafe { (self.egl.destroy_context)(self.display, self.context) };
    }
}

/// The context made current on this thread, released when dropped.
struct Current {
    egl: &'static Egl,
    display: EglDisplay,
}

impl Current {
    fn make(egl: &'static Egl, display: EglDisplay, context: EglContext) -> anyhow::Result<Self> {
        // SAFETY: surfaceless (EGL_KHR_surfaceless_context); the context
        // belongs to the display and is current on no other thread.
        if unsafe {
            (egl.make_current)(display, std::ptr::null_mut(), std::ptr::null_mut(), context)
        } == 0
        {
            bail!(
                "EGL could not make its context current (error {:#x})",
                unsafe { (egl.get_error)() }
            );
        }
        Ok(Self { egl, display })
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: releasing the current context has no preconditions.
        unsafe {
            (self.egl.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
    }
}

/// The initialized display of `device`. EGL gives every converter on a
/// device the same display, and terminating it would end them all, so
/// each is initialized once and kept for the life of the process.
fn initialized_display(egl: &Egl, device: &Device) -> anyhow::Result<EglDisplay> {
    static DISPLAYS: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());
    let key = format!("{device:?}");
    let mut displays = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, display)) = displays.iter().find(|(known, _)| *known == key) {
        return Ok(display as EglDisplay);
    }
    let display = open_display(egl, device)?;
    // SAFETY: the display was just opened; the version pointers may be
    // null.
    if unsafe { (egl.initialize)(display, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        bail!("EGL could not initialize the GPU (error {:#x})", unsafe {
            (egl.get_error)()
        });
    }
    displays.push((key, display as usize));
    Ok(display)
}

/// The display of `device`.
fn open_display(egl: &Egl, device: &Device) -> anyhow::Result<EglDisplay> {
    let node = match device {
        Device::Cuda(_) => None,
        Device::RenderNode(node) => Some(node),
        #[cfg(test)]
        Device::Gbm(node) => return gbm_display(egl, node),
    };
    let found = devices(egl)?.into_iter().find(|&candidate| match device {
        Device::Cuda(ordinal) => {
            let mut value: EglAttrib = -1;
            // SAFETY: the device is EGL's; NVIDIA's EGL answers with the
            // CUDA ordinal, others fail.
            let queried =
                unsafe { (egl.query_device_attrib)(candidate, EGL_CUDA_DEVICE_NV, &mut value) };
            queried != 0 && value == *ordinal as EglAttrib
        }
        Device::RenderNode(node) => device_is_node(egl, candidate, node),
        #[cfg(test)]
        Device::Gbm(_) => false,
    });
    match (found, node) {
        (Some(found), _) => {
            let attributes = [EGL_NONE];
            // SAFETY: the device is EGL's, and the attribute list ends with
            // EGL_NONE.
            let display = unsafe {
                (egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, found, attributes.as_ptr())
            };
            if display.is_null() {
                bail!("EGL could not open a display on {device:?}");
            }
            Ok(display)
        }
        // A driver whose EGL lists no device for the node may still open
        // it through GBM.
        (None, Some(node)) => gbm_display(egl, node)
            .with_context(|| format!("EGL lists no device for {}", node.display())),
        (None, None) => bail!("EGL lists no device for {device:?}"),
    }
}

/// EGL's devices.
fn devices(egl: &Egl) -> anyhow::Result<Vec<EglDevice>> {
    let mut count = 0;
    // SAFETY: a null list asks for the count.
    if unsafe { (egl.query_devices)(0, std::ptr::null_mut(), &mut count) } == 0 || count <= 0 {
        bail!("EGL lists no GPU");
    }
    let mut devices = vec![std::ptr::null_mut(); count as usize];
    // SAFETY: the list holds `count` devices.
    if unsafe { (egl.query_devices)(count, devices.as_mut_ptr(), &mut count) } == 0 {
        bail!("EGL could not list the GPUs");
    }
    devices.truncate(count.max(0) as usize);
    Ok(devices)
}

/// Whether EGL's `device` is the GPU of render node `node`: it names the
/// node, or a primary node (`/dev/dri/card*`) of the same device.
fn device_is_node(egl: &Egl, device: EglDevice, node: &Path) -> bool {
    let file = |name: EglInt| {
        // SAFETY: the device is EGL's; the string is EGL's own, or null
        // where the device has no such file.
        let file = unsafe { (egl.query_device_string)(device, name) };
        // SAFETY: a non-null result is NUL-terminated.
        (!file.is_null())
            .then(|| PathBuf::from(&*unsafe { CStr::from_ptr(file) }.to_string_lossy()))
    };
    if let Some(render_node) = file(EGL_DRM_RENDER_NODE_FILE_EXT) {
        return render_node == node;
    }
    file(EGL_DRM_DEVICE_FILE_EXT).is_some_and(|primary| same_device(&primary, node))
}

/// Whether two DRM nodes are of the same GPU.
fn same_device(a: &Path, b: &Path) -> bool {
    let device = |node: &Path| {
        let name = node.file_name()?;
        std::fs::canonicalize(Path::new("/sys/class/drm").join(name).join("device")).ok()
    };
    device(a).is_some_and(|device_a| Some(device_a) == device(b))
}

/// libgbm, for GBM's platform.
struct Gbm {
    _library: libloading::Library,
    create_device: unsafe extern "C" fn(c_int) -> *mut c_void,
}

// SAFETY: a plain C function, callable from any thread.
unsafe impl Send for Gbm {}
unsafe impl Sync for Gbm {}

fn gbm() -> anyhow::Result<&'static Gbm> {
    static GBM: OnceLock<Result<Gbm, String>> = OnceLock::new();
    GBM.get_or_init(|| {
        // SAFETY: loading libgbm runs its initializers only.
        let library = unsafe { libloading::Library::new("libgbm.so.1") }
            .map_err(|error| format!("GBM (libgbm.so.1) is not installed: {error}"))?;
        // SAFETY: gbm_create_device has this signature.
        let create_device = *unsafe { library.get(b"gbm_create_device\0") }
            .map_err(|error| format!("libgbm has no gbm_create_device: {error}"))?;
        Ok(Gbm {
            _library: library,
            create_device,
        })
    })
    .as_ref()
    .map_err(|error| anyhow::anyhow!("{error}"))
}

/// A display on render node `node` through GBM's platform. The node and
/// GBM's device stay open for the life of the process, as the display does.
fn gbm_display(egl: &Egl, node: &Path) -> anyhow::Result<EglDisplay> {
    let gbm = gbm()?;
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(node)
        .with_context(|| format!("could not open {}", node.display()))?;
    // SAFETY: the descriptor is open, and stays open as long as the device.
    let device = unsafe { (gbm.create_device)(file.as_raw_fd()) };
    if device.is_null() {
        bail!("GBM could not open {}", node.display());
    }
    let attributes = [EGL_NONE];
    // SAFETY: the GBM device is valid for the life of the process; the
    // attribute list ends with EGL_NONE.
    let display =
        unsafe { (egl.get_platform_display)(EGL_PLATFORM_GBM_KHR, device, attributes.as_ptr()) };
    if display.is_null() {
        bail!("EGL could not open a display on GBM's {}", node.display());
    }
    // The display needs both for as long as it lives, which is as long as
    // the process.
    std::mem::forget(file);
    Ok(display)
}

fn display_extensions(egl: &Egl, display: EglDisplay) -> String {
    // SAFETY: the display is initialized; EGL returns its own string.
    let extensions = unsafe { (egl.query_string)(display, EGL_EXTENSIONS) };
    if extensions.is_null() {
        return String::new();
    }
    // SAFETY: a non-null result is NUL-terminated.
    unsafe { CStr::from_ptr(extensions) }
        .to_string_lossy()
        .into_owned()
}

/// The RGB formats the display imports as 2D textures, with their
/// modifiers. Modifiers only external textures take are left out: NVIDIA
/// lists linear buffers so, and samples them as black.
/// [`DRM_FORMAT_MOD_INVALID`], a buffer whose modifier isn't named, is
/// offered only by a driver that lists no modifiers for the format.
/// Also every format the display imports at all.
fn query_formats(egl: &Egl, display: EglDisplay) -> anyhow::Result<(Vec<DmaBufFormat>, Vec<u32>)> {
    let mut count = 0;
    // SAFETY: a null list asks for the count.
    if unsafe { (egl.query_dmabuf_formats)(display, 0, std::ptr::null_mut(), &mut count) } == 0 {
        bail!("EGL could not list the DMA-BUF formats it imports");
    }
    let mut supported = vec![0; count.max(0) as usize];
    // SAFETY: the list holds `count` formats.
    if unsafe { (egl.query_dmabuf_formats)(display, count, supported.as_mut_ptr(), &mut count) }
        == 0
    {
        bail!("EGL could not list the DMA-BUF formats it imports");
    }
    supported.truncate(count.max(0) as usize);
    let mut formats = Vec::new();
    for fourcc in RGB_FORMATS {
        if !supported.contains(&(fourcc as EglInt)) {
            continue;
        }
        let listed = query_modifiers(egl, display, fourcc);
        let usable: Vec<u64> = if listed.is_empty() {
            // Without modifiers, the buffer is imported as its driver laid
            // it out.
            vec![DRM_FORMAT_MOD_INVALID]
        } else {
            listed
                .into_iter()
                .filter(|&(_, external)| !external)
                .map(|(modifier, _)| modifier)
                .collect()
        };
        if usable.is_empty() {
            continue;
        }
        formats.push(DmaBufFormat {
            fourcc,
            modifiers: usable,
        });
    }
    if formats.is_empty() {
        bail!("EGL on this GPU imports none of the RGB formats screencasts use");
    }
    let importable = supported.into_iter().map(|fourcc| fourcc as u32).collect();
    Ok((formats, importable))
}

/// The modifiers the display imports `fourcc` with, each with whether it
/// imports it only as an external texture, which is sampled and never drawn
/// into. Empty when it lists none.
fn query_modifiers(egl: &Egl, display: EglDisplay, fourcc: u32) -> Vec<(u64, bool)> {
    let mut count = 0;
    // SAFETY: null lists ask for the count.
    let listed = unsafe {
        (egl.query_dmabuf_modifiers)(
            display,
            fourcc as EglInt,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut count,
        )
    } != 0;
    if !listed || count <= 0 {
        return Vec::new();
    }
    let mut modifiers = vec![0_u64; count as usize];
    let mut external = vec![0 as EglBoolean; count as usize];
    // SAFETY: both lists hold `count` entries.
    let listed = unsafe {
        (egl.query_dmabuf_modifiers)(
            display,
            fourcc as EglInt,
            count,
            modifiers.as_mut_ptr(),
            external.as_mut_ptr(),
            &mut count,
        )
    } != 0;
    if !listed {
        return Vec::new();
    }
    modifiers
        .into_iter()
        .zip(external)
        .take(count.max(0) as usize)
        .map(|(modifier, external)| (modifier, external != 0))
        .collect()
}

/// Reads the plane drawn into attachment `attachment` of `framebuffer`, of
/// `width` by `height` pixels of `channels` bytes, into `plane`, packed.
/// OpenGL ES reads any colour buffer as RGBA, and one or two-channel ones
/// as such too where the driver says so; otherwise the RGBA pixels, read
/// into `scratch`, are narrowed.
fn read_plane(
    gl: &Gl,
    framebuffer: c_uint,
    attachment: c_uint,
    (width, height): (u32, u32),
    channels: usize,
    plane: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> anyhow::Result<()> {
    let (width, height) = (width as usize, height as usize);
    plane.resize(width * height * channels, 0);
    let (mut format, mut kind) = (0, 0);
    // SAFETY: the context is current and the framebuffer its own; the
    // queries write one integer each.
    unsafe {
        (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, framebuffer);
        (gl.read_buffer)(GL_COLOR_ATTACHMENT0 + attachment);
        (gl.get_integerv)(GL_IMPLEMENTATION_COLOR_READ_FORMAT, &mut format);
        (gl.get_integerv)(GL_IMPLEMENTATION_COLOR_READ_TYPE, &mut kind);
    }
    let native = if channels == 1 { GL_RED } else { GL_RG };
    let direct = format as c_uint == native && kind as c_uint == GL_UNSIGNED_BYTE;
    if direct {
        // SAFETY: `plane` holds the whole plane at an alignment of 1.
        unsafe {
            (gl.pixel_storei)(GL_PACK_ALIGNMENT, 1);
            (gl.read_pixels)(
                0,
                0,
                width as c_int,
                height as c_int,
                native,
                GL_UNSIGNED_BYTE,
                plane.as_mut_ptr().cast(),
            );
        }
    } else {
        scratch.resize(width * height * 4, 0);
        // SAFETY: `scratch` holds the whole plane as RGBA.
        unsafe {
            (gl.pixel_storei)(GL_PACK_ALIGNMENT, 4);
            (gl.read_pixels)(
                0,
                0,
                width as c_int,
                height as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                scratch.as_mut_ptr().cast(),
            );
        }
        for (target, pixel) in plane
            .chunks_exact_mut(channels)
            .zip(scratch.chunks_exact(4))
        {
            target.copy_from_slice(&pixel[..channels]);
        }
    }
    // SAFETY: as above.
    unsafe {
        (gl.read_buffer)(GL_COLOR_ATTACHMENT0);
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
    }
    check_error(gl, "reading a plane back")
}

/// The inode of a descriptor, which tells DMA-BUFs apart.
fn inode(fd: c_int) -> u64 {
    // SAFETY: `stat` is plain data for fstat to fill in.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open for the call.
    if unsafe { libc::fstat(fd, &mut stat) } == 0 {
        stat.st_ino
    } else {
        0
    }
}

/// A texture of `format` with storage for `width` by `height`, bound.
fn texture(gl: &Gl, format: c_uint, width: u32, height: u32) -> c_uint {
    let mut texture = 0;
    // SAFETY: the context is current.
    unsafe {
        (gl.gen_textures)(1, &mut texture);
        (gl.bind_texture)(GL_TEXTURE_2D, texture);
        (gl.tex_storage_2d)(GL_TEXTURE_2D, 1, format, width as c_int, height as c_int);
    }
    texture
}

/// A texture of `format` and a framebuffer that draws into it.
fn target(gl: &Gl, format: c_uint, width: u32, height: u32) -> anyhow::Result<(c_uint, c_uint)> {
    let texture = texture(gl, format, width, height);
    let mut framebuffer = 0;
    // SAFETY: the context is current, and the texture was just made.
    unsafe {
        (gl.gen_framebuffers)(1, &mut framebuffer);
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
        (gl.framebuffer_texture_2d)(
            GL_FRAMEBUFFER,
            GL_COLOR_ATTACHMENT0,
            GL_TEXTURE_2D,
            texture,
            0,
        );
    }
    if let Err(error) = complete(gl) {
        // SAFETY: both objects were made above.
        unsafe {
            (gl.delete_framebuffers)(1, &framebuffer);
            (gl.delete_textures)(1, &texture);
        }
        return Err(error);
    }
    Ok((texture, framebuffer))
}

/// Fails unless the bound framebuffer can be drawn into.
fn complete(gl: &Gl) -> anyhow::Result<()> {
    // SAFETY: the context is current.
    let status = unsafe { (gl.check_framebuffer_status)(GL_FRAMEBUFFER) };
    // SAFETY: as above.
    unsafe { (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0) };
    if status != GL_FRAMEBUFFER_COMPLETE {
        bail!("the GPU cannot draw into the picture's planes (status {status:#x})");
    }
    Ok(())
}

fn check_error(gl: &Gl, doing: &str) -> anyhow::Result<()> {
    // SAFETY: the context is current.
    let error = unsafe { (gl.get_error)() };
    if error != GL_NO_ERROR {
        bail!("OpenGL ES failed {doing} (error {error:#x})");
    }
    Ok(())
}

fn compile(gl: &Gl, kind: c_uint, source: &str) -> anyhow::Result<c_uint> {
    // SAFETY: the context is current; the source is passed with its length.
    unsafe {
        let shader = (gl.create_shader)(kind);
        let pointer = source.as_ptr().cast::<c_char>();
        let length = source.len() as c_int;
        (gl.shader_source)(shader, 1, &pointer, &length);
        (gl.compile_shader)(shader);
        let mut compiled = 0;
        (gl.get_shaderiv)(shader, GL_COMPILE_STATUS, &mut compiled);
        if compiled == 0 {
            let mut log = vec![0 as c_char; 4096];
            let mut written = 0;
            (gl.get_shader_info_log)(shader, log.len() as c_int, &mut written, log.as_mut_ptr());
            (gl.delete_shader)(shader);
            let log: Vec<u8> = log[..written.max(0) as usize]
                .iter()
                .map(|&byte| byte as u8)
                .collect();
            bail!(
                "the GPU could not compile a conversion shader: {}",
                String::from_utf8_lossy(&log)
            );
        }
        Ok(shader)
    }
}

fn link(gl: &Gl, vertex: c_uint, fragment: &str) -> anyhow::Result<Program> {
    let fragment = compile(
        gl,
        GL_FRAGMENT_SHADER,
        &format!("{FRAGMENT_PRELUDE}{fragment}"),
    )?;
    // SAFETY: the context is current, and both shaders compiled.
    unsafe {
        let program = (gl.create_program)();
        (gl.attach_shader)(program, vertex);
        (gl.attach_shader)(program, fragment);
        (gl.link_program)(program);
        (gl.delete_shader)(fragment);
        let mut linked = 0;
        (gl.get_programiv)(program, GL_LINK_STATUS, &mut linked);
        if linked == 0 {
            let mut log = vec![0 as c_char; 4096];
            let mut written = 0;
            (gl.get_program_info_log)(program, log.len() as c_int, &mut written, log.as_mut_ptr());
            (gl.delete_program)(program);
            let log: Vec<u8> = log[..written.max(0) as usize]
                .iter()
                .map(|&byte| byte as u8)
                .collect();
            bail!(
                "the GPU could not link a conversion shader: {}",
                String::from_utf8_lossy(&log)
            );
        }
        let uniform = |name: &CStr| (gl.get_uniform_location)(program, name.as_ptr());
        (gl.use_program)(program);
        (gl.uniform1i)(uniform(c"source"), 0);
        Ok(Program {
            id: program,
            scale: uniform(c"scale"),
            size: uniform(c"size"),
            grayscale: uniform(c"grayscale"),
            swap: uniform(c"swap"),
        })
    }
}
