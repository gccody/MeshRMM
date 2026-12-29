//! A PipeWire video stream from a compositor's screencast node. GNOME and
//! KDE hand out their screen as PipeWire nodes, so the helper connects to
//! the session's PipeWire daemon and receives the frames: as DMA-BUFs in GPU
//! memory when the encoder converts on the GPU and the compositor allocates
//! a layout it imports, otherwise in shared memory. A DMA-BUF the encoder
//! fails to import sends the stream back to shared memory for good.
//!
//! `libpipewire-0.3` is loaded when a capture starts, so the Agent runs on
//! computers without it. The few functions, structures and SPA pods used
//! here are declared by hand from the stable PipeWire 0.3 ABI.
//!
//! The compositor is asked for no more frames a second than the stream
//! encodes. One that sends more anyway is paced before its frames are
//! converted: an early frame's buffer is held, newest first, and converted
//! when its time comes, so the last frame of a burst is still shown.
//!
//! A DMA-BUF can arrive before the GPU has drawn it. Where the driver does
//! not make readers wait, the compositor is asked to say when it is done,
//! through a DRM timeline beside each buffer (explicit sync), and is told
//! through it when the buffer has been read.
use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::CursorShape;

use super::FrameSink;
use super::pacing::{Admit, FramePacer};
use crate::remote::linux::cursor::ThemeShapes;
use crate::remote::linux::dmabuf::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGRA8888, DRM_FORMAT_BGRX8888,
    DRM_FORMAT_RGBA8888, DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    DmaBufFormat, DmaBufFrame, DmaBufPlane, GpuFrames,
};
use crate::remote::linux::encoder::{MAX_FRAMES_PER_SECOND, PixelLayout, RawFrame};
use crate::remote::linux::syncobj::TimelineDevice;

// SPA types, from spa/utils/type.h.
const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_LONG: u32 = 5;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;
const SPA_TYPE_OBJECT_PARAM_META: u32 = 0x40005;
// spa/pod/pod.h
const SPA_CHOICE_NONE: u32 = 0;
const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;
const SPA_CHOICE_FLAGS: u32 = 4;
const SPA_POD_PROP_FLAG_MANDATORY: u32 = 1 << 3;
const SPA_POD_PROP_FLAG_DONT_FIXATE: u32 = 1 << 4;
// spa/param/param.h
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;
const SPA_PARAM_META: u32 = 6;
// spa/param/format.h
const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_MODIFIER: u32 = 0x20002;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
const SPA_FORMAT_VIDEO_MAX_FRAMERATE: u32 = 0x20005;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
// spa/param/video/raw.h
const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_XRGB: u32 = 9;
const SPA_VIDEO_FORMAT_XBGR: u32 = 10;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;
const SPA_VIDEO_FORMAT_ARGB: u32 = 13;
const SPA_VIDEO_FORMAT_ABGR: u32 = 14;

/// Each SPA video format and the DRM format of the same pixels: SPA names
/// the bytes in memory order, DRM the channels of a little-endian word.
const DRM_FORMATS: [(u32, u32); 8] = [
    (SPA_VIDEO_FORMAT_BGRX, DRM_FORMAT_XRGB8888),
    (SPA_VIDEO_FORMAT_BGRA, DRM_FORMAT_ARGB8888),
    (SPA_VIDEO_FORMAT_RGBX, DRM_FORMAT_XBGR8888),
    (SPA_VIDEO_FORMAT_RGBA, DRM_FORMAT_ABGR8888),
    (SPA_VIDEO_FORMAT_XRGB, DRM_FORMAT_BGRX8888),
    (SPA_VIDEO_FORMAT_ARGB, DRM_FORMAT_BGRA8888),
    (SPA_VIDEO_FORMAT_XBGR, DRM_FORMAT_RGBX8888),
    (SPA_VIDEO_FORMAT_ABGR, DRM_FORMAT_RGBA8888),
];

fn spa_format_of(fourcc: u32) -> Option<u32> {
    DRM_FORMATS
        .iter()
        .find(|&&(_, drm)| drm == fourcc)
        .map(|&(spa, _)| spa)
}

fn drm_format_of(spa_format: u32) -> Option<u32> {
    DRM_FORMATS
        .iter()
        .find(|&&(spa, _)| spa == spa_format)
        .map(|&(_, drm)| drm)
}
// spa/param/buffers.h
const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;
const SPA_PARAM_BUFFERS_META_TYPE: u32 = 7;
const SPA_PARAM_META_TYPE: u32 = 1;
const SPA_PARAM_META_SIZE: u32 = 2;
// spa/buffer/meta.h
const SPA_META_CURSOR: u32 = 5;
const SPA_META_SYNC_TIMELINE: u32 = 9;
const SPA_META_SYNC_TIMELINE_UNSCHEDULED_RELEASE: u32 = 1 << 0;
// spa/buffer/buffer.h
const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMABUF: u32 = 3;
const SPA_DATA_SYNCOBJ: u32 = 5;
const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1;
// pipewire/stream.h
const PW_DIRECTION_INPUT: c_int = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
const PW_VERSION_STREAM_EVENTS: u32 = 2;

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaHook {
    link: SpaList,
    funcs: *const c_void,
    data: *mut c_void,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    private: *mut c_void,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    kind: u32,
    flags: u32,
    fd: i64,
    map_offset: u32,
    max_size: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    meta_count: u32,
    data_count: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct SpaMeta {
    kind: u32,
    size: u32,
    data: *mut c_void,
}

/// `struct spa_meta_cursor`.
#[repr(C)]
struct SpaMetaCursor {
    id: u32,
    flags: u32,
    position: [i32; 2],
    hotspot: [i32; 2],
    bitmap_offset: u32,
}

/// `struct spa_meta_bitmap`.
#[repr(C)]
struct SpaMetaBitmap {
    format: u32,
    size: [u32; 2],
    stride: i32,
    offset: u32,
}

/// `struct spa_meta_sync_timeline`.
#[repr(C)]
struct SpaMetaSyncTimeline {
    flags: u32,
    padding: u32,
    /// Reached when the frame is drawn.
    acquire_point: u64,
    /// To be reached when the frame is no longer read.
    release_point: u64,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
}

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

type Opaque = c_void;

/// The functions used from libpipewire-0.3.
struct Api {
    _library: libloading::Library,
    thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut Opaque,
    thread_loop_get_loop: unsafe extern "C" fn(*mut Opaque) -> *mut Opaque,
    thread_loop_start: unsafe extern "C" fn(*mut Opaque) -> c_int,
    thread_loop_stop: unsafe extern "C" fn(*mut Opaque),
    thread_loop_lock: unsafe extern "C" fn(*mut Opaque),
    thread_loop_unlock: unsafe extern "C" fn(*mut Opaque),
    thread_loop_destroy: unsafe extern "C" fn(*mut Opaque),
    context_new: unsafe extern "C" fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque,
    context_connect: unsafe extern "C" fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque,
    context_connect_fd: unsafe extern "C" fn(*mut Opaque, c_int, *mut Opaque, usize) -> *mut Opaque,
    context_destroy: unsafe extern "C" fn(*mut Opaque),
    core_disconnect: unsafe extern "C" fn(*mut Opaque) -> c_int,
    properties_new_string: unsafe extern "C" fn(*const c_char) -> *mut Opaque,
    stream_new: unsafe extern "C" fn(*mut Opaque, *const c_char, *mut Opaque) -> *mut Opaque,
    stream_add_listener:
        unsafe extern "C" fn(*mut Opaque, *mut SpaHook, *const StreamEvents, *mut c_void),
    stream_connect:
        unsafe extern "C" fn(*mut Opaque, c_int, u32, u32, *mut *const c_void, u32) -> c_int,
    stream_update_params: unsafe extern "C" fn(*mut Opaque, *mut *const c_void, u32) -> c_int,
    stream_dequeue_buffer: unsafe extern "C" fn(*mut Opaque) -> *mut PwBuffer,
    stream_queue_buffer: unsafe extern "C" fn(*mut Opaque, *mut PwBuffer) -> c_int,
    stream_disconnect: unsafe extern "C" fn(*mut Opaque) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut Opaque),
}

// SAFETY: the function pointers are plain C functions; PipeWire's own
// locking rules are kept by the callers.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> anyhow::Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn load() -> anyhow::Result<Api> {
    // SAFETY: loading libpipewire runs its initializers, which have no
    // preconditions.
    let library = unsafe { libloading::Library::new("libpipewire-0.3.so.0") }
        .context("PipeWire (libpipewire-0.3) is not installed")?;
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the symbol has the signature of the field it is stored in.
            *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                .context(concat!("libpipewire has no ", $name))?
        };
    }
    let init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) = symbol!("pw_init");
    // SAFETY: pw_init accepts null arguments and may be called repeatedly.
    unsafe { init(std::ptr::null_mut(), std::ptr::null_mut()) };
    Ok(Api {
        thread_loop_new: symbol!("pw_thread_loop_new"),
        thread_loop_get_loop: symbol!("pw_thread_loop_get_loop"),
        thread_loop_start: symbol!("pw_thread_loop_start"),
        thread_loop_stop: symbol!("pw_thread_loop_stop"),
        thread_loop_lock: symbol!("pw_thread_loop_lock"),
        thread_loop_unlock: symbol!("pw_thread_loop_unlock"),
        thread_loop_destroy: symbol!("pw_thread_loop_destroy"),
        context_new: symbol!("pw_context_new"),
        context_connect: symbol!("pw_context_connect"),
        context_connect_fd: symbol!("pw_context_connect_fd"),
        context_destroy: symbol!("pw_context_destroy"),
        core_disconnect: symbol!("pw_core_disconnect"),
        properties_new_string: symbol!("pw_properties_new_string"),
        stream_new: symbol!("pw_stream_new"),
        stream_add_listener: symbol!("pw_stream_add_listener"),
        stream_connect: symbol!("pw_stream_connect"),
        stream_update_params: symbol!("pw_stream_update_params"),
        stream_dequeue_buffer: symbol!("pw_stream_dequeue_buffer"),
        stream_queue_buffer: symbol!("pw_stream_queue_buffer"),
        stream_disconnect: symbol!("pw_stream_disconnect"),
        stream_destroy: symbol!("pw_stream_destroy"),
        _library: library,
    })
}

/// Writes SPA pods: each a size and a type, then the body, padded to eight
/// bytes.
#[derive(Default)]
struct PodWriter(Vec<u8>);

impl PodWriter {
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_ne_bytes());
    }

    fn pad(&mut self) {
        while !self.0.len().is_multiple_of(8) {
            self.0.push(0);
        }
    }

    fn id(&mut self, value: u32) {
        self.u32(4);
        self.u32(SPA_TYPE_ID);
        self.u32(value);
        self.pad();
    }

    /// A choice of `kind` among `values`, each `child_size` bytes of `child_type`.
    fn int(&mut self, value: u32) {
        self.u32(4);
        self.u32(SPA_TYPE_INT);
        self.u32(value);
        self.pad();
    }

    fn choice(&mut self, kind: u32, child_type: u32, child_size: u32, values: &[&[u32]]) {
        self.u32(16 + child_size * values.len() as u32);
        self.u32(SPA_TYPE_CHOICE);
        self.u32(kind);
        self.u32(0);
        self.u32(child_size);
        self.u32(child_type);
        for value in values {
            for &word in *value {
                self.u32(word);
            }
        }
        self.pad();
    }

    /// An object of `object_type` for param `id`; `properties` writes its
    /// properties, each a key and flags followed by a value pod.
    fn object(&mut self, object_type: u32, id: u32, properties: impl FnOnce(&mut Self)) {
        let start = self.0.len();
        self.u32(0);
        self.u32(SPA_TYPE_OBJECT);
        self.u32(object_type);
        self.u32(id);
        properties(self);
        let size = (self.0.len() - start - 8) as u32;
        self.0[start..start + 4].copy_from_slice(&size.to_ne_bytes());
    }

    fn property(&mut self, key: u32) {
        self.property_with(key, 0);
    }

    fn property_with(&mut self, key: u32, flags: u32) {
        self.u32(key);
        self.u32(flags);
    }

    fn long(&mut self, value: u64) {
        self.u32(8);
        self.u32(SPA_TYPE_LONG);
        self.0.extend_from_slice(&value.to_ne_bytes());
    }

    /// A choice among 64-bit `values`.
    fn choice_long(&mut self, kind: u32, values: &[u64]) {
        let words: Vec<[u32; 2]> = values
            .iter()
            .map(|value| {
                let bytes = value.to_ne_bytes();
                [
                    u32::from_ne_bytes(bytes[..4].try_into().expect("four bytes")),
                    u32::from_ne_bytes(bytes[4..].try_into().expect("four bytes")),
                ]
            })
            .collect();
        let values: Vec<&[u32]> = words.iter().map(|pair| &pair[..]).collect();
        self.choice(kind, SPA_TYPE_LONG, 8, &values);
    }
}

/// The formats to offer: 32-bit RGB in any order, of any size and rate,
/// in shared memory rather than GPU buffers, at most `frames_per_second`
/// frames a second. A rate of 0/1 is a variable rate, a frame for each
/// change, as Mutter and KWin send; they keep to the maximum the format
/// settles on, which they offer as a range from 1/1 to the display's rate.
///
/// With `size` the format takes that size only: Mutter creates a virtual
/// monitor at the size its consumer settles on.
fn enum_format(frames_per_second: u32, size: Option<(u32, u32)>) -> Vec<u8> {
    format_pod(frames_per_second, size, None)
}

/// What a DMA-BUF format offers: the SPA video format, and its modifiers;
/// with one, the format is fixed to it.
struct DmaBufOffer<'a> {
    spa_format: u32,
    modifiers: &'a [u64],
}

/// A format pod: in shared memory as [`enum_format`] says, or with
/// `dmabuf`, one video format in GPU memory with the modifiers the encoder
/// imports. The compositor allocates a buffer with one of them, picking it
/// itself or, with several, leaving the choice to the stream
/// (`DONT_FIXATE`).
fn format_pod(
    frames_per_second: u32,
    size: Option<(u32, u32)>,
    dmabuf: Option<DmaBufOffer<'_>>,
) -> Vec<u8> {
    let sizes: [&[u32]; 3] = match &size {
        Some((width, height)) => [&[*width, *height], &[*width, *height], &[*width, *height]],
        None => [&[1920, 1080], &[1, 1], &[8192, 8192]],
    };
    let mut pod = PodWriter::default();
    pod.object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT, |pod| {
        pod.property(SPA_FORMAT_MEDIA_TYPE);
        pod.id(SPA_MEDIA_TYPE_VIDEO);
        pod.property(SPA_FORMAT_MEDIA_SUBTYPE);
        pod.id(SPA_MEDIA_SUBTYPE_RAW);
        pod.property(SPA_FORMAT_VIDEO_FORMAT);
        match &dmabuf {
            Some(offer) => pod.id(offer.spa_format),
            None => pod.choice(
                SPA_CHOICE_ENUM,
                SPA_TYPE_ID,
                4,
                &[
                    &[SPA_VIDEO_FORMAT_BGRA],
                    &[SPA_VIDEO_FORMAT_BGRA],
                    &[SPA_VIDEO_FORMAT_BGRX],
                    &[SPA_VIDEO_FORMAT_RGBX],
                    &[SPA_VIDEO_FORMAT_RGBA],
                    &[SPA_VIDEO_FORMAT_XRGB],
                    &[SPA_VIDEO_FORMAT_ARGB],
                    &[SPA_VIDEO_FORMAT_XBGR],
                    &[SPA_VIDEO_FORMAT_ABGR],
                ],
            ),
        }
        if let Some(offer) = &dmabuf {
            match offer.modifiers {
                [modifier] => {
                    pod.property_with(SPA_FORMAT_VIDEO_MODIFIER, SPA_POD_PROP_FLAG_MANDATORY);
                    pod.long(*modifier);
                }
                modifiers => {
                    pod.property_with(
                        SPA_FORMAT_VIDEO_MODIFIER,
                        SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
                    );
                    // An enumeration starts with its default.
                    let mut values = vec![modifiers[0]];
                    values.extend_from_slice(modifiers);
                    pod.choice_long(SPA_CHOICE_ENUM, &values);
                }
            }
        }
        pod.property(SPA_FORMAT_VIDEO_SIZE);
        pod.choice(SPA_CHOICE_RANGE, SPA_TYPE_RECTANGLE, 8, &sizes);
        pod.property(SPA_FORMAT_VIDEO_FRAMERATE);
        pod.choice(
            SPA_CHOICE_RANGE,
            SPA_TYPE_FRACTION,
            8,
            &[&[0, 1], &[0, 1], &[1000, 1]],
        );
        pod.property(SPA_FORMAT_VIDEO_MAX_FRAMERATE);
        pod.choice(
            SPA_CHOICE_RANGE,
            SPA_TYPE_FRACTION,
            8,
            &[&[frames_per_second, 1], &[1, 1], &[frames_per_second, 1]],
        );
    });
    pod.0
}

/// Every format to offer, in order of preference: each DMA-BUF format of
/// `dmabuf`, then shared memory.
fn enum_formats(
    frames_per_second: u32,
    size: Option<(u32, u32)>,
    dmabuf: Option<&[DmaBufFormat]>,
) -> Vec<Vec<u8>> {
    let mut pods: Vec<Vec<u8>> = dmabuf
        .unwrap_or_default()
        .iter()
        .filter(|format| !format.modifiers.is_empty())
        .filter_map(|format| {
            let spa_format = spa_format_of(format.fourcc)?;
            Some(format_pod(
                frames_per_second,
                size,
                Some(DmaBufOffer {
                    spa_format,
                    modifiers: &format.modifiers,
                }),
            ))
        })
        .collect();
    pods.push(enum_format(frames_per_second, size));
    pods
}

/// The buffers to ask for once the format is set: DMA-BUFs for a format
/// with a modifier, otherwise shared memory; and how many, or as many as the
/// compositor likes.
fn buffers(dmabuf: bool, count: Option<u32>) -> Vec<u8> {
    let types = if dmabuf {
        1 << SPA_DATA_DMABUF
    } else {
        (1 << SPA_DATA_MEM_PTR) | (1 << SPA_DATA_MEM_FD)
    };
    let mut pod = PodWriter::default();
    pod.object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, |pod| {
        if let Some(count) = count {
            pod.property(SPA_PARAM_BUFFERS_BUFFERS);
            pod.int(count);
        }
        pod.property(SPA_PARAM_BUFFERS_DATA_TYPE);
        pod.choice(SPA_CHOICE_FLAGS, SPA_TYPE_INT, 4, &[&[types]]);
    });
    pod.0
}

/// DMA-BUFs of one plane, each with the two timelines of explicit sync: the
/// one that says when the frame is drawn, then the one to say on when it has
/// been read. Compositors without it take the plain [`buffers`] instead.
fn synced_buffers() -> Vec<u8> {
    let mut pod = PodWriter::default();
    pod.object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, |pod| {
        pod.property(SPA_PARAM_BUFFERS_BLOCKS);
        pod.int(3);
        pod.property(SPA_PARAM_BUFFERS_DATA_TYPE);
        pod.choice(
            SPA_CHOICE_FLAGS,
            SPA_TYPE_INT,
            4,
            &[&[1 << SPA_DATA_DMABUF]],
        );
        pod.property_with(SPA_PARAM_BUFFERS_META_TYPE, SPA_POD_PROP_FLAG_MANDATORY);
        pod.int(1 << SPA_META_SYNC_TIMELINE);
    });
    pod.0
}

/// The metadata with the points of explicit sync's timelines.
fn sync_timeline_meta() -> Vec<u8> {
    let mut pod = PodWriter::default();
    pod.object(SPA_TYPE_OBJECT_PARAM_META, SPA_PARAM_META, |pod| {
        pod.property(SPA_PARAM_META_TYPE);
        pod.id(SPA_META_SYNC_TIMELINE);
        pod.property(SPA_PARAM_META_SIZE);
        pod.int(std::mem::size_of::<SpaMetaSyncTimeline>() as u32);
    });
    pod.0
}

/// How long to wait for the compositor to draw a frame it handed over.
/// Longer means the GPU hangs, and the frame is taken as it is.
const DRAWING_TIMEOUT: Duration = Duration::from_millis(500);

/// How many buffers a stream read only for its cursor asks for: each is as
/// large as a frame, and goes back as soon as its cursor is read.
const CURSOR_BUFFERS: u32 = 3;

/// How often a stream read only for its cursor may update it: as often as
/// Mutter's area recordings go. At a lower rate Mutter redraws the screen
/// again and again until the next update is due.
const CURSOR_UPDATES_PER_SECOND: u32 = 60;

/// The largest cursor image the metadata may carry, in pixels a side.
const LARGEST_CURSOR: u32 = 512;

/// The cursor metadata to ask for, for a compositor that sends the pointer
/// beside the frames rather than in them: room for a cursor of up to
/// [`LARGEST_CURSOR`] pixels a side.
fn cursor_meta() -> Vec<u8> {
    let size = |side: u32| {
        (std::mem::size_of::<SpaMetaCursor>() + std::mem::size_of::<SpaMetaBitmap>()) as u32
            + side * side * 4
    };
    let mut pod = PodWriter::default();
    pod.object(SPA_TYPE_OBJECT_PARAM_META, SPA_PARAM_META, |pod| {
        pod.property(SPA_PARAM_META_TYPE);
        pod.id(SPA_META_CURSOR);
        pod.property(SPA_PARAM_META_SIZE);
        pod.choice(
            SPA_CHOICE_RANGE,
            SPA_TYPE_INT,
            4,
            &[&[size(64)], &[size(1)], &[size(LARGEST_CURSOR)]],
        );
    });
    pod.0
}

/// A negotiated format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Format {
    /// The SPA video format.
    spa_format: u32,
    layout: PixelLayout,
    width: u32,
    height: u32,
    /// The maximum frame rate it settled on, if it names one.
    max_framerate: Option<(u32, u32)>,
    /// The DMA-BUF modifier, for frames in GPU memory.
    modifier: Option<u64>,
}

/// The modifiers a negotiated format leaves to the stream to choose from,
/// if it left the choice (`DONT_FIXATE`).
fn unfixed_modifiers(pod: &[u8]) -> Option<Vec<u64>> {
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(
            pod.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let size = word(0)? as usize;
    let end = (8 + size).min(pod.len());
    let mut offset = 16;
    while offset + 16 <= end {
        let key = word(offset)?;
        let flags = word(offset + 4)?;
        let value_size = word(offset + 8)? as usize;
        let value_type = word(offset + 12)?;
        let body = offset + 16;
        if key == SPA_FORMAT_VIDEO_MODIFIER {
            if flags & SPA_POD_PROP_FLAG_DONT_FIXATE == 0 || value_type != SPA_TYPE_CHOICE {
                return None;
            }
            let (kind, child_size, child_type) = (word(body)?, word(body + 8)?, word(body + 12)?);
            if child_type != SPA_TYPE_LONG || child_size != 8 {
                return None;
            }
            let values: Vec<u64> = pod
                .get(body + 16..(body + value_size).min(pod.len()))?
                .chunks_exact(8)
                .map(|bytes| u64::from_ne_bytes(bytes.try_into().expect("eight bytes")))
                .collect();
            // An enumeration starts with its default; the rest are the
            // choices.
            let choices = match kind {
                SPA_CHOICE_ENUM if values.len() > 1 => values[1..].to_vec(),
                _ => values,
            };
            return (choices.len() > 1).then_some(choices);
        }
        offset += 16 + value_size.div_ceil(8) * 8;
    }
    None
}

/// The format a negotiated format pod describes.
fn parse_format(pod: &[u8]) -> Option<Format> {
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(
            pod.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let size = word(0)? as usize;
    if word(4)? != SPA_TYPE_OBJECT || word(8)? != SPA_TYPE_OBJECT_FORMAT {
        return None;
    }
    let end = (8 + size).min(pod.len());
    let mut offset = 16;
    let (mut layout, mut dimensions, mut max_framerate) = (None, None, None);
    let (mut spa_format, mut modifier) = (0, None);
    while offset + 16 <= end {
        let key = word(offset)?;
        let value_size = word(offset + 8)? as usize;
        let mut value_type = word(offset + 12)?;
        let mut body = offset + 16;
        // A choice of none holds the value as its first element.
        if value_type == SPA_TYPE_CHOICE && word(body)? == SPA_CHOICE_NONE {
            value_type = word(body + 12)?;
            body += 16;
        }
        match (key, value_type) {
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) => {
                spa_format = word(body)?;
                layout = match spa_format {
                    SPA_VIDEO_FORMAT_BGRX | SPA_VIDEO_FORMAT_BGRA => Some(PixelLayout::Bgrx),
                    SPA_VIDEO_FORMAT_RGBX | SPA_VIDEO_FORMAT_RGBA => Some(PixelLayout::Rgbx),
                    SPA_VIDEO_FORMAT_XRGB | SPA_VIDEO_FORMAT_ARGB => Some(PixelLayout::Xrgb),
                    SPA_VIDEO_FORMAT_XBGR | SPA_VIDEO_FORMAT_ABGR => Some(PixelLayout::Xbgr),
                    _ => None,
                };
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) => {
                dimensions = Some((word(body)?, word(body + 4)?));
            }
            (SPA_FORMAT_VIDEO_MAX_FRAMERATE, SPA_TYPE_FRACTION) => {
                max_framerate = Some((word(body)?, word(body + 4)?));
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_LONG) => {
                modifier = Some(u64::from_ne_bytes(
                    pod.get(body..body + 8)?.try_into().ok()?,
                ));
            }
            // A modifier left to choose is still a DMA-BUF format.
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_CHOICE) => {
                modifier = Some(u64::from_ne_bytes(
                    pod.get(body + 16..body + 24)?.try_into().ok()?,
                ));
            }
            _ => {}
        }
        offset += 16 + value_size.div_ceil(8) * 8;
    }
    let (width, height) = dimensions?;
    Some(Format {
        spa_format,
        layout: layout?,
        width,
        height,
        max_framerate,
        modifier,
    })
}

/// State the PipeWire thread shares with the stream's owner.
struct Callbacks {
    api: &'static Api,
    thread_loop: *mut Opaque,
    stream: *mut Opaque,
    /// Takes the frames; none for a stream read only for its cursor.
    sink: Option<FrameSink>,
    format: Mutex<Option<Format>>,
    /// The pointer's shape, from the cursor metadata.
    cursor: Arc<Mutex<CursorShape>>,
    shapes: Mutex<ThemeShapes>,
    pacing: Mutex<Pacing>,
    /// A frame was held, or the stream is stopping.
    held_changed: Condvar,
    ended: Mutex<Option<String>>,
    stopped: AtomicBool,
    /// What the formats are offered for, to offer them again.
    frames_per_second: u32,
    size: Option<(u32, u32)>,
    /// Takes DMA-BUF frames, when the encoder converts on the GPU.
    gpu: Option<GpuFrames>,
    /// Set once a DMA-BUF could not be imported: only shared memory is
    /// offered from then on.
    dmabuf_failed: AtomicBool,
    /// Waits for frames to be drawn, when explicit sync can be used.
    timelines: Option<TimelineDevice>,
    /// Set once waiting for a frame failed, to log it once.
    sync_failed: AtomicBool,
}

/// Frames paced to the stream's rate.
struct Pacing {
    pacer: FramePacer,
    /// The newest frame that came too soon after the last converted one,
    /// dequeued until it is converted or a newer frame replaces it, and
    /// when it may be converted.
    held: Option<(*mut PwBuffer, Instant)>,
}

/// The stream's callbacks, for the thread that converts held frames.
struct HeldFrames(*const Callbacks);

// SAFETY: the callbacks outlive the thread, which `Stream`'s drop joins
// first, and the thread touches the stream only under the loop's lock.
unsafe impl Send for HeldFrames {}

impl Callbacks {
    /// The formats to offer now.
    fn offered_formats(&self) -> Vec<Vec<u8>> {
        let dmabuf = self
            .gpu
            .as_ref()
            .filter(|_| !self.dmabuf_failed.load(Ordering::SeqCst))
            .map(|gpu| &*gpu.formats);
        enum_formats(self.frames_per_second, self.size, dmabuf)
    }

    /// Offers `formats`, first `first` if given, which renegotiates the
    /// format.
    ///
    /// # Safety
    ///
    /// Called on the PipeWire thread, or holding the loop's lock.
    unsafe fn offer(&self, first: Option<Vec<u8>>) {
        let pods: Vec<Vec<u8>> = first.into_iter().chain(self.offered_formats()).collect();
        let mut params: Vec<*const c_void> = pods
            .iter()
            .map(|pod| pod.as_ptr().cast::<c_void>())
            .collect();
        // SAFETY: the stream is live; the pods outlive the call, which
        // copies them.
        unsafe {
            (self.api.stream_update_params)(self.stream, params.as_mut_ptr(), params.len() as u32)
        };
    }

    /// Returns a buffer to the stream, telling a compositor that asked when
    /// it is no longer read.
    ///
    /// # Safety
    ///
    /// Called on the PipeWire thread, or holding the loop's lock, with a
    /// buffer dequeued from the stream.
    unsafe fn requeue(&self, buffer: *mut PwBuffer) {
        // SAFETY: a dequeued buffer stays valid until it is queued again.
        if let Some(sync) = unsafe { explicit_sync(&*buffer) }
            && let Some(device) = &self.timelines
        {
            // SAFETY: the metadata is the dequeued buffer's, written by one
            // side at a time.
            let release_point = unsafe {
                (*sync.points).flags &= !SPA_META_SYNC_TIMELINE_UNSCHEDULED_RELEASE;
                (*sync.points).release_point
            };
            // A buffer without a frame may carry the last one's point, which
            // was reached then.
            if release_point != 0
                && let Err(error) = device.signal(sync.release, release_point)
            {
                self.sync_failure(&format!("could not release a frame: {error}"));
            }
        }
        // SAFETY: as this function's.
        unsafe { (self.api.stream_queue_buffer)(self.stream, buffer) };
    }

    /// Waits until the compositor has drawn a buffer's frame, if it says
    /// when it has.
    ///
    /// # Safety
    ///
    /// `buffer` must be dequeued from the stream.
    unsafe fn wait_until_drawn(&self, buffer: &PwBuffer) {
        // SAFETY: as this function's.
        let Some(sync) = (unsafe { explicit_sync(buffer) }) else {
            return;
        };
        let Some(device) = &self.timelines else {
            return;
        };
        // SAFETY: the metadata is the dequeued buffer's.
        let acquire_point = unsafe { (*sync.points).acquire_point };
        match device.wait(sync.acquire, acquire_point, DRAWING_TIMEOUT) {
            Ok(true) => {}
            Ok(false) => self.sync_failure("the compositor did not finish a frame in time"),
            Err(error) => self.sync_failure(&format!("could not wait for a frame: {error}")),
        }
    }

    fn sync_failure(&self, reason: &str) {
        if !self.sync_failed.swap(true, Ordering::SeqCst) {
            tracing::warn!(reason, "the screencast's explicit sync failed");
        }
    }

    /// Takes a held frame back from the pacer without converting it,
    /// returning it to the stream.
    ///
    /// # Safety
    ///
    /// Called on the PipeWire thread, or holding the loop's lock.
    unsafe fn release_held(&self) {
        let held = self
            .pacing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held
            .take();
        if let Some((buffer, _)) = held {
            // SAFETY: the held buffer was dequeued from this stream.
            unsafe { self.requeue(buffer) };
        }
    }
}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    error: *const c_char,
) {
    // SAFETY: `data` is the Callbacks this listener was added with.
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    if callbacks.stopped.load(Ordering::SeqCst) {
        return;
    }
    let reason = match state {
        PW_STREAM_STATE_ERROR if !error.is_null() => {
            // SAFETY: PipeWire passes a NUL-terminated message.
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        }
        PW_STREAM_STATE_ERROR => "the PipeWire stream failed".to_owned(),
        PW_STREAM_STATE_UNCONNECTED => "the compositor ended the screencast".to_owned(),
        _ => return,
    };
    *callbacks.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `data` is the Callbacks this listener was added with.
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    // SAFETY: a pod starts with its body's size.
    let size = unsafe { *param.cast::<u32>() } as usize + 8;
    // SAFETY: the pod is `size` bytes long.
    let pod = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), size) };
    let format = parse_format(pod);
    // A frame held in the old format is not converted in the new one.
    // SAFETY: called on the PipeWire thread.
    unsafe { callbacks.release_held() };
    if let Some(format) = format
        && let Some(modifiers) = unfixed_modifiers(pod)
    {
        // The compositor left the modifier to the stream: take the first,
        // its preference, and offer that alone ahead of the rest.
        tracing::info!(?modifiers, "choosing the screencast's DMA-BUF modifier");
        *callbacks.format.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let fixed = format_pod(
            callbacks.frames_per_second,
            callbacks.size,
            Some(DmaBufOffer {
                spa_format: format.spa_format,
                modifiers: &modifiers[..1],
            }),
        );
        // SAFETY: called on the PipeWire thread.
        unsafe { callbacks.offer(Some(fixed)) };
        return;
    }
    // A compositor that does not name the maximum it settled on may send
    // more, which is paced here instead.
    let max_framerate = format.and_then(|format| format.max_framerate);
    tracing::info!(?format, ?max_framerate, "the screencast's format is set");
    *callbacks.format.lock().unwrap_or_else(|e| e.into_inner()) = format;
    let dmabuf = format.is_some_and(|format| format.modifier.is_some());
    let count = callbacks.sink.is_none().then_some(CURSOR_BUFFERS);
    let mut pods = vec![buffers(dmabuf, count), cursor_meta()];
    // A stream read only for its cursor never looks at the frames.
    if dmabuf && callbacks.sink.is_some() && callbacks.timelines.is_some() {
        // The first that the compositor can do is used.
        pods.insert(0, synced_buffers());
        pods.push(sync_timeline_meta());
    }
    let mut params: Vec<*const c_void> = pods
        .iter()
        .map(|pod| pod.as_ptr().cast::<c_void>())
        .collect();
    // SAFETY: called on the PipeWire thread with a live stream; the pods
    // outlive the call, which copies them.
    unsafe {
        (callbacks.api.stream_update_params)(
            callbacks.stream,
            params.as_mut_ptr(),
            params.len() as u32,
        )
    };
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    // SAFETY: `data` is the Callbacks this listener was added with.
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    let api = callbacks.api;
    // Only the newest frame is wanted; older buffers go straight back.
    let mut newest: *mut PwBuffer = std::ptr::null_mut();
    loop {
        // SAFETY: called on the PipeWire thread with a live stream.
        let buffer = unsafe { (api.stream_dequeue_buffer)(callbacks.stream) };
        if buffer.is_null() {
            break;
        }
        // Each buffer may carry a new cursor, even one not delivered.
        // SAFETY: a dequeued buffer stays valid until it is queued again.
        unsafe { read_cursor(callbacks, &*buffer) };
        // SAFETY: as above.
        if callbacks.sink.is_none() || unsafe { frame_data(&*buffer) }.is_none() {
            // Only the cursor's metadata, which must not replace a frame.
            // SAFETY: the buffer was dequeued from this stream.
            unsafe { callbacks.requeue(buffer) };
            continue;
        }
        if !newest.is_null() {
            // SAFETY: the buffer was dequeued from this stream.
            unsafe { callbacks.requeue(newest) };
        }
        newest = buffer;
    }
    if newest.is_null() {
        return;
    }
    let mut pacing = callbacks.pacing.lock().unwrap_or_else(|e| e.into_inner());
    let admit = pacing.pacer.admit(Instant::now());
    let replaced = match admit {
        Admit::Now => pacing.held.take(),
        Admit::At(at) => pacing.held.replace((newest, at)),
    };
    drop(pacing);
    if let Some((older, _)) = replaced {
        // SAFETY: the held buffer was dequeued from this stream.
        unsafe { callbacks.requeue(older) };
    }
    match admit {
        Admit::Now => {
            // SAFETY: a dequeued buffer stays valid until it is queued again.
            unsafe { deliver(callbacks, &*newest) };
            // SAFETY: as above.
            unsafe { callbacks.requeue(newest) };
        }
        Admit::At(_) => callbacks.held_changed.notify_one(),
    }
}

unsafe extern "C" fn on_remove_buffer(data: *mut c_void, buffer: *mut PwBuffer) {
    // SAFETY: `data` is the Callbacks this listener was added with.
    let callbacks = unsafe { &*data.cast::<Callbacks>() };
    let mut pacing = callbacks.pacing.lock().unwrap_or_else(|e| e.into_inner());
    if pacing.held.is_some_and(|(held, _)| held == buffer) {
        pacing.held = None;
    }
}

/// Converts each held frame when the pacer lets it through, unless a newer
/// frame came first, until the stream stops.
fn convert_held_frames(callbacks: &Callbacks) {
    let api = callbacks.api;
    let mut pacing = callbacks.pacing.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if callbacks.stopped.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        match pacing.held {
            None => {
                pacing = callbacks
                    .held_changed
                    .wait(pacing)
                    .unwrap_or_else(|e| e.into_inner());
            }
            Some((_, at)) if at > now => {
                pacing = callbacks
                    .held_changed
                    .wait_timeout(pacing, at - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            Some(_) => {
                // The loop's lock comes before the pacing lock, as on the
                // PipeWire thread.
                drop(pacing);
                // SAFETY: the loop lives until this thread is joined.
                unsafe { (api.thread_loop_lock)(callbacks.thread_loop) };
                let ready = {
                    let mut pacing = callbacks.pacing.lock().unwrap_or_else(|e| e.into_inner());
                    match pacing.held {
                        // A newer frame may have been converted or held
                        // meanwhile.
                        Some((buffer, at)) if at <= Instant::now() => {
                            match pacing.pacer.admit(Instant::now()) {
                                Admit::Now => {
                                    pacing.held = None;
                                    Some(buffer)
                                }
                                Admit::At(at) => {
                                    pacing.held = Some((buffer, at));
                                    None
                                }
                            }
                        }
                        _ => None,
                    }
                };
                if let Some(buffer) = ready {
                    // SAFETY: holding the loop's lock, the held buffer is
                    // still dequeued from the live stream.
                    unsafe {
                        deliver(callbacks, &*buffer);
                        callbacks.requeue(buffer);
                    }
                }
                // SAFETY: locked above.
                unsafe { (api.thread_loop_unlock)(callbacks.thread_loop) };
                pacing = callbacks.pacing.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

/// Names the cursor in a buffer's metadata, when it carries a new image.
///
/// # Safety
///
/// `buffer` must be dequeued from the stream.
unsafe fn read_cursor(callbacks: &Callbacks, buffer: &PwBuffer) {
    // SAFETY: a dequeued buffer has a valid spa_buffer.
    let spa = unsafe { &*buffer.buffer };
    if spa.metas.is_null() {
        return;
    }
    // SAFETY: the buffer has `meta_count` metadata entries.
    let metas = unsafe { std::slice::from_raw_parts(spa.metas, spa.meta_count as usize) };
    let Some(meta) = metas.iter().find(|meta| {
        meta.kind == SPA_META_CURSOR
            && !meta.data.is_null()
            && meta.size as usize >= std::mem::size_of::<SpaMetaCursor>()
    }) else {
        return;
    };
    // SAFETY: the metadata holds `size` bytes, at least a cursor's.
    let bytes = unsafe { std::slice::from_raw_parts(meta.data.cast::<u8>(), meta.size as usize) };
    if let Some(shape) = cursor_image(bytes, |width, height, alpha| {
        callbacks
            .shapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .classify(width, height, alpha)
    }) {
        *callbacks.cursor.lock().unwrap_or_else(|e| e.into_inner()) = shape;
    }
}

/// The shape `classify` names a cursor metadata's new image, if it has one:
/// its width, height and the alpha of each pixel.
fn cursor_image(
    meta: &[u8],
    classify: impl FnOnce(usize, usize, &[u8]) -> CursorShape,
) -> Option<CursorShape> {
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(
            meta.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    // An ID of 0 carries nothing new.
    if word(std::mem::offset_of!(SpaMetaCursor, id))? == 0 {
        return None;
    }
    let bitmap = word(std::mem::offset_of!(SpaMetaCursor, bitmap_offset))? as usize;
    if bitmap < std::mem::size_of::<SpaMetaCursor>() {
        return None;
    }
    let field = |name: usize| word(bitmap + name);
    let format = field(std::mem::offset_of!(SpaMetaBitmap, format))?;
    let width = field(std::mem::offset_of!(SpaMetaBitmap, size))? as usize;
    let height = field(std::mem::offset_of!(SpaMetaBitmap, size) + 4)? as usize;
    let stride = field(std::mem::offset_of!(SpaMetaBitmap, stride))? as i32;
    let pixels = field(std::mem::offset_of!(SpaMetaBitmap, offset))? as usize;
    // Which byte of a pixel is alpha. Formats without alpha can't be named.
    let alpha = match format {
        SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_BGRA => 3,
        SPA_VIDEO_FORMAT_ARGB | SPA_VIDEO_FORMAT_ABGR => 0,
        _ => return None,
    };
    // An offset of 0 is an invisible cursor, which keeps its last shape.
    if pixels < std::mem::size_of::<SpaMetaBitmap>()
        || width == 0
        || height == 0
        || width > LARGEST_CURSOR as usize
        || height > LARGEST_CURSOR as usize
    {
        return None;
    }
    let stride = if stride > 0 {
        stride as usize
    } else {
        width * 4
    };
    let start = bitmap + pixels;
    let end = start + stride * (height - 1) + width * 4;
    let image = meta.get(start..end)?;
    let mask: Vec<u8> = (0..height)
        .flat_map(|row| (0..width).map(move |column| row * stride + column * 4 + alpha))
        .map(|index| image[index])
        .collect();
    Some(classify(width, height, &mask))
}

/// A buffer's frame: its mapped data and the chunk describing it, or `None`
/// for a buffer without one.
///
/// # Safety
///
/// `buffer` must be dequeued from the stream.
unsafe fn frame_data(buffer: &PwBuffer) -> Option<(&SpaData, &SpaChunk)> {
    // SAFETY: a dequeued buffer has a valid spa_buffer.
    let spa = unsafe { &*buffer.buffer };
    if spa.data_count == 0 || spa.datas.is_null() {
        return None;
    }
    // SAFETY: there is at least one data entry.
    let data = unsafe { &*spa.datas };
    // A DMA-BUF is not mapped; its descriptor is the frame.
    if data.chunk.is_null() || (data.kind != SPA_DATA_DMABUF && data.data.is_null()) {
        return None;
    }
    // SAFETY: the chunk belongs to the data entry.
    let chunk = unsafe { &*data.chunk };
    // An empty chunk updates only the cursor metadata.
    if chunk.size == 0 || chunk.flags & SPA_CHUNK_FLAG_CORRUPTED != 0 {
        return None;
    }
    Some((data, chunk))
}

/// A buffer's part in explicit sync.
struct ExplicitSync<'a> {
    points: *mut SpaMetaSyncTimeline,
    acquire: BorrowedFd<'a>,
    release: BorrowedFd<'a>,
}

/// The timelines a buffer comes with, if the compositor syncs explicitly:
/// its last two data entries.
///
/// # Safety
///
/// `buffer` must be dequeued from the stream.
unsafe fn explicit_sync(buffer: &PwBuffer) -> Option<ExplicitSync<'_>> {
    // SAFETY: a dequeued buffer has a valid spa_buffer.
    let spa = unsafe { &*buffer.buffer };
    if spa.metas.is_null() || spa.datas.is_null() {
        return None;
    }
    // SAFETY: the buffer has `meta_count` metadata entries.
    let metas = unsafe { std::slice::from_raw_parts(spa.metas, spa.meta_count as usize) };
    let points = metas.iter().find(|meta| {
        meta.kind == SPA_META_SYNC_TIMELINE
            && !meta.data.is_null()
            && meta.size as usize >= std::mem::size_of::<SpaMetaSyncTimeline>()
    })?;
    // SAFETY: the buffer has `data_count` data entries.
    let datas = unsafe { std::slice::from_raw_parts(spa.datas, spa.data_count as usize) };
    let [_, .., acquire, release] = datas else {
        return None;
    };
    let timeline = |data: &SpaData| {
        // SAFETY: the descriptor stays open while the buffer is dequeued.
        (data.kind == SPA_DATA_SYNCOBJ && data.fd >= 0)
            .then(|| unsafe { BorrowedFd::borrow_raw(data.fd as c_int) })
    };
    Some(ExplicitSync {
        points: points.data.cast(),
        acquire: timeline(acquire)?,
        release: timeline(release)?,
    })
}

/// Sends a buffer's frame to the sink.
///
/// # Safety
///
/// `buffer` must be dequeued from the stream and mapped.
unsafe fn deliver(callbacks: &Callbacks, buffer: &PwBuffer) {
    let Some(format) = *callbacks.format.lock().unwrap_or_else(|e| e.into_inner()) else {
        return;
    };
    let Format {
        layout,
        width,
        height,
        ..
    } = format;
    // SAFETY: as this function's.
    let Some((data, chunk)) = (unsafe { frame_data(buffer) }) else {
        return;
    };
    if let Some(modifier) = format.modifier {
        // SAFETY: as this function's.
        unsafe { deliver_dmabuf(callbacks, buffer, &format, modifier) };
        return;
    }
    if data.data.is_null() {
        return;
    }
    let stride = if chunk.stride > 0 {
        chunk.stride as usize
    } else {
        width as usize * 4
    };
    let offset = (chunk.offset % data.max_size.max(1)) as usize;
    let length = (data.max_size as usize).saturating_sub(offset);
    // SAFETY: MAP_BUFFERS mapped `max_size` bytes at `data`.
    let bytes = unsafe { std::slice::from_raw_parts(data.data.cast::<u8>().add(offset), length) };
    let Some(sink) = &callbacks.sink else {
        return;
    };
    sink(&RawFrame {
        data: bytes,
        width,
        height,
        stride,
        layout,
        timestamp_us: crate::remote::linux::monotonic_timestamp_us(),
    });
}

/// Sends a buffer's DMA-BUF frame to the GPU's sink. One it can't import
/// sends the stream back to shared memory.
///
/// # Safety
///
/// `buffer` must be dequeued from the stream, which must be live.
unsafe fn deliver_dmabuf(callbacks: &Callbacks, buffer: &PwBuffer, format: &Format, modifier: u64) {
    let Some(gpu) = &callbacks.gpu else {
        return;
    };
    let Some(fourcc) = drm_format_of(format.spa_format) else {
        return;
    };
    // SAFETY: a dequeued buffer has a valid spa_buffer.
    let spa = unsafe { &*buffer.buffer };
    // SAFETY: the buffer has `data_count` data entries.
    let datas = unsafe { std::slice::from_raw_parts(spa.datas, spa.data_count as usize) };
    let mut planes = Vec::with_capacity(datas.len().min(4));
    let planes_only = datas.iter().filter(|data| data.kind != SPA_DATA_SYNCOBJ);
    for data in planes_only.take(4) {
        if data.kind != SPA_DATA_DMABUF || data.chunk.is_null() || data.fd < 0 {
            return;
        }
        // SAFETY: the chunk belongs to the data entry.
        let chunk = unsafe { &*data.chunk };
        planes.push(DmaBufPlane {
            // SAFETY: the descriptor stays open while the buffer is
            // dequeued, which outlasts the sink's call.
            fd: unsafe { BorrowedFd::borrow_raw(data.fd as c_int) },
            offset: chunk.offset,
            stride: chunk.stride.max(0) as u32,
        });
    }
    // SAFETY: as this function's.
    unsafe { callbacks.wait_until_drawn(buffer) };
    let frame = DmaBufFrame {
        fourcc,
        modifier,
        width: format.width,
        height: format.height,
        planes: &planes,
        timestamp_us: crate::remote::linux::monotonic_timestamp_us(),
    };
    if !(gpu.sink)(&frame) && !callbacks.dmabuf_failed.swap(true, Ordering::SeqCst) {
        tracing::warn!(
            fourcc = format_args!("{fourcc:#x}"),
            modifier = format_args!("{modifier:#x}"),
            "the encoder could not import the screencast's DMA-BUFs; asking for frames in shared memory"
        );
        // SAFETY: as this function's.
        unsafe { callbacks.offer(None) };
    }
}

/// A connected screencast stream; it stops when dropped.
pub(crate) struct Stream {
    api: &'static Api,
    thread_loop: *mut Opaque,
    context: *mut Opaque,
    core: *mut Opaque,
    stream: *mut Opaque,
    _hook: Box<SpaHook>,
    callbacks: Box<Callbacks>,
    _events: Box<StreamEvents>,
    /// Converts held frames when their time comes.
    held_frames: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: every PipeWire call after setup happens under the thread loop's
// lock, from whichever thread owns the stream.
unsafe impl Send for Stream {}

impl Stream {
    /// Connects to screencast node `node`, through `fd` when a portal handed
    /// one out, or to the session's PipeWire daemon. `cursor` follows the
    /// pointer's shape when the compositor sends it as metadata. With `gpu`,
    /// frames come as DMA-BUFs where the compositor can allocate them, to
    /// `gpu`'s sink instead of `sink`. Frames are
    /// converted at most `frames_per_second` times a second, and no more
    /// often than the encoder takes them. With `size`, frames must have that
    /// size, as for a virtual monitor the stream creates.
    pub(crate) fn connect(
        fd: Option<c_int>,
        node: u32,
        size: Option<(u32, u32)>,
        frames_per_second: u32,
        sink: FrameSink,
        gpu: Option<GpuFrames>,
        cursor: Arc<Mutex<CursorShape>>,
    ) -> anyhow::Result<Self> {
        Self::open(fd, node, size, frames_per_second, Some(sink), gpu, cursor)
    }

    /// Connects to screencast node `node` of the session's PipeWire daemon
    /// only for the pointer's shape, which `cursor` follows. With `gpu`, the
    /// frames that come with it stay in GPU memory; nothing reads them.
    pub(crate) fn connect_cursor(
        node: u32,
        gpu: Option<GpuFrames>,
        cursor: Arc<Mutex<CursorShape>>,
    ) -> anyhow::Result<Self> {
        Self::open(
            None,
            node,
            None,
            CURSOR_UPDATES_PER_SECOND,
            None,
            gpu,
            cursor,
        )
    }

    fn open(
        fd: Option<c_int>,
        node: u32,
        size: Option<(u32, u32)>,
        frames_per_second: u32,
        sink: Option<FrameSink>,
        gpu: Option<GpuFrames>,
        cursor: Arc<Mutex<CursorShape>>,
    ) -> anyhow::Result<Self> {
        let api = api()?;
        let frames_per_second = frames_per_second.clamp(1, MAX_FRAMES_PER_SECOND);
        let timelines = gpu.as_ref().and_then(|_| TimelineDevice::open());
        // SAFETY: the calls follow PipeWire's documented setup order; every
        // pointer is checked before it is used.
        unsafe {
            let thread_loop = (api.thread_loop_new)(c"meshrmm-pipewire".as_ptr(), std::ptr::null());
            if thread_loop.is_null() {
                bail!("could not create a PipeWire loop");
            }
            let context = (api.context_new)(
                (api.thread_loop_get_loop)(thread_loop),
                std::ptr::null_mut(),
                0,
            );
            if context.is_null() {
                (api.thread_loop_destroy)(thread_loop);
                bail!("could not create a PipeWire context");
            }
            if (api.thread_loop_start)(thread_loop) < 0 {
                (api.context_destroy)(context);
                (api.thread_loop_destroy)(thread_loop);
                bail!("could not start the PipeWire loop");
            }
            (api.thread_loop_lock)(thread_loop);
            let core = match fd {
                Some(fd) => (api.context_connect_fd)(context, fd, std::ptr::null_mut(), 0),
                None => (api.context_connect)(context, std::ptr::null_mut(), 0),
            };
            let mut stream = Self {
                api,
                thread_loop,
                context,
                core,
                stream: std::ptr::null_mut(),
                _hook: Box::new(std::mem::zeroed()),
                callbacks: Box::new(Callbacks {
                    api,
                    thread_loop,
                    stream: std::ptr::null_mut(),
                    sink,
                    format: Mutex::new(None),
                    cursor,
                    shapes: Mutex::default(),
                    pacing: Mutex::new(Pacing {
                        pacer: FramePacer::new(frames_per_second),
                        held: None,
                    }),
                    held_changed: Condvar::new(),
                    ended: Mutex::new(None),
                    stopped: AtomicBool::new(false),
                    frames_per_second,
                    size,
                    gpu,
                    dmabuf_failed: AtomicBool::new(false),
                    timelines,
                    sync_failed: AtomicBool::new(false),
                }),
                _events: Box::new(StreamEvents {
                    version: PW_VERSION_STREAM_EVENTS,
                    destroy: None,
                    state_changed: Some(on_state_changed),
                    control_info: None,
                    io_changed: None,
                    param_changed: Some(on_param_changed),
                    add_buffer: None,
                    remove_buffer: Some(on_remove_buffer),
                    process: Some(on_process),
                    drained: None,
                    command: None,
                    trigger_done: None,
                }),
                held_frames: None,
            };
            if core.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                bail!("could not connect to PipeWire");
            }
            let properties = (api.properties_new_string)(
                c"media.type=Video media.category=Capture media.role=Screen".as_ptr(),
            );
            stream.stream = (api.stream_new)(core, c"MeshRMM screen capture".as_ptr(), properties);
            if stream.stream.is_null() {
                (api.thread_loop_unlock)(thread_loop);
                bail!("could not create a PipeWire stream");
            }
            stream.callbacks.stream = stream.stream;
            (api.stream_add_listener)(
                stream.stream,
                &raw mut *stream._hook,
                &raw const *stream._events,
                (&raw const *stream.callbacks).cast_mut().cast(),
            );
            let formats = stream.callbacks.offered_formats();
            let mut params: Vec<*const c_void> = formats
                .iter()
                .map(|format| format.as_ptr().cast::<c_void>())
                .collect();
            let result = (api.stream_connect)(
                stream.stream,
                PW_DIRECTION_INPUT,
                node,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                params.as_mut_ptr(),
                params.len() as u32,
            );
            (api.thread_loop_unlock)(thread_loop);
            if result < 0 {
                bail!("could not connect to the screencast's PipeWire node ({result})");
            }
            let callbacks = HeldFrames(&raw const *stream.callbacks);
            stream.held_frames = Some(
                std::thread::Builder::new()
                    .name("meshrmm-pipewire-pace".into())
                    .spawn(move || {
                        // The whole wrapper moves here, not its pointer.
                        let callbacks = callbacks;
                        // See `HeldFrames` for why the callbacks are alive.
                        convert_held_frames(&*callbacks.0)
                    })
                    .context("could not start pacing the screencast")?,
            );
            Ok(stream)
        }
    }

    /// Why the stream stopped, once it has.
    pub(crate) fn ended(&self) -> Option<String> {
        self.callbacks
            .ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let api = self.api;
        self.callbacks.stopped.store(true, Ordering::SeqCst);
        // Taking the pacing lock orders the store before the thread's next
        // check, so the wakeup is not missed.
        drop(
            self.callbacks
                .pacing
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        self.callbacks.held_changed.notify_all();
        if let Some(thread) = self.held_frames.take() {
            let _ = thread.join();
        }
        // SAFETY: tearing down in the reverse order of setup, holding the
        // loop's lock for the objects it runs.
        unsafe {
            (api.thread_loop_lock)(self.thread_loop);
            if !self.stream.is_null() {
                self.callbacks.release_held();
                (api.stream_disconnect)(self.stream);
                (api.stream_destroy)(self.stream);
            }
            if !self.core.is_null() {
                (api.core_disconnect)(self.core);
            }
            (api.thread_loop_unlock)(self.thread_loop);
            (api.thread_loop_stop)(self.thread_loop);
            (api.context_destroy)(self.context);
            (api.thread_loop_destroy)(self.thread_loop);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;

    #[test]
    fn the_offered_format_is_a_well_formed_pod() {
        let pod = enum_format(30, None);
        assert_eq!(pod.len() % 8, 0);
        let size = u32::from_ne_bytes(pod[..4].try_into().unwrap()) as usize;
        assert_eq!(size + 8, pod.len());
        assert_eq!(
            u32::from_ne_bytes(pod[4..8].try_into().unwrap()),
            SPA_TYPE_OBJECT
        );
    }

    /// The property `key` of an object pod: its flags and value pod.
    fn property_of(pod: &[u8], key: u32) -> Option<&[u8]> {
        let word = |offset: usize| u32::from_ne_bytes(pod[offset..offset + 4].try_into().unwrap());
        let mut offset = 16;
        while offset + 16 <= pod.len() {
            let size = 16 + (word(offset + 8) as usize).div_ceil(8) * 8;
            if word(offset) == key {
                return Some(&pod[offset + 4..offset + size]);
            }
            offset += size;
        }
        None
    }

    #[test]
    fn the_offered_format_asks_for_at_most_the_stream_rate() {
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        // A variable rate, a frame for each change.
        let pod = enum_format(24, None);
        assert_eq!(
            property_of(&pod, SPA_FORMAT_VIDEO_FRAMERATE),
            Some(
                &words(&[
                    0,
                    40,
                    SPA_TYPE_CHOICE,
                    SPA_CHOICE_RANGE,
                    0,
                    8,
                    SPA_TYPE_FRACTION,
                    0,
                    1,
                    0,
                    1,
                    1000,
                    1
                ])[..]
            )
        );
        // A maximum of 24/1, from 1/1 to 24/1, as gnome-remote-desktop asks
        // Mutter and KWin.
        assert_eq!(
            property_of(&pod, SPA_FORMAT_VIDEO_MAX_FRAMERATE),
            Some(
                &words(&[
                    0,
                    40,
                    SPA_TYPE_CHOICE,
                    SPA_CHOICE_RANGE,
                    0,
                    8,
                    SPA_TYPE_FRACTION,
                    24,
                    1,
                    1,
                    1,
                    24,
                    1
                ])[..]
            )
        );
    }

    #[test]
    fn a_virtual_monitor_is_offered_one_size() {
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        // A range: its default, minimum and maximum.
        let range = |sizes: [u32; 6]| {
            let mut pod = vec![0, 40, SPA_TYPE_CHOICE, SPA_CHOICE_RANGE, 0, 8];
            pod.push(SPA_TYPE_RECTANGLE);
            pod.extend(sizes);
            words(&pod)
        };
        let any = enum_format(30, None);
        assert_eq!(
            property_of(&any, SPA_FORMAT_VIDEO_SIZE),
            Some(&range([1920, 1080, 1, 1, 8192, 8192])[..])
        );
        let virtual_monitor = enum_format(30, Some((1366, 768)));
        assert_eq!(
            property_of(&virtual_monitor, SPA_FORMAT_VIDEO_SIZE),
            Some(&range([1366, 768, 1366, 768, 1366, 768])[..])
        );
    }

    #[test]
    fn reads_the_negotiated_format() {
        let mut pod = PodWriter::default();
        pod.object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, |pod| {
            pod.property(SPA_FORMAT_MEDIA_TYPE);
            pod.id(SPA_MEDIA_TYPE_VIDEO);
            pod.property(SPA_FORMAT_VIDEO_FORMAT);
            pod.id(SPA_VIDEO_FORMAT_RGBX);
            pod.property(SPA_FORMAT_VIDEO_SIZE);
            pod.u32(8);
            pod.u32(SPA_TYPE_RECTANGLE);
            pod.u32(2560);
            pod.u32(1440);
            pod.property(SPA_FORMAT_VIDEO_FRAMERATE);
            pod.choice(SPA_CHOICE_NONE, SPA_TYPE_FRACTION, 8, &[&[0, 1]]);
            pod.property(SPA_FORMAT_VIDEO_MAX_FRAMERATE);
            pod.choice(SPA_CHOICE_NONE, SPA_TYPE_FRACTION, 8, &[&[30, 1]]);
        });
        assert_eq!(
            parse_format(&pod.0),
            Some(Format {
                spa_format: SPA_VIDEO_FORMAT_RGBX,
                layout: PixelLayout::Rgbx,
                width: 2560,
                height: 1440,
                max_framerate: Some((30, 1)),
                modifier: None,
            })
        );
        assert_eq!(parse_format(&buffers(false, None)), None);
    }

    #[test]
    fn offers_gpu_formats_before_shared_memory() {
        use crate::remote::linux::dmabuf::{DRM_FORMAT_MOD_INVALID, DmaBufFormat};

        const TILED: u64 = 0x0300_0000_0606_0010;
        const OTHER_TILED: u64 = 0x0300_0000_0606_0014;
        let formats = [
            DmaBufFormat {
                fourcc: DRM_FORMAT_XRGB8888,
                modifiers: vec![TILED, OTHER_TILED],
            },
            DmaBufFormat {
                fourcc: DRM_FORMAT_ABGR8888,
                modifiers: vec![DRM_FORMAT_MOD_INVALID],
            },
            // Imports nothing, and a format PipeWire has no name for.
            DmaBufFormat {
                fourcc: DRM_FORMAT_RGBX8888,
                modifiers: Vec::new(),
            },
            DmaBufFormat {
                fourcc: u32::from_le_bytes(*b"NV12"),
                modifiers: vec![TILED],
            },
        ];
        let pods = enum_formats(30, None, Some(&formats));
        assert_eq!(pods.len(), 3);
        for pod in &pods {
            let size = u32::from_ne_bytes(pod[..4].try_into().unwrap()) as usize;
            assert_eq!(size + 8, pod.len());
        }
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        let halves = |value: u64| [value as u32, (value >> 32) as u32];
        // Several modifiers: an enumeration, its default first, for the
        // stream to choose from.
        let mut choice = vec![
            SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
            16 + 3 * 8,
            SPA_TYPE_CHOICE,
            SPA_CHOICE_ENUM,
            0,
            8,
            SPA_TYPE_LONG,
        ];
        for modifier in [TILED, TILED, OTHER_TILED] {
            choice.extend(halves(modifier));
        }
        assert_eq!(
            property_of(&pods[0], SPA_FORMAT_VIDEO_MODIFIER),
            Some(&words(&choice)[..])
        );
        assert_eq!(
            property_of(&pods[0], SPA_FORMAT_VIDEO_FORMAT),
            Some(&words(&[0, 4, SPA_TYPE_ID, SPA_VIDEO_FORMAT_BGRX, 0])[..])
        );
        assert_eq!(unfixed_modifiers(&pods[0]), Some(vec![TILED, OTHER_TILED]));
        // One modifier: fixed.
        let mut fixed = vec![SPA_POD_PROP_FLAG_MANDATORY, 8, SPA_TYPE_LONG];
        fixed.extend(halves(DRM_FORMAT_MOD_INVALID));
        assert_eq!(
            property_of(&pods[1], SPA_FORMAT_VIDEO_MODIFIER),
            Some(&words(&fixed)[..])
        );
        assert_eq!(unfixed_modifiers(&pods[1]), None);
        // Shared memory, last, names no modifier.
        assert_eq!(pods[2], enum_format(30, None));
        assert_eq!(property_of(&pods[2], SPA_FORMAT_VIDEO_MODIFIER), None);
        assert_eq!(enum_formats(30, None, None), vec![enum_format(30, None)]);
    }

    #[test]
    fn reads_a_negotiated_format_in_gpu_memory() {
        const TILED: u64 = 0x0300_0000_0606_0010;
        let mut pod = PodWriter::default();
        pod.object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, |pod| {
            pod.property(SPA_FORMAT_VIDEO_FORMAT);
            pod.id(SPA_VIDEO_FORMAT_BGRX);
            pod.property_with(SPA_FORMAT_VIDEO_MODIFIER, SPA_POD_PROP_FLAG_MANDATORY);
            pod.long(TILED);
            pod.property(SPA_FORMAT_VIDEO_SIZE);
            pod.u32(8);
            pod.u32(SPA_TYPE_RECTANGLE);
            pod.u32(1920);
            pod.u32(1080);
        });
        let format = parse_format(&pod.0).unwrap();
        assert_eq!(format.modifier, Some(TILED));
        assert_eq!(format.layout, PixelLayout::Bgrx);
        assert_eq!(drm_format_of(format.spa_format), Some(DRM_FORMAT_XRGB8888));
        assert_eq!(unfixed_modifiers(&pod.0), None);
    }

    #[test]
    fn spa_and_drm_formats_name_the_same_pixels() {
        for (spa, drm) in DRM_FORMATS {
            assert_eq!(spa_format_of(drm), Some(spa));
            assert_eq!(drm_format_of(spa), Some(drm));
        }
        // Blue, green, red, then padding in memory: BGRx to SPA, and
        // XRGB8888 to DRM, a little-endian word with blue lowest.
        assert_eq!(
            spa_format_of(DRM_FORMAT_XRGB8888),
            Some(SPA_VIDEO_FORMAT_BGRX)
        );
    }

    #[test]
    fn metadata_and_buffer_requests_are_well_formed_pods() {
        for pod in [
            cursor_meta(),
            sync_timeline_meta(),
            synced_buffers(),
            buffers(true, Some(3)),
        ] {
            assert_eq!(pod.len() % 8, 0);
            let size = u32::from_ne_bytes(pod[..4].try_into().unwrap()) as usize;
            assert_eq!(size + 8, pod.len());
        }
    }

    #[test]
    fn explicit_sync_is_a_must_for_buffers_with_timelines() {
        // Without the flag, a compositor without explicit sync would take
        // the request and send three planes.
        let pod = synced_buffers();
        let meta_type = property_of(&pod, SPA_PARAM_BUFFERS_META_TYPE).unwrap();
        assert_eq!(meta_type[..4], SPA_POD_PROP_FLAG_MANDATORY.to_ne_bytes());
        assert!(property_of(&buffers(true, None), SPA_PARAM_BUFFERS_META_TYPE).is_none());
    }

    #[test]
    fn finds_the_timelines_after_the_planes() {
        let data = |kind, fd| SpaData {
            kind,
            flags: 0,
            fd,
            map_offset: 0,
            max_size: 0,
            data: std::ptr::null_mut(),
            chunk: std::ptr::null_mut(),
        };
        let mut points = SpaMetaSyncTimeline {
            flags: 0,
            padding: 0,
            acquire_point: 7,
            release_point: 8,
        };
        let mut metas = [SpaMeta {
            kind: SPA_META_SYNC_TIMELINE,
            size: std::mem::size_of::<SpaMetaSyncTimeline>() as u32,
            data: (&raw mut points).cast(),
        }];
        let mut sync_of = |datas: &mut [SpaData]| {
            let mut spa = SpaBuffer {
                meta_count: 1,
                data_count: datas.len() as u32,
                metas: metas.as_mut_ptr(),
                datas: datas.as_mut_ptr(),
            };
            let buffer = PwBuffer {
                buffer: &raw mut spa,
                user_data: std::ptr::null_mut(),
                size: 0,
                requested: 0,
            };
            // SAFETY: the buffer and all it points to live through the call.
            unsafe { explicit_sync(&buffer) }
                .map(|sync| (sync.acquire.as_raw_fd(), sync.release.as_raw_fd()))
        };
        let plane = || data(SPA_DATA_DMABUF, 0);
        assert_eq!(
            sync_of(&mut [
                plane(),
                data(SPA_DATA_SYNCOBJ, 1),
                data(SPA_DATA_SYNCOBJ, 2)
            ]),
            Some((1, 2))
        );
        assert_eq!(sync_of(&mut [plane()]), None);
        assert_eq!(sync_of(&mut [plane(), plane(), plane()]), None);
        // The compositor could not make its timeline.
        assert_eq!(
            sync_of(&mut [
                plane(),
                data(SPA_DATA_SYNCOBJ, -1),
                data(SPA_DATA_SYNCOBJ, -1)
            ]),
            None
        );
    }

    /// Cursor metadata with a `width` by `height` RGBA image whose alpha is
    /// `alpha`.
    fn cursor_meta_bytes(id: u32, width: u32, height: u32, alpha: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for word in [id, 0, 10, 20, 1, 1, 28] {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        for word in [SPA_VIDEO_FORMAT_RGBA, width, height, width * 4, 20] {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        for &value in alpha {
            bytes.extend_from_slice(&[1, 2, 3, value]);
        }
        bytes
    }

    #[test]
    fn reads_the_alpha_of_a_new_cursor_image() {
        let alpha = [0, 255, 128, 7];
        let meta = cursor_meta_bytes(1, 2, 2, &alpha);
        let shape = cursor_image(&meta, |width, height, mask| {
            assert_eq!((width, height, mask), (2, 2, &alpha[..]));
            CursorShape::Text
        });
        assert_eq!(shape, Some(CursorShape::Text));
        // No new cursor, or an image cut short.
        let unnamed = |_: usize, _: usize, _: &[u8]| -> CursorShape { unreachable!() };
        assert_eq!(
            cursor_image(&cursor_meta_bytes(0, 2, 2, &alpha), unnamed),
            None
        );
        assert_eq!(cursor_image(&meta[..meta.len() - 1], unnamed), None);
        assert_eq!(cursor_image(&meta[..20], unnamed), None);
    }
}
