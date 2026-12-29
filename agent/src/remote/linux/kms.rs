//! The login screen's picture straight from the display controller, through
//! the kernel's DRM/KMS interface, for a login screen whose compositor won't
//! be captured: GNOME Shell inhibits Mutter's screencast at GDM's login
//! screen, and another compositor may offer no capture interface at all.
//!
//! Reading a framebuffer takes privilege: only root (`CAP_SYS_ADMIN`) or the
//! DRM master, the compositor, gets a handle to the buffer a CRTC scans out.
//! The root coordinator therefore does the reading and hands the login
//! screen's helper, which runs as the login screen's user, nothing but the
//! buffers that are on the screen: each request finds the buffer the CRTC
//! shows now (the compositor flips between buffers, so it changes from frame
//! to frame), exports it as a DMA-BUF, and passes the descriptor over a
//! socket of its own. It does so only while the helper's login screen holds
//! the console, so the helper is shown the login screen it already draws and
//! never a signed-in user's desktop. The helper converts the buffer as it
//! does any other DMA-BUF capture (on the GPU, or read back through EGL), or
//! maps it, when it is laid out linearly, and reads it on the CPU. The
//! pointer lives on a plane of its own; it is exported beside the screen
//! when the viewer wants it drawn in.
//!
//! Input needs nothing here: the coordinator's uinput keyboard and absolute
//! pointer reach the login screen like any other.
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// The variable that tells a login screen's helper which descriptor reaches
/// the coordinator's KMS reader.
pub(crate) const SOCKET_VARIABLE: &str = "MESHRMM_KMS_FD";
/// The descriptor a helper finds it on.
pub(crate) const HELPER_FD: i32 = 4;
/// The largest message either side sends.
const MESSAGE_SIZE: usize = 4096;
/// The most descriptors a reply carries: four planes and the pointer's.
const MAX_FDS: usize = 5;
/// How long a helper waits for the coordinator's answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// DRM format modifiers (`drm_fourcc.h`).
pub(crate) const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// What a login screen's helper asks the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Request {
    /// The displays the display controller lights.
    Outputs,
    /// The picture on the display on `connector`, or the first lit one.
    Frame {
        connector: Option<String>,
        /// Whether to export the pointer's plane too.
        cursor: bool,
        /// What the helper was last sent: the same buffers are not sent
        /// again.
        shown: Option<Shown>,
    },
}

/// The coordinator's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Reply {
    Outputs(Vec<Head>),
    /// The screen shows the buffers the helper was last sent.
    Unchanged,
    /// The display shows nothing: it is blanked, or not lit.
    Dark,
    /// The screen's buffer, whose planes' descriptors come with the reply,
    /// followed by the pointer's when there is one.
    Frame(FrameInfo),
    /// Not served: the login screen is not on the console, or the display
    /// controller could not be read.
    Refused(String),
}

/// A lit display: a connected connector and the CRTC that drives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Head {
    /// The connector, named as the kernel and Mutter name it: `Virtual-1`.
    pub name: String,
    pub width: u32,
    pub height: u32,
}

/// One plane of a framebuffer, in its descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Layout {
    pub offset: u32,
    pub pitch: u32,
}

/// The framebuffer a CRTC shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FrameInfo {
    /// Which buffers these are, for the helper's next request.
    pub shown: Shown,
    pub fourcc: u32,
    /// `None` when the buffer has no explicit modifier: its driver's
    /// implicit layout.
    pub modifier: Option<u64>,
    /// Whether it is laid out linearly, so the helper may map and read it.
    pub mappable: bool,
    pub width: u32,
    pub height: u32,
    /// The part of the buffer on the screen.
    pub visible: Rect,
    pub planes: Vec<Layout>,
    pub cursor: Option<CursorInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The pointer's plane: its buffer, placed at `x`, `y` on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorInfo {
    pub x: i32,
    pub y: i32,
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub layout: Layout,
    pub mappable: bool,
}

/// Drivers whose framebuffers without an explicit modifier are linear:
/// virtual GPUs and simple display controllers with no tiling.
const LINEAR_DRIVERS: &[&str] = &[
    "virtio_gpu",
    "qxl",
    "bochs-drm",
    "bochs",
    "cirrus",
    "cirrus-qemu",
    "vmwgfx",
    "vboxvideo",
    "hyperv_drm",
    "simpledrm",
    "efidrm",
    "vesadrm",
    "vkms",
    "udl",
    "ast",
    "mgag200",
];

/// Whether a framebuffer of `driver` can be read through a CPU mapping.
pub(crate) fn mappable(driver: &str, modifier: Option<u64>) -> bool {
    match modifier {
        Some(modifier) => modifier == DRM_FORMAT_MOD_LINEAR,
        None => LINEAR_DRIVERS.contains(&driver),
    }
}

/// The connector names of `drm_connector.c`, by connector type.
fn connector_name(kind: u32, index: u32) -> String {
    const NAMES: &[&str] = &[
        "Unknown",
        "VGA",
        "DVI-I",
        "DVI-D",
        "DVI-A",
        "Composite",
        "SVIDEO",
        "LVDS",
        "Component",
        "DIN",
        "DP",
        "HDMI-A",
        "HDMI-B",
        "TV",
        "eDP",
        "Virtual",
        "DSI",
        "DPI",
        "Writeback",
        "SPI",
        "USB",
    ];
    let name = NAMES.get(kind as usize).copied().unwrap_or("Unknown");
    format!("{name}-{index}")
}

/// Whether two connector names are the same display. Mutter names an
/// HDMI-A connector `HDMI-1`, as X11 does, where the kernel says `HDMI-A-1`.
fn same_connector(kernel: &str, wanted: &str) -> bool {
    kernel == wanted || kernel.replacen("HDMI-A-", "HDMI-", 1) == wanted
}

// ---------------------------------------------------------------------------
// The kernel interface (`drm.h`, `drm_mode.h`).

const fn ioc(direction: u32, kind: u8, number: u8, size: usize) -> libc::c_ulong {
    ((direction << 30) | ((size as u32) << 16) | ((kind as u32) << 8) | number as u32)
        as libc::c_ulong
}
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
pub(super) const fn drm_iowr<T>(number: u8) -> libc::c_ulong {
    ioc(IOC_READ | IOC_WRITE, b'd', number, std::mem::size_of::<T>())
}
const fn drm_iow<T>(number: u8) -> libc::c_ulong {
    ioc(IOC_WRITE, b'd', number, std::mem::size_of::<T>())
}

#[repr(C)]
#[derive(Default)]
struct DrmVersion {
    major: i32,
    minor: i32,
    patch: i32,
    name_len: usize,
    name: usize,
    date_len: usize,
    date: usize,
    desc_len: usize,
    desc: usize,
}

#[repr(C)]
#[derive(Default)]
struct ClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
struct GemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct CardResources {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

#[repr(C)]
#[derive(Default)]
struct Encoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
struct Connector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct PlaneResources {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Default)]
struct Plane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default)]
struct ObjectProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Default)]
struct Property {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Default)]
struct Framebuffer2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

const DRM_IOCTL_VERSION: libc::c_ulong = drm_iowr::<DrmVersion>(0x00);
const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = drm_iow::<GemClose>(0x09);
const DRM_IOCTL_SET_CLIENT_CAP: libc::c_ulong = drm_iow::<ClientCap>(0x0d);
const DRM_IOCTL_PRIME_HANDLE_TO_FD: libc::c_ulong = drm_iowr::<PrimeHandle>(0x2d);
const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = drm_iowr::<CardResources>(0xA0);
const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = drm_iowr::<Crtc>(0xA1);
const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = drm_iowr::<Encoder>(0xA6);
const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = drm_iowr::<Connector>(0xA7);
const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = drm_iowr::<Property>(0xAA);
const DRM_IOCTL_MODE_GETPLANERESOURCES: libc::c_ulong = drm_iowr::<PlaneResources>(0xB5);
const DRM_IOCTL_MODE_GETPLANE: libc::c_ulong = drm_iowr::<Plane>(0xB6);
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = drm_iowr::<ObjectProperties>(0xB9);
const DRM_IOCTL_MODE_GETFB2: libc::c_ulong = drm_iowr::<Framebuffer2>(0xCE);

const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_FB_MODIFIERS: u32 = 2;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_PLANE_TYPE_CURSOR: u64 = 2;

/// `DMA_BUF_IOCTL_SYNC` (`dma-buf.h`), which brackets CPU access.
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = ioc(IOC_WRITE, b'b', 0, 8);
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_END: u64 = 4;

pub(super) fn ioctl<T>(
    fd: BorrowedFd<'_>,
    request: libc::c_ulong,
    argument: &mut T,
) -> io::Result<()> {
    loop {
        // SAFETY: `argument` is the structure `request` reads and writes,
        // and any arrays it points to are as long as its counts say.
        let result = unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                request as _,
                std::ptr::from_mut(argument).cast::<libc::c_void>(),
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
            return Err(error);
        }
    }
}

fn pointer<T>(values: &mut [T]) -> u64 {
    values.as_mut_ptr() as u64
}

/// An open DRM device, read as root.
struct Card {
    file: File,
    driver: String,
    /// Property names by ID, looked up once.
    property_names: HashMap<u32, String>,
}

impl Card {
    fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        let mut card = Self {
            file,
            driver: String::new(),
            property_names: HashMap::new(),
        };
        card.driver = card.driver_name().unwrap_or_default();
        // Every plane, the pointer's included, with its atomic properties.
        // Virtual GPUs show their pointer's plane only to a client that
        // knows of its hotspot.
        for capability in [
            DRM_CLIENT_CAP_UNIVERSAL_PLANES,
            DRM_CLIENT_CAP_ATOMIC,
            DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,
        ] {
            let _ = ioctl(
                card.file.as_fd(),
                DRM_IOCTL_SET_CLIENT_CAP,
                &mut ClientCap {
                    capability,
                    value: 1,
                },
            );
        }
        Ok(card)
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    fn driver_name(&self) -> io::Result<String> {
        let mut name = vec![0_u8; 64];
        let mut version = DrmVersion {
            name_len: name.len(),
            name: name.as_mut_ptr() as usize,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_VERSION, &mut version)?;
        name.truncate(version.name_len.min(64));
        Ok(String::from_utf8_lossy(&name).into_owned())
    }

    /// The CRTC and connector IDs.
    fn resources(&self) -> io::Result<(Vec<u32>, Vec<u32>)> {
        for _ in 0..4 {
            let mut counts = CardResources::default();
            ioctl(self.fd(), DRM_IOCTL_MODE_GETRESOURCES, &mut counts)?;
            let mut crtcs = vec![0_u32; counts.count_crtcs as usize];
            let mut connectors = vec![0_u32; counts.count_connectors as usize];
            let mut listed = CardResources {
                crtc_id_ptr: pointer(&mut crtcs),
                connector_id_ptr: pointer(&mut connectors),
                count_crtcs: counts.count_crtcs,
                count_connectors: counts.count_connectors,
                ..Default::default()
            };
            ioctl(self.fd(), DRM_IOCTL_MODE_GETRESOURCES, &mut listed)?;
            // A connector hot-plugged between the calls: list again.
            if listed.count_crtcs == counts.count_crtcs
                && listed.count_connectors == counts.count_connectors
            {
                return Ok((crtcs, connectors));
            }
        }
        Err(io::Error::other("the display controller kept changing"))
    }

    /// A connector, without probing it: only the DRM master probes.
    fn connector(&self, id: u32) -> io::Result<Connector> {
        let mut connector = Connector {
            connector_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETCONNECTOR, &mut connector)?;
        Ok(connector)
    }

    fn encoder(&self, id: u32) -> io::Result<Encoder> {
        let mut encoder = Encoder {
            encoder_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETENCODER, &mut encoder)?;
        Ok(encoder)
    }

    fn crtc(&self, id: u32) -> io::Result<Crtc> {
        let mut crtc = Crtc {
            crtc_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETCRTC, &mut crtc)?;
        Ok(crtc)
    }

    fn planes(&self) -> io::Result<Vec<u32>> {
        let mut counts = PlaneResources::default();
        ioctl(self.fd(), DRM_IOCTL_MODE_GETPLANERESOURCES, &mut counts)?;
        let mut planes = vec![0_u32; counts.count_planes as usize];
        let mut listed = PlaneResources {
            plane_id_ptr: pointer(&mut planes),
            count_planes: counts.count_planes,
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETPLANERESOURCES, &mut listed)?;
        planes.truncate(listed.count_planes as usize);
        Ok(planes)
    }

    fn plane(&self, id: u32) -> io::Result<Plane> {
        let mut plane = Plane {
            plane_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETPLANE, &mut plane)?;
        Ok(plane)
    }

    /// A plane's properties, by name.
    fn plane_properties(&mut self, id: u32) -> io::Result<HashMap<String, u64>> {
        let mut values = Vec::new();
        for _ in 0..4 {
            let mut counts = ObjectProperties {
                obj_id: id,
                obj_type: DRM_MODE_OBJECT_PLANE,
                ..Default::default()
            };
            ioctl(self.fd(), DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut counts)?;
            let mut ids = vec![0_u32; counts.count_props as usize];
            let mut listed_values = vec![0_u64; counts.count_props as usize];
            let mut listed = ObjectProperties {
                props_ptr: pointer(&mut ids),
                prop_values_ptr: pointer(&mut listed_values),
                count_props: counts.count_props,
                obj_id: id,
                obj_type: DRM_MODE_OBJECT_PLANE,
            };
            ioctl(self.fd(), DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut listed)?;
            if listed.count_props == counts.count_props {
                values = ids.into_iter().zip(listed_values).collect();
                break;
            }
        }
        let mut named = HashMap::new();
        for (property, value) in values {
            if let Some(name) = self.property_name(property) {
                named.insert(name, value);
            }
        }
        Ok(named)
    }

    fn property_name(&mut self, id: u32) -> Option<String> {
        if let Some(name) = self.property_names.get(&id) {
            return Some(name.clone());
        }
        let mut property = Property {
            prop_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETPROPERTY, &mut property).ok()?;
        let length = property.name.iter().position(|&byte| byte == 0)?;
        let name = String::from_utf8_lossy(&property.name[..length]).into_owned();
        self.property_names.insert(id, name.clone());
        Some(name)
    }

    /// Describes framebuffer `id`, with a handle to each of its buffers in
    /// this file, which [`Self::close_handles`] must close.
    fn framebuffer(&self, id: u32) -> io::Result<Framebuffer2> {
        let mut framebuffer = Framebuffer2 {
            fb_id: id,
            ..Default::default()
        };
        ioctl(self.fd(), DRM_IOCTL_MODE_GETFB2, &mut framebuffer)?;
        Ok(framebuffer)
    }

    fn close_handles(&self, framebuffer: &Framebuffer2) {
        let mut closed = Vec::with_capacity(4);
        for &handle in framebuffer.handles.iter().filter(|&&handle| handle != 0) {
            if closed.contains(&handle) {
                continue;
            }
            closed.push(handle);
            let _ = ioctl(
                self.fd(),
                DRM_IOCTL_GEM_CLOSE,
                &mut GemClose { handle, pad: 0 },
            );
        }
    }

    /// A read-only DMA-BUF of a buffer handle.
    fn export(&self, handle: u32) -> io::Result<OwnedFd> {
        let mut prime = PrimeHandle {
            handle,
            flags: libc::O_CLOEXEC as u32,
            fd: -1,
        };
        ioctl(self.fd(), DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime)?;
        // SAFETY: the kernel just opened this descriptor for us.
        Ok(unsafe { OwnedFd::from_raw_fd(prime.fd) })
    }
}

/// The framebuffer `id` with its planes exported: what it is, and one
/// descriptor per plane.
fn export_framebuffer(card: &Card, id: u32) -> anyhow::Result<(Framebuffer2, Vec<OwnedFd>)> {
    let framebuffer = card
        .framebuffer(id)
        .with_context(|| format!("could not describe framebuffer {id}"))?;
    let exported = (|| {
        if framebuffer.handles[0] == 0 {
            bail!(
                "the kernel gave no handle to framebuffer {id}; reading it needs root (CAP_SYS_ADMIN)"
            );
        }
        let mut fds = Vec::new();
        for (plane, &handle) in framebuffer.handles.iter().enumerate() {
            if handle == 0 {
                break;
            }
            let fd = card
                .export(handle)
                .with_context(|| format!("could not export plane {plane} of framebuffer {id}"))?;
            fds.push(fd);
        }
        Ok(fds)
    })();
    card.close_handles(&framebuffer);
    Ok((framebuffer, exported?))
}

/// The buffers a screen showed, by framebuffer ID, and where the pointer
/// was: a compositor flips to another framebuffer for each frame it draws,
/// so the same IDs mean the same picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Shown {
    framebuffer: u32,
    cursor: Option<(u32, i32, i32)>,
}

/// What reading a display found.
enum Read {
    /// No picture: the display is off.
    Dark,
    /// The buffers the helper was last sent.
    Same,
    Frame(FrameInfo, Vec<OwnedFd>),
}

/// One lit display on an open card.
struct Display {
    card: Card,
    name: String,
    crtc: u32,
    /// The pointer's plane on the CRTC, when it has one.
    cursor_plane: Option<u32>,
}

/// Every lit display of every DRM device.
fn lit_displays() -> anyhow::Result<Vec<Display>> {
    let mut cards: Vec<_> = std::fs::read_dir("/dev/dri")
        .context("this computer has no DRM devices")?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("card"))
        })
        .collect();
    cards.sort();
    let mut displays = Vec::new();
    for path in cards {
        match card_displays(&path) {
            Ok(lit) => displays.extend(lit),
            Err(error) => tracing::debug!(
                card = %path.display(),
                error = format!("{error:#}"),
                "skipped a DRM device"
            ),
        }
    }
    Ok(displays)
}

/// The lit displays of the card at `path`, each reading through a
/// descriptor of its own.
fn card_displays(path: &std::path::Path) -> anyhow::Result<Vec<Display>> {
    let card = Card::open(path)?;
    let (crtcs, connectors) = card.resources()?;
    let mut displays = Vec::new();
    for id in connectors {
        let Ok(connector) = card.connector(id) else {
            continue;
        };
        if connector.connection != DRM_MODE_CONNECTED || connector.encoder_id == 0 {
            continue;
        }
        let Ok(encoder) = card.encoder(connector.encoder_id) else {
            continue;
        };
        let Ok(crtc) = card.crtc(encoder.crtc_id) else {
            continue;
        };
        if crtc.mode_valid == 0 {
            continue;
        }
        let mut own = Card::open(path)?;
        let cursor_plane = crtcs
            .iter()
            .position(|&id| id == encoder.crtc_id)
            .and_then(|index| cursor_plane(&mut own, index));
        displays.push(Display {
            card: own,
            name: connector_name(connector.connector_type, connector.connector_type_id),
            crtc: encoder.crtc_id,
            cursor_plane,
        });
    }
    Ok(displays)
}

/// The pointer's plane of the CRTC at `index`.
fn cursor_plane(card: &mut Card, index: usize) -> Option<u32> {
    let planes = card.planes().ok()?;
    planes.into_iter().find(|&id| {
        card.plane(id)
            .is_ok_and(|plane| plane.possible_crtcs & (1 << index) != 0)
            && card
                .plane_properties(id)
                .is_ok_and(|properties| properties.get("type") == Some(&DRM_PLANE_TYPE_CURSOR))
    })
}

impl Display {
    fn head(&self) -> Option<Head> {
        let crtc = self.card.crtc(self.crtc).ok()?;
        (crtc.mode_valid != 0).then(|| Head {
            name: self.name.clone(),
            width: u32::from(crtc.mode.hdisplay),
            height: u32::from(crtc.mode.vdisplay),
        })
    }

    /// The buffers on the screen now, unless they are `shown`.
    fn read(&mut self, cursor: bool, shown: Option<Shown>) -> anyhow::Result<Read> {
        let crtc = self
            .card
            .crtc(self.crtc)
            .context("could not read the display's CRTC")?;
        if crtc.mode_valid == 0 || crtc.fb_id == 0 {
            return Ok(Read::Dark);
        }
        let pointer = match (cursor, self.cursor_plane) {
            (true, Some(plane)) => self.pointer(plane)?,
            _ => None,
        };
        let now = Shown {
            framebuffer: crtc.fb_id,
            cursor: pointer,
        };
        if shown == Some(now) {
            return Ok(Read::Same);
        }
        let (framebuffer, mut fds) = export_framebuffer(&self.card, crtc.fb_id)?;
        let modifier =
            (framebuffer.flags & DRM_MODE_FB_MODIFIERS != 0).then_some(framebuffer.modifier[0]);
        let visible = visible_part(
            (framebuffer.width, framebuffer.height),
            (crtc.x, crtc.y),
            (u32::from(crtc.mode.hdisplay), u32::from(crtc.mode.vdisplay)),
        );
        let planes = (0..fds.len())
            .map(|plane| Layout {
                offset: framebuffer.offsets[plane],
                pitch: framebuffer.pitches[plane],
            })
            .collect();
        let mut info = FrameInfo {
            shown: now,
            fourcc: framebuffer.pixel_format,
            modifier,
            mappable: mappable(&self.card.driver, modifier),
            width: framebuffer.width,
            height: framebuffer.height,
            visible,
            planes,
            cursor: None,
        };
        if let Some((id, x, y)) = pointer {
            match export_framebuffer(&self.card, id) {
                Ok((cursor, cursor_fds)) if cursor_fds.len() == 1 => {
                    let modifier =
                        (cursor.flags & DRM_MODE_FB_MODIFIERS != 0).then_some(cursor.modifier[0]);
                    info.cursor = Some(CursorInfo {
                        x,
                        y,
                        fourcc: cursor.pixel_format,
                        width: cursor.width,
                        height: cursor.height,
                        layout: Layout {
                            offset: cursor.offsets[0],
                            pitch: cursor.pitches[0],
                        },
                        mappable: mappable(&self.card.driver, modifier),
                    });
                    fds.extend(cursor_fds);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(error = format!("{error:#}"), "could not read the pointer");
                }
            }
        }
        Ok(Read::Frame(info, fds))
    }

    /// The pointer's framebuffer and where it is, when it shows on this
    /// display.
    fn pointer(&mut self, plane: u32) -> anyhow::Result<Option<(u32, i32, i32)>> {
        let properties = self.card.plane_properties(plane)?;
        let value = |name: &str| properties.get(name).copied().unwrap_or(0);
        if value("CRTC_ID") != u64::from(self.crtc) || value("FB_ID") == 0 {
            return Ok(None);
        }
        // CRTC_X and CRTC_Y are signed: the pointer may hang off the left
        // or top edge.
        Ok(Some((
            value("FB_ID") as u32,
            value("CRTC_X") as i64 as i32,
            value("CRTC_Y") as i64 as i32,
        )))
    }
}

/// The part of a `framebuffer`-sized buffer a CRTC scanning out a `mode`
/// from `origin` shows, kept inside the buffer.
fn visible_part(framebuffer: (u32, u32), origin: (u32, u32), mode: (u32, u32)) -> Rect {
    let x = origin.0.min(framebuffer.0);
    let y = origin.1.min(framebuffer.1);
    Rect {
        x,
        y,
        width: mode.0.min(framebuffer.0 - x),
        height: mode.1.min(framebuffer.1 - y),
    }
}

// ---------------------------------------------------------------------------
// The socket between the coordinator and a login screen's helper.

/// A datagram socket pair, both ends closed on exec; the caller moves the
/// helper's end to [`HELPER_FD`].
pub(crate) fn socket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` has room for the two descriptors.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair just opened both.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Sends `message` with `fds`.
fn send<T: Serialize>(socket: BorrowedFd<'_>, message: &T, fds: &[OwnedFd]) -> anyhow::Result<()> {
    anyhow::ensure!(fds.len() <= MAX_FDS, "too many descriptors to send");
    let bytes = postcard::to_stdvec(message).context("could not encode a KMS message")?;
    anyhow::ensure!(bytes.len() <= MESSAGE_SIZE, "a KMS message is too long");
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let mut control = [0_u64; 8];
    // SAFETY: zeroed is a valid msghdr.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    if !fds.is_empty() {
        let payload = (fds.len() * std::mem::size_of::<i32>()) as u32;
        header.msg_control = control.as_mut_ptr().cast();
        // SAFETY: CMSG_SPACE is a pure computation.
        header.msg_controllen = unsafe { libc::CMSG_SPACE(payload) } as _;
        // SAFETY: the control buffer is large enough for one message of
        // `payload` bytes, which CMSG_FIRSTHDR and CMSG_DATA point into.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload) as _;
            let data = libc::CMSG_DATA(cmsg).cast::<i32>();
            for (index, fd) in fds.iter().enumerate() {
                data.add(index).write_unaligned(fd.as_raw_fd());
            }
        }
    }
    loop {
        // SAFETY: the header points at live buffers.
        let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("could not send a KMS message");
        }
    }
}

/// Receives a message and the descriptors that came with it; `None` once
/// the other end closed.
fn receive<T: for<'de> Deserialize<'de>>(
    socket: BorrowedFd<'_>,
) -> anyhow::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut bytes = vec![0_u8; MESSAGE_SIZE];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = [0_u64; 8];
    // SAFETY: zeroed is a valid msghdr.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = std::mem::size_of_val(&control) as _;
    let received = loop {
        // SAFETY: the header points at live buffers of the sizes it gives.
        let received =
            unsafe { libc::recvmsg(socket.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
        if received >= 0 {
            break received as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("could not receive a KMS message");
        }
    };
    let mut fds = Vec::new();
    // SAFETY: the kernel filled in the control messages it says it did.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let length = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(cmsg).cast::<i32>();
                for index in 0..length / std::mem::size_of::<i32>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(index).read_unaligned()));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    if received == 0 && fds.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        header.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) == 0,
        "a KMS message was cut short"
    );
    let message =
        postcard::from_bytes(&bytes[..received]).context("could not decode a KMS message")?;
    Ok(Some((message, fds)))
}

// ---------------------------------------------------------------------------
// The coordinator's end.

/// Serves the login screen `session`'s helper on `socket` from a thread of
/// its own, until the helper closes it. `vt` is the virtual terminal the
/// login screen is on, checked before each frame beside the console.
pub(crate) fn serve(socket: OwnedFd, session: String, vt: Option<u32>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("meshrmm-kms".into())
        .spawn(move || {
            let mut server = Server {
                session,
                vt,
                displays: HashMap::new(),
            };
            loop {
                let request = match receive::<Request>(socket.as_fd()) {
                    Ok(Some((request, _))) => request,
                    Ok(None) => return,
                    Err(error) => {
                        tracing::debug!(
                            error = format!("{error:#}"),
                            "the login screen's KMS link failed"
                        );
                        return;
                    }
                };
                let (reply, fds) = server.answer(request);
                if let Err(error) = send(socket.as_fd(), &reply, &fds) {
                    tracing::debug!(
                        error = format!("{error:#}"),
                        "could not answer the login screen's helper"
                    );
                    return;
                }
            }
        })?;
    Ok(())
}

struct Server {
    session: String,
    vt: Option<u32>,
    /// The displays read, by the connector asked for (`""` for the first
    /// lit one), each kept open while it stays lit: All displays reads
    /// every display in turn.
    displays: HashMap<String, Display>,
}

impl Server {
    fn answer(&mut self, request: Request) -> (Reply, Vec<OwnedFd>) {
        if let Err(reason) = self.on_console() {
            self.displays.clear();
            return (Reply::Refused(reason), Vec::new());
        }
        match request {
            Request::Outputs => match lit_displays() {
                Ok(displays) => (
                    Reply::Outputs(displays.iter().filter_map(Display::head).collect()),
                    Vec::new(),
                ),
                Err(error) => (Reply::Refused(format!("{error:#}")), Vec::new()),
            },
            Request::Frame {
                connector,
                cursor,
                shown,
            } => match self.frame(connector.as_deref(), cursor, shown) {
                Ok(Some(Read::Frame(info, fds))) => (Reply::Frame(info), fds),
                Ok(Some(Read::Same)) => (Reply::Unchanged, Vec::new()),
                Ok(Some(Read::Dark) | None) => (Reply::Dark, Vec::new()),
                Err(error) => {
                    self.displays
                        .remove(connector.as_deref().unwrap_or_default());
                    (Reply::Refused(format!("{error:#}")), Vec::new())
                }
            },
        }
    }

    /// Whether the login screen is what the screen shows: its session holds
    /// the console, and its virtual terminal is the active one.
    fn on_console(&self) -> Result<(), String> {
        let console = super::sessions::console_session();
        if console.as_deref() != Some(self.session.as_str()) {
            return Err("the login screen is no longer on the console".to_owned());
        }
        if let Some(vt) = self.vt
            && active_vt() != Some(vt)
        {
            return Err(
                "the login screen's virtual terminal is no longer the active one".to_owned(),
            );
        }
        Ok(())
    }

    /// What `connector`'s display, or the first lit one, shows now, unless
    /// it is `shown`; `None` while no such display is lit, as when the login
    /// screen blanked them.
    fn frame(
        &mut self,
        connector: Option<&str>,
        cursor: bool,
        shown: Option<Shown>,
    ) -> anyhow::Result<Option<Read>> {
        let key = connector.unwrap_or_default().to_owned();
        if !self.displays.contains_key(&key) {
            let wanted = |display: &Display| {
                connector.is_none_or(|name| same_connector(&display.name, name))
            };
            let mut displays = lit_displays()?;
            // A display named otherwise than the kernel names it is the
            // only one lit; with several, each is read by its own name.
            let Some(index) = displays
                .iter()
                .position(wanted)
                .or_else(|| (displays.len() == 1).then_some(0))
            else {
                return Ok(None);
            };
            let chosen = displays.swap_remove(index);
            tracing::info!(
                connector = chosen.name,
                driver = chosen.card.driver,
                pointer_plane = chosen.cursor_plane.is_some(),
                "reading the login screen from the display controller"
            );
            self.displays.insert(key.clone(), chosen);
        }
        let display = self.displays.get_mut(&key).expect("chosen above");
        let read = display.read(cursor, shown)?;
        // A display that went dark may light up on another CRTC.
        if let Read::Dark = read {
            self.displays.remove(&key);
        }
        Ok(Some(read))
    }
}

/// The active virtual terminal's number.
fn active_vt() -> Option<u32> {
    std::fs::read_to_string("/sys/class/tty/tty0/active")
        .ok()?
        .trim()
        .strip_prefix("tty")?
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------
// The helper's end.

static CLIENT: Mutex<Option<OwnedFd>> = Mutex::new(None);
static TAKEN: std::sync::Once = std::sync::Once::new();

/// Takes the descriptor the coordinator passed, once.
fn client() -> std::sync::MutexGuard<'static, Option<OwnedFd>> {
    TAKEN.call_once(|| {
        let Some(fd) = std::env::var(SOCKET_VARIABLE)
            .ok()
            .and_then(|fd| fd.parse::<i32>().ok())
        else {
            return;
        };
        // SAFETY: the coordinator passed this descriptor, which this
        // process owns from here on; it is taken once.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: valid fcntl on an owned descriptor.
        unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let timeout = libc::timeval {
            tv_sec: REPLY_TIMEOUT.as_secs() as _,
            tv_usec: 0,
        };
        // SAFETY: SO_RCVTIMEO takes a timeval.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                std::ptr::from_ref(&timeout).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        *CLIENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(socket);
    });
    CLIENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the coordinator reads this login screen's display controller.
pub(crate) fn available() -> bool {
    client().is_some()
}

/// Asks the coordinator, waiting for its answer.
pub(crate) fn call(request: &Request) -> anyhow::Result<(Reply, Vec<OwnedFd>)> {
    let guard = client();
    let socket = guard
        .as_ref()
        .context("the coordinator does not read this session's display controller")?;
    send(socket.as_fd(), request, &[])?;
    receive(socket.as_fd())?.context("the coordinator closed the login screen's KMS link")
}

/// A read-only CPU mapping of a DMA-BUF, bracketed for CPU access.
pub(crate) struct Mapping {
    fd: libc::c_int,
    address: *mut libc::c_void,
    length: usize,
}

impl Mapping {
    /// Maps at least `needed` bytes of `fd`.
    pub(crate) fn new(fd: BorrowedFd<'_>, needed: usize) -> anyhow::Result<Self> {
        // SAFETY: lseek on a valid descriptor; a DMA-BUF reports its size.
        let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        let length = if size > 0 { size as usize } else { needed };
        anyhow::ensure!(
            length >= needed && needed > 0,
            "the buffer holds {length} bytes, fewer than its {needed}-byte picture"
        );
        // SAFETY: a fresh shared read-only mapping of the whole buffer.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("could not map the framebuffer");
        }
        let mapping = Self {
            fd: fd.as_raw_fd(),
            address,
            length,
        };
        mapping.sync(DMA_BUF_SYNC_READ);
        Ok(mapping)
    }

    fn sync(&self, flags: u64) {
        let mut flags = flags;
        // SAFETY: DMA_BUF_IOCTL_SYNC takes a u64 of flags; a buffer whose
        // exporter needs no syncing refuses it harmlessly.
        unsafe {
            libc::ioctl(
                self.fd,
                DMA_BUF_IOCTL_SYNC as _,
                std::ptr::from_mut(&mut flags).cast::<libc::c_void>(),
            )
        };
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is `length` bytes and readable until dropped.
        unsafe { std::slice::from_raw_parts(self.address.cast(), self.length) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.sync(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END);
        // SAFETY: unmapping what `new` mapped.
        unsafe { libc::munmap(self.address, self.length) };
    }
}

/// Framebuffers a test makes itself, to read as the coordinator reads the
/// one a CRTC shows, without reading the screen.
#[cfg(test)]
pub(crate) mod testing {
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::path::{Path, PathBuf};

    use anyhow::Context;

    use super::{
        Card, DRM_MODE_FB_MODIFIERS, FrameInfo, Framebuffer2, Layout, PrimeHandle, Shown, drm_iowr,
        export_framebuffer, ioctl, mappable, visible_part,
    };
    use crate::remote::linux::dmabuf::DmaBufFrame;

    const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::c_ulong = drm_iowr::<PrimeHandle>(0x2e);
    const DRM_IOCTL_MODE_RMFB: libc::c_ulong = drm_iowr::<u32>(0xAF);
    const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = drm_iowr::<Framebuffer2>(0xB8);

    /// The primary node (`/dev/dri/card*`) of the GPU of render node `node`.
    pub(crate) fn card_of(node: &Path) -> Option<PathBuf> {
        let device = std::fs::canonicalize(
            Path::new("/sys/class/drm")
                .join(node.file_name()?)
                .join("device"),
        )
        .ok()?;
        std::fs::read_dir(device.join("drm"))
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .find(|name| name.starts_with("card"))
            .map(|name| Path::new("/dev/dri").join(name))
    }

    /// A framebuffer this process added on a card, removed when dropped.
    pub(crate) struct Framebuffer {
        card: Card,
        pub id: u32,
    }

    impl Framebuffer {
        /// Adds a framebuffer showing `frame`'s buffer on the card at
        /// `path`, as a compositor adds the buffers it scans out. Nothing
        /// shows it: no mode is set.
        pub(crate) fn add(path: &Path, frame: &DmaBufFrame<'_>) -> anyhow::Result<Self> {
            let card = Card::open(path)?;
            let mut command = Framebuffer2 {
                width: frame.width,
                height: frame.height,
                pixel_format: frame.fourcc,
                flags: DRM_MODE_FB_MODIFIERS,
                ..Default::default()
            };
            let mut handles = Vec::new();
            for (index, plane) in frame.planes.iter().enumerate() {
                let handle = import(card.fd(), plane.fd)
                    .context("the card could not import the buffer (PRIME)")?;
                handles.push(handle);
                command.handles[index] = handle;
                command.pitches[index] = plane.stride;
                command.offsets[index] = plane.offset;
                command.modifier[index] = frame.modifier;
            }
            let added = ioctl(card.fd(), DRM_IOCTL_MODE_ADDFB2, &mut command);
            // The framebuffer holds its own references to the buffers.
            card.close_handles(&Framebuffer2 {
                handles: command.handles,
                ..Default::default()
            });
            added.context("the card refused the framebuffer (ADDFB2)")?;
            Ok(Self {
                card,
                id: command.fb_id,
            })
        }

        /// What the kernel says of the framebuffer to this process, which
        /// is no handle to its buffers unless it is root or DRM master.
        pub(crate) fn describe(&self) -> anyhow::Result<(u32, u32, Option<u64>, u32, bool)> {
            let framebuffer = self.card.framebuffer(self.id)?;
            let handed = framebuffer.handles[0] != 0;
            self.card.close_handles(&framebuffer);
            Ok((
                framebuffer.pixel_format,
                framebuffer.pitches[0],
                (framebuffer.flags & DRM_MODE_FB_MODIFIERS != 0).then_some(framebuffer.modifier[0]),
                framebuffer.width,
                handed,
            ))
        }

        /// The framebuffer as the coordinator sends the login screen's
        /// helper the one a CRTC shows: described, its planes exported.
        pub(crate) fn read(&self) -> anyhow::Result<(FrameInfo, Vec<OwnedFd>)> {
            let (framebuffer, fds) = export_framebuffer(&self.card, self.id)?;
            let modifier =
                (framebuffer.flags & DRM_MODE_FB_MODIFIERS != 0).then_some(framebuffer.modifier[0]);
            let size = (framebuffer.width, framebuffer.height);
            let info = FrameInfo {
                shown: Shown {
                    framebuffer: self.id,
                    cursor: None,
                },
                fourcc: framebuffer.pixel_format,
                modifier,
                mappable: mappable(&self.card.driver, modifier),
                width: framebuffer.width,
                height: framebuffer.height,
                visible: visible_part(size, (0, 0), size),
                planes: (0..fds.len())
                    .map(|plane| Layout {
                        offset: framebuffer.offsets[plane],
                        pitch: framebuffer.pitches[plane],
                    })
                    .collect(),
                cursor: None,
            };
            Ok((info, fds))
        }

        pub(crate) fn driver(&self) -> &str {
            &self.card.driver
        }
    }

    impl Drop for Framebuffer {
        fn drop(&mut self) {
            let mut id = self.id;
            let _ = ioctl(self.card.fd(), DRM_IOCTL_MODE_RMFB, &mut id);
        }
    }

    /// A handle on `card` to the DMA-BUF `fd`.
    fn import(card: BorrowedFd<'_>, fd: BorrowedFd<'_>) -> std::io::Result<u32> {
        use std::os::fd::AsRawFd;
        let mut prime = PrimeHandle {
            handle: 0,
            flags: 0,
            fd: fd.as_fd().as_raw_fd(),
        };
        ioctl(card, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut prime)?;
        Ok(prime.handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_structures_have_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<DrmVersion>(), 64);
        assert_eq!(std::mem::size_of::<CardResources>(), 64);
        assert_eq!(std::mem::size_of::<ModeInfo>(), 68);
        assert_eq!(std::mem::size_of::<Crtc>(), 104);
        assert_eq!(std::mem::size_of::<Connector>(), 80);
        assert_eq!(std::mem::size_of::<PlaneResources>(), 16);
        assert_eq!(std::mem::size_of::<Plane>(), 32);
        assert_eq!(std::mem::size_of::<ObjectProperties>(), 32);
        assert_eq!(std::mem::size_of::<Property>(), 64);
        assert_eq!(std::mem::size_of::<Framebuffer2>(), 104);
        // The request numbers libdrm uses.
        assert_eq!(DRM_IOCTL_MODE_GETFB2, 0xc068_64ce);
        assert_eq!(DRM_IOCTL_MODE_GETCRTC, 0xc068_64a1);
        assert_eq!(DRM_IOCTL_PRIME_HANDLE_TO_FD, 0xc00c_642d);
        assert_eq!(DRM_IOCTL_GEM_CLOSE, 0x4008_6409);
        assert_eq!(DRM_IOCTL_SET_CLIENT_CAP, 0x4010_640d);
        assert_eq!(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, 0xc020_64b9);
        assert_eq!(DMA_BUF_IOCTL_SYNC, 0x4008_6200);
    }

    #[test]
    fn only_linear_framebuffers_are_mapped() {
        assert!(mappable("i915", Some(DRM_FORMAT_MOD_LINEAR)));
        // NVIDIA's block-linear layout and Intel's X tiling.
        assert!(!mappable("nvidia-drm", Some(0x0300_0000_0060_6015)));
        assert!(!mappable("i915", Some(0x0100_0000_0000_0001)));
        // Without a modifier only a driver that never tiles is linear.
        assert!(mappable("virtio_gpu", None));
        assert!(mappable("qxl", None));
        assert!(!mappable("amdgpu", None));
        assert!(!mappable("nvidia-drm", None));
    }

    #[test]
    fn connectors_are_named_as_the_kernel_names_them() {
        assert_eq!(connector_name(15, 1), "Virtual-1");
        assert_eq!(connector_name(11, 2), "HDMI-A-2");
        assert_eq!(connector_name(14, 1), "eDP-1");
        assert_eq!(connector_name(99, 1), "Unknown-1");
        assert!(same_connector("HDMI-A-1", "HDMI-1"));
        assert!(same_connector("DP-3", "DP-3"));
        assert!(!same_connector("DP-3", "DP-1"));
    }

    #[test]
    fn the_visible_part_stays_inside_the_buffer() {
        let whole = visible_part((1920, 1080), (0, 0), (1920, 1080));
        assert_eq!(
            whole,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        // A buffer spanning two displays, the second shown from x = 1920.
        let right = visible_part((3840, 1080), (1920, 0), (1920, 1080));
        assert_eq!((right.x, right.width), (1920, 1920));
        // A mode larger than the buffer shows the buffer.
        let clipped = visible_part((1024, 768), (0, 0), (1280, 800));
        assert_eq!((clipped.width, clipped.height), (1024, 768));
        let past = visible_part((1024, 768), (2000, 0), (1024, 768));
        assert_eq!(past.width, 0);
    }

    #[test]
    fn messages_carry_descriptors() {
        let (coordinator, helper) = socket_pair().unwrap();
        let request = Request::Frame {
            connector: Some("Virtual-1".into()),
            cursor: true,
            shown: None,
        };
        send(helper.as_fd(), &request, &[]).unwrap();
        let (received, fds) = receive::<Request>(coordinator.as_fd()).unwrap().unwrap();
        assert_eq!(received, request);
        assert!(fds.is_empty());

        let info = FrameInfo {
            shown: Shown {
                framebuffer: 43,
                cursor: Some((44, -3, 700)),
            },
            fourcc: crate::remote::linux::dmabuf::DRM_FORMAT_XRGB8888,
            modifier: None,
            mappable: true,
            width: 4,
            height: 2,
            visible: visible_part((4, 2), (0, 0), (4, 2)),
            planes: vec![Layout {
                offset: 0,
                pitch: 16,
            }],
            cursor: None,
        };
        let file = tempfile_with(b"pixels");
        send(
            coordinator.as_fd(),
            &Reply::Frame(info.clone()),
            &[OwnedFd::from(file)],
        )
        .unwrap();
        let (reply, fds) = receive::<Reply>(helper.as_fd()).unwrap().unwrap();
        assert_eq!(reply, Reply::Frame(info));
        assert_eq!(fds.len(), 1);
        let mapping = Mapping::new(fds[0].as_fd(), 6).unwrap();
        assert_eq!(&mapping.bytes()[..6], b"pixels");
        assert!(Mapping::new(fds[0].as_fd(), 7).is_err());

        drop(coordinator);
        assert!(receive::<Reply>(helper.as_fd()).unwrap().is_none());
    }

    fn tempfile_with(bytes: &[u8]) -> File {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!(
            "meshrmm-kms-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        file.write_all(bytes).unwrap();
        file
    }

    /// Run as root on a computer whose screen shows something, such as the
    /// test VM at its login screen: `sudo ./agent-tests kms::tests::reads --ignored`.
    #[test]
    #[ignore = "reads the display controller as root"]
    fn reads_the_screen_from_the_display_controller() {
        let displays = lit_displays().unwrap();
        assert!(!displays.is_empty(), "no lit display");
        for display in &displays {
            eprintln!(
                "{} on {} (CRTC {}), pointer plane {:?}: {:?}",
                display.name,
                display.card.driver,
                display.crtc,
                display.cursor_plane,
                display.head()
            );
        }
        let mut display = displays.into_iter().next().unwrap();
        let Read::Frame(info, fds) = display.read(true, None).unwrap() else {
            panic!("the screen is dark");
        };
        eprintln!("{info:?} {} descriptors", fds.len());
        assert!(matches!(
            display.read(true, Some(info.shown)).unwrap(),
            Read::Same
        ));
        if info.mappable {
            let plane = info.planes[0];
            let needed = plane.offset as usize + plane.pitch as usize * info.height as usize;
            let mapping = Mapping::new(fds[0].as_fd(), needed).unwrap();
            let bytes = &mapping.bytes()[plane.offset as usize..needed];
            assert!(bytes.iter().any(|&byte| byte != 0), "the screen is black");
        }
    }
}
