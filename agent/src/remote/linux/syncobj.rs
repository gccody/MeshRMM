//! When a compositor has finished drawing a frame it hands over in GPU
//! memory, and when the encoder has finished reading it, through the points
//! of a DRM timeline (`drm_syncobj`). Drivers without implicit
//! synchronization, NVIDIA's among them, let a reader see a buffer that is
//! still being drawn; a compositor that shares a timeline says when it is
//! done (PipeWire's explicit sync).
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::time::Duration;

use super::kms::{drm_iowr, ioctl};

/// `struct drm_get_cap`.
#[repr(C)]
#[derive(Default)]
struct GetCap {
    capability: u64,
    value: u64,
}

/// `struct drm_syncobj_handle`, as every kernel with timelines knows it.
#[repr(C)]
#[derive(Default)]
struct SyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
}

/// `struct drm_syncobj_destroy`.
#[repr(C)]
struct SyncobjDestroy {
    handle: u32,
    pad: u32,
}

/// `struct drm_syncobj_timeline_wait`, without its later deadline.
#[repr(C)]
struct TimelineWait {
    handles: u64,
    points: u64,
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
}

/// `struct drm_syncobj_timeline_array`.
#[repr(C)]
struct TimelineArray {
    handles: u64,
    points: u64,
    count_handles: u32,
    flags: u32,
}

const DRM_IOCTL_GET_CAP: libc::c_ulong = drm_iowr::<GetCap>(0x0c);
const DRM_IOCTL_SYNCOBJ_DESTROY: libc::c_ulong = drm_iowr::<SyncobjDestroy>(0xC0);
const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: libc::c_ulong = drm_iowr::<SyncobjHandle>(0xC2);
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: libc::c_ulong = drm_iowr::<TimelineWait>(0xCA);
const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: libc::c_ulong = drm_iowr::<TimelineArray>(0xCD);
const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 0x14;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;

/// A GPU's render node, through which timelines of any GPU are waited for
/// and signalled.
#[derive(Debug)]
pub(crate) struct TimelineDevice(File);

impl TimelineDevice {
    /// The first render node whose driver has timelines, if any.
    pub(crate) fn open() -> Option<Self> {
        (128..192).find_map(|minor| {
            let node = File::options()
                .read(true)
                .write(true)
                .open(format!("/dev/dri/renderD{minor}"))
                .ok()?;
            let mut timelines = GetCap {
                capability: DRM_CAP_SYNCOBJ_TIMELINE,
                value: 0,
            };
            ioctl(node.as_fd(), DRM_IOCTL_GET_CAP, &mut timelines).ok()?;
            (timelines.value != 0).then_some(Self(node))
        })
    }

    /// Waits at most `timeout` for `point` of the timeline `fd` names, even
    /// one nothing has been submitted for yet. Says whether it was reached.
    pub(crate) fn wait(
        &self,
        fd: BorrowedFd<'_>,
        point: u64,
        timeout: Duration,
    ) -> io::Result<bool> {
        let deadline = Duration::from_micros(super::monotonic_timestamp_us()) + timeout;
        let timeline = self.import(fd)?;
        let mut wait = TimelineWait {
            handles: (&raw const timeline.handle).addr() as u64,
            points: (&raw const point).addr() as u64,
            timeout_nsec: i64::try_from(deadline.as_nanos()).unwrap_or(i64::MAX),
            count_handles: 1,
            flags: DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
            first_signaled: 0,
            pad: 0,
        };
        match ioctl(self.0.as_fd(), DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut wait) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ETIME) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Reaches `point` of the timeline `fd` names, unless it was already:
    /// a timeline only goes forward.
    pub(crate) fn signal(&self, fd: BorrowedFd<'_>, point: u64) -> io::Result<()> {
        if self.wait(fd, point, Duration::ZERO)? {
            return Ok(());
        }
        let timeline = self.import(fd)?;
        let mut signal = TimelineArray {
            handles: (&raw const timeline.handle).addr() as u64,
            points: (&raw const point).addr() as u64,
            count_handles: 1,
            flags: 0,
        };
        ioctl(
            self.0.as_fd(),
            DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL,
            &mut signal,
        )
    }

    fn import(&self, fd: BorrowedFd<'_>) -> io::Result<Timeline<'_>> {
        let mut imported = SyncobjHandle {
            fd: fd.as_raw_fd(),
            ..SyncobjHandle::default()
        };
        ioctl(
            self.0.as_fd(),
            DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE,
            &mut imported,
        )?;
        Ok(Timeline {
            device: self,
            handle: imported.handle,
        })
    }
}

/// A timeline imported into the device, until it is dropped.
struct Timeline<'a> {
    device: &'a TimelineDevice,
    handle: u32,
}

impl Drop for Timeline<'_> {
    fn drop(&mut self) {
        let mut destroy = SyncobjDestroy {
            handle: self.handle,
            pad: 0,
        };
        let _ = ioctl(
            self.device.0.as_fd(),
            DRM_IOCTL_SYNCOBJ_DESTROY,
            &mut destroy,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::time::Instant;

    use super::*;

    const DRM_IOCTL_SYNCOBJ_CREATE: libc::c_ulong = drm_iowr::<SyncobjDestroy>(0xBF);
    const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: libc::c_ulong = drm_iowr::<SyncobjHandle>(0xC1);

    /// A new timeline, as a compositor makes one.
    fn timeline(device: &TimelineDevice) -> OwnedFd {
        // `struct drm_syncobj_create` has the same two fields.
        let mut created = SyncobjDestroy { handle: 0, pad: 0 };
        ioctl(device.0.as_fd(), DRM_IOCTL_SYNCOBJ_CREATE, &mut created).unwrap();
        let created = Timeline {
            device,
            handle: created.handle,
        };
        let mut exported = SyncobjHandle {
            handle: created.handle,
            ..SyncobjHandle::default()
        };
        ioctl(
            device.0.as_fd(),
            DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD,
            &mut exported,
        )
        .unwrap();
        // SAFETY: the kernel just handed out this descriptor.
        unsafe { OwnedFd::from_raw_fd(exported.fd) }
    }

    #[test]
    fn waits_for_a_point_until_it_is_signalled() {
        let Some(device) = TimelineDevice::open() else {
            eprintln!("skipped: no GPU with timelines");
            return;
        };
        let timeline = timeline(&device);
        let fd = timeline.as_fd();
        // Nothing was submitted for the point yet, which is no error.
        assert!(!device.wait(fd, 1, Duration::from_millis(20)).unwrap());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let started = Instant::now();
                let reached = device.wait(fd, 1, Duration::from_secs(10)).unwrap();
                (reached, started.elapsed())
            });
            std::thread::sleep(Duration::from_millis(50));
            device.signal(fd, 1).unwrap();
            let (reached, waited) = waiting.join().unwrap();
            assert!(reached);
            assert!(waited < Duration::from_secs(5), "{waited:?}");
        });
        // Points reached already may be signalled again.
        device.signal(fd, 3).unwrap();
        device.signal(fd, 2).unwrap();
        assert!(device.wait(fd, 3, Duration::ZERO).unwrap());
        assert!(!device.wait(fd, 4, Duration::ZERO).unwrap());
    }
}
