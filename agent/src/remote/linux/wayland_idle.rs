//! A Wayland compositor's idle protocols, for compositors that offer no
//! idle interface on D-Bus, such as sway and the other wlroots compositors.
//!
//! [`IdleWatch`] reads how long the seat has had no input through
//! `ext-idle-notify-v1`, which logind's idle hint doesn't track there.
//!
//! [`Inhibitor`] keeps the session from going idle, and so from locking,
//! through `idle-inhibit-unstable-v1`. The compositor honours an inhibitor
//! only while the surface it is on is visible, so the helper maps a surface
//! of its own: one transparent pixel on the background layer of
//! `wlr-layer-shell`, which takes no input and no space, and which sway
//! counts as visible since it is no window. swayidle and hypridle go idle
//! through `ext-idle-notify-v1`, which inhibitors hold off.
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1, ext_idle_notifier_v1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

/// How long the seat has had no input, as far as a threshold: the
/// compositor says only when that much time has passed without input.
pub(crate) struct IdleWatch {
    queue: EventQueue<Idle>,
    state: Idle,
    threshold: Duration,
    _notification: ext_idle_notification_v1::ExtIdleNotificationV1,
}

#[derive(Default)]
struct Idle {
    /// When the compositor said the seat went idle.
    since: Option<Instant>,
}

impl IdleWatch {
    /// Watches for `threshold` without input. Fails where the compositor
    /// has no `ext-idle-notify-v1`, as GNOME's hasn't.
    pub(crate) fn new(threshold: Duration) -> anyhow::Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Idle>(&connection)?;
        let handle = queue.handle();
        let notifier: ext_idle_notifier_v1::ExtIdleNotifierV1 = globals
            .bind(&handle, 1..=2, ())
            .context("the compositor has no ext-idle-notify-v1")?;
        let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ())?;
        let timeout = u32::try_from(threshold.as_millis()).unwrap_or(u32::MAX);
        // Version 2 counts input alone, whatever inhibits idleness.
        let notification = if notifier.version() >= 2 {
            notifier.get_input_idle_notification(timeout, &seat, &handle, ())
        } else {
            notifier.get_idle_notification(timeout, &seat, &handle, ())
        };
        let mut state = Idle::default();
        queue.roundtrip(&mut state)?;
        Ok(Self {
            queue,
            state,
            threshold,
            _notification: notification,
        })
    }

    /// How long the seat has had no input: the threshold and the time
    /// since, once it has passed, and otherwise zero.
    pub(crate) fn idle(&mut self) -> Duration {
        if let Err(error) = dispatch_without_waiting(&mut self.queue, &mut self.state) {
            tracing::debug!(error = ?error, "could not read the compositor's idle notifications");
        }
        self.state
            .since
            .map_or(Duration::ZERO, |since| self.threshold + since.elapsed())
    }
}

/// Reads and handles whatever events the compositor has sent, without
/// waiting for more.
fn dispatch_without_waiting<State>(
    queue: &mut EventQueue<State>,
    state: &mut State,
) -> anyhow::Result<()> {
    queue.dispatch_pending(state)?;
    queue.flush()?;
    if let Some(guard) = queue.prepare_read() {
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    }
    queue.dispatch_pending(state)?;
    Ok(())
}

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, ()> for Idle {
    fn event(
        state: &mut Self,
        _: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => state.since = Some(Instant::now()),
            ext_idle_notification_v1::Event::Resumed => state.since = None,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Idle {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Idle: ignore wl_seat::WlSeat);
delegate_noop!(Idle: ext_idle_notifier_v1::ExtIdleNotifierV1);

/// An idle inhibitor on a surface of the helper's own, held by a thread
/// that answers the compositor until this drops.
pub(crate) struct Inhibitor {
    /// Dropped to wake the thread and end it.
    stop: Option<UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// How long the thread waits before mapping its surface again when the
/// compositor closed it, as when the output it was on went away.
const REMAP_DELAY: Duration = Duration::from_secs(2);

impl Inhibitor {
    /// Maps the surface and inhibits idleness. Fails where the compositor
    /// lacks `wlr-layer-shell` or `idle-inhibit-unstable-v1`.
    pub(crate) fn new() -> anyhow::Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<Surface>(&connection)?;
        let mut surface = Surface::map(&globals, &queue.handle())?;
        let mut queue = queue;
        // The first answers the configure, which maps the surface and
        // makes the inhibitor; the second sees the compositor take both.
        queue.roundtrip(&mut surface)?;
        queue.roundtrip(&mut surface)?;
        if surface.closed {
            bail!("the compositor closed the idle inhibitor's surface");
        }
        if surface.inhibitor.is_none() {
            bail!("the compositor never configured the idle inhibitor's surface");
        }
        let (stop, stopped) = UnixStream::pair()?;
        let thread = std::thread::Builder::new()
            .name("meshrmm-idle-inhibitor".into())
            .spawn(move || hold(&connection, &globals, queue, surface, &stopped))?;
        tracing::info!("inhibited idleness with a surface of the helper's own");
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answers the compositor until `stopped` hangs up, mapping the surface
/// again if the compositor closes it. Closing the connection destroys the
/// surface and the inhibitor.
fn hold(
    connection: &Connection,
    globals: &GlobalList,
    mut queue: EventQueue<Surface>,
    mut surface: Surface,
    stopped: &UnixStream,
) {
    let mut closed_at = None;
    loop {
        if surface.closed {
            let closed = *closed_at.get_or_insert_with(Instant::now);
            if closed.elapsed() >= REMAP_DELAY {
                surface.destroy();
                match Surface::map(globals, &queue.handle()) {
                    Ok(mapped) => {
                        surface = mapped;
                        closed_at = None;
                    }
                    Err(error) => {
                        tracing::warn!(error = ?error, "could not inhibit idleness again");
                        closed_at = Some(Instant::now());
                    }
                }
            }
        }
        if let Err(error) = queue.flush() {
            tracing::warn!(error = ?error, "lost the compositor; idleness is no longer inhibited");
            return;
        }
        let Some(guard) = queue.prepare_read() else {
            if queue.dispatch_pending(&mut surface).is_err() {
                return;
            }
            continue;
        };
        let mut fds = [
            libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stopped.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = i32::try_from(REMAP_DELAY.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `fds` is a valid array of two pollfd for the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if fds[1].revents != 0 {
            drop(guard);
            surface.destroy();
            let _ = connection.flush();
            return;
        }
        if ready > 0 && fds[0].revents != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    tracing::warn!(error = ?error, "lost the compositor; idleness is no longer inhibited");
                    return;
                }
            }
        } else {
            drop(guard);
        }
        if queue.dispatch_pending(&mut surface).is_err() {
            return;
        }
    }
}

/// The surface that carries the inhibitor.
struct Surface {
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    inhibitors: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
    /// Made once the surface is mapped: Hyprland weighs an inhibitor by
    /// whether its surface is visible when the inhibitor is made, so one
    /// made on an unmapped surface never counts there.
    inhibitor: Option<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1>,
    buffer: wl_buffer::WlBuffer,
    closed: bool,
}

impl Surface {
    /// Maps one transparent pixel on the background layer, taking no
    /// input, and puts an idle inhibitor on it. The compositor configures
    /// the surface before it may take the pixel: the first configure event
    /// attaches it and makes the inhibitor.
    fn map(globals: &GlobalList, handle: &QueueHandle<Self>) -> anyhow::Result<Self> {
        let compositor: wl_compositor::WlCompositor = globals.bind(handle, 1..=4, ())?;
        let shm: wl_shm::WlShm = globals.bind(handle, 1..=1, ())?;
        let layers: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
            .bind(handle, 1..=4, ())
            .context("the compositor has no wlr-layer-shell")?;
        let inhibitors: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 = globals
            .bind(handle, 1..=1, ())
            .context("the compositor has no idle-inhibit-unstable-v1")?;

        let buffer = transparent_pixel(&shm, handle)?;
        let surface = compositor.create_surface(handle, ());
        // An empty input region: clicks go through to what is below.
        let region = compositor.create_region(handle, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let layer = layers.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Background,
            "meshrmm-keep-awake".into(),
            handle,
            (),
        );
        layer.set_size(1, 1);
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
        layer.set_exclusive_zone(0);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        surface.commit();
        Ok(Self {
            surface,
            layer,
            inhibitors,
            inhibitor: None,
            buffer,
            closed: false,
        })
    }

    fn destroy(&self) {
        if let Some(inhibitor) = &self.inhibitor {
            inhibitor.destroy();
        }
        self.layer.destroy();
        self.surface.destroy();
        self.buffer.destroy();
    }
}

/// A 1×1 buffer of one fully transparent pixel.
fn transparent_pixel(
    shm: &wl_shm::WlShm,
    handle: &QueueHandle<Surface>,
) -> anyhow::Result<wl_buffer::WlBuffer> {
    // SAFETY: the name is a valid C string; the descriptor returned, if
    // any, is new and ours.
    let fd = unsafe { libc::memfd_create(c"meshrmm-keep-awake".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("could not create the pixel's memory");
    }
    // SAFETY: `fd` was just created and nothing else owns it.
    let memory = unsafe { OwnedFd::from_raw_fd(fd) };
    // Four zero bytes: one ARGB pixel, transparent.
    std::fs::File::from(memory.try_clone()?).set_len(4)?;
    let pool = shm.create_pool(memory.as_fd(), 4, handle, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, handle, ());
    pool.destroy();
    Ok(buffer)
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Surface {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                state.surface.attach(Some(&state.buffer), 0, 0);
                state.surface.damage(0, 0, 1, 1);
                state.surface.commit();
                if state.inhibitor.is_none() {
                    state.inhibitor = Some(state.inhibitors.create_inhibitor(
                        &state.surface,
                        handle,
                        (),
                    ));
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Surface {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Surface: wl_compositor::WlCompositor);
delegate_noop!(Surface: wl_region::WlRegion);
delegate_noop!(Surface: wl_shm_pool::WlShmPool);
delegate_noop!(Surface: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Surface: zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(Surface: zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);
delegate_noop!(Surface: ignore wl_shm::WlShm);
delegate_noop!(Surface: ignore wl_surface::WlSurface);
delegate_noop!(Surface: ignore wl_buffer::WlBuffer);
