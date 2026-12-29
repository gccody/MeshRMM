//! Frames in GPU memory, as DMA-BUFs: what a capture hands the encoder
//! instead of pixels in shared memory, when the encoder can convert them on
//! the GPU. Only PipeWire captures (GNOME and KDE) deliver them; the
//! encoder says which formats and modifiers it can import, and the
//! compositor allocates its buffers to match or falls back to shared memory.
use std::os::fd::BorrowedFd;
use std::sync::Arc;

/// DRM format modifiers (`drm_fourcc.h`).
#[cfg(test)]
pub(crate) const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// No explicit modifier: the buffer's layout is whatever its driver chose,
/// which importers on the same GPU understand.
pub(crate) const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// A DRM format code (`drm_fourcc.h`).
const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

/// The 32-bit RGB formats, named as DRM names them: by the order of the
/// channels in a little-endian 32-bit word, the reverse of their order in
/// memory. `XRGB8888` is blue, green, red, then the unused byte.
pub(crate) const DRM_FORMAT_XRGB8888: u32 = fourcc(b"XR24");
pub(crate) const DRM_FORMAT_ARGB8888: u32 = fourcc(b"AR24");
pub(crate) const DRM_FORMAT_XBGR8888: u32 = fourcc(b"XB24");
pub(crate) const DRM_FORMAT_ABGR8888: u32 = fourcc(b"AB24");
pub(crate) const DRM_FORMAT_RGBX8888: u32 = fourcc(b"RX24");
pub(crate) const DRM_FORMAT_RGBA8888: u32 = fourcc(b"RA24");
pub(crate) const DRM_FORMAT_BGRX8888: u32 = fourcc(b"BX24");
pub(crate) const DRM_FORMAT_BGRA8888: u32 = fourcc(b"BA24");

/// One-channel and two-channel formats: the luma and interleaved chroma
/// planes of an NV12 picture, as a VA-API surface's layers are named.
/// `GR88` is red, then green, in memory.
pub(crate) const DRM_FORMAT_R8: u32 = fourcc(b"R8  ");
pub(crate) const DRM_FORMAT_GR88: u32 = fourcc(b"GR88");
/// The same bytes as `GR88`, named green, then red.
pub(crate) const DRM_FORMAT_RG88: u32 = fourcc(b"RG88");
/// An NV12 picture's two planes as one format.
pub(crate) const DRM_FORMAT_NV12: u32 = fourcc(b"NV12");

/// Every format the encoder may be asked to import.
pub(crate) const RGB_FORMATS: [u32; 8] = [
    DRM_FORMAT_XRGB8888,
    DRM_FORMAT_ARGB8888,
    DRM_FORMAT_XBGR8888,
    DRM_FORMAT_ABGR8888,
    DRM_FORMAT_RGBX8888,
    DRM_FORMAT_RGBA8888,
    DRM_FORMAT_BGRX8888,
    DRM_FORMAT_BGRA8888,
];

/// A format the encoder imports, with the modifiers it imports it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmaBufFormat {
    pub fourcc: u32,
    pub modifiers: Vec<u64>,
}

/// One plane of a DMA-BUF frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DmaBufPlane<'a> {
    pub fd: BorrowedFd<'a>,
    pub offset: u32,
    pub stride: u32,
}

/// A captured frame in GPU memory, borrowed from the capture until the
/// sink returns. The compositor has finished drawing it, where it says when it
/// has (`syncobj.rs`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DmaBufFrame<'a> {
    pub fourcc: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    /// At most four.
    pub planes: &'a [DmaBufPlane<'a>],
    pub timestamp_us: u64,
}

/// Takes each DMA-BUF frame. Returns `false` when it could not import the
/// frame, so the capture goes back to frames in shared memory.
pub(crate) type DmaBufSink = Arc<dyn Fn(&DmaBufFrame<'_>) -> bool + Send + Sync>;

/// What a capture needs to deliver DMA-BUF frames.
#[derive(Clone)]
pub(crate) struct GpuFrames {
    pub formats: Arc<[DmaBufFormat]>,
    pub sink: DmaBufSink,
}

impl std::fmt::Debug for GpuFrames {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GpuFrames")
            .field("formats", &self.formats)
            .finish_non_exhaustive()
    }
}
