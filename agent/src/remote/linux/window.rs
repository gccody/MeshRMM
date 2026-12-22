//! The session helper's own windows, such as chat and the connection
//! approval prompt, on X11 and Wayland alike. One thread runs them all, as
//! winit allows a process one event loop, and starts with the first window.
//! egui lays them out and draws them, on the CPU (`raster.rs`), into
//! softbuffer's shared memory, so they need no GPU; winit and softbuffer
//! load the desktop's X11 or Wayland libraries when the thread starts.
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Icon, UserAttentionType, Window, WindowId, WindowLevel};

use super::raster::{self, Target, Textures};

/// The windows' Wayland application ID and X11 class, as the notifications'
/// desktop entry.
const APPLICATION_ID: &str = "meshrmm-agent";
/// How long a caller waits for the thread to open a window.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest a window waits between frames that egui asked for.
const IDLE: Duration = Duration::from_secs(1);

/// What a window shows, and what it does when the user acts on it.
pub(crate) trait View: Send + 'static {
    /// Draws the window's contents. Returns `false` to close the window.
    fn ui(&mut self, ui: &mut egui::Ui) -> bool;
    /// The user asks to close the window. Returns whether it closes.
    fn close_requested(&mut self) -> bool {
        true
    }
    /// The window closed, by the user or by its owner.
    fn closed(&mut self) {}
}

/// How a window looks when it opens.
#[derive(Clone)]
pub(crate) struct Spec {
    pub(crate) title: String,
    /// Its content's size, in points.
    pub(crate) size: (f64, f64),
    pub(crate) min_size: (f64, f64),
    pub(crate) resizable: bool,
    /// Kept above other windows, where the desktop allows it (X11).
    pub(crate) on_top: bool,
    /// Given the keyboard focus. Otherwise the window asks for attention.
    pub(crate) activate: bool,
}

enum Command {
    Open {
        id: u64,
        spec: Spec,
        view: Box<dyn View>,
        open: Arc<AtomicBool>,
        opened: mpsc::SyncSender<anyhow::Result<()>>,
    },
    Raise {
        id: u64,
        activate: bool,
    },
    Repaint(u64),
    Close(u64),
}

/// A window, closed when dropped.
pub(crate) struct Shown {
    id: u64,
    proxy: EventLoopProxy<Command>,
    open: Arc<AtomicBool>,
}

impl Shown {
    /// Whether the window is still open: the user may have closed it.
    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Brings the window to the front, with the keyboard focus when
    /// `activate`, or asks for the user's attention.
    pub(crate) fn raise(&self, activate: bool) {
        let _ = self.proxy.send_event(Command::Raise {
            id: self.id,
            activate,
        });
    }

    /// Draws the window again, as after what it shows changed.
    pub(crate) fn repaint(&self) {
        let _ = self.proxy.send_event(Command::Repaint(self.id));
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        let _ = self.proxy.send_event(Command::Close(self.id));
    }
}

/// Opens a window showing `view`. Fails when the desktop cannot be reached.
pub(crate) fn show(spec: Spec, view: Box<dyn View>) -> anyhow::Result<Shown> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let proxy = proxy()?;
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let open = Arc::new(AtomicBool::new(false));
    let (opened, result) = mpsc::sync_channel(1);
    proxy
        .send_event(Command::Open {
            id,
            spec,
            view,
            open: Arc::clone(&open),
            opened,
        })
        .map_err(|_| anyhow::anyhow!("the window thread has ended"))?;
    // Dropped on failure, which closes a window that opens late.
    let shown = Shown { id, proxy, open };
    result
        .recv_timeout(OPEN_TIMEOUT)
        .context("the window thread did not answer")??;
    Ok(shown)
}

/// The window thread's proxy, starting the thread the first time.
fn proxy() -> anyhow::Result<EventLoopProxy<Command>> {
    // winit refuses a second event loop, so a failed start is final.
    static PROXY: Mutex<Option<Result<EventLoopProxy<Command>, String>>> = Mutex::new(None);
    let mut proxy = PROXY.lock().unwrap_or_else(|e| e.into_inner());
    proxy
        .get_or_insert_with(|| start().map_err(|error| format!("{error:#}")))
        .clone()
        .map_err(|error| anyhow::anyhow!("the desktop cannot show windows: {error}"))
}

fn start() -> anyhow::Result<EventLoopProxy<Command>> {
    let (started, result) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("meshrmm-windows".into())
        .spawn(move || {
            use winit::platform::x11::EventLoopBuilderExtX11;
            let event_loop = match EventLoop::<Command>::with_user_event()
                .with_any_thread(true)
                .build()
            {
                Ok(event_loop) => event_loop,
                Err(error) => {
                    let _ = started.send(Err(anyhow::Error::from(error)));
                    return;
                }
            };
            let _ = started.send(Ok(event_loop.create_proxy()));
            let mut windows = Windows::default();
            if let Err(error) = event_loop.run_app(&mut windows) {
                tracing::warn!(%error, "the helper's windows stopped");
            }
            for (_, mut window) in windows.windows.drain() {
                window.close();
            }
        })?;
    result
        .recv()
        .context("the window thread ended as it started")?
        .context("could not connect to the desktop")
}

/// The window icon, from the tray's.
fn icon() -> Option<Icon> {
    let (width, height, rgba) = super::tray::icon_rgba()?;
    Icon::from_rgba(rgba, width, height).ok()
}

struct Open {
    id: u64,
    spec: Spec,
    window: Arc<Window>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    egui: egui::Context,
    input: egui_winit::State,
    textures: Textures,
    view: Box<dyn View>,
    open: Arc<AtomicBool>,
    /// When egui wants to be drawn again without an event.
    next_paint: Option<Instant>,
}

impl Open {
    fn create(
        event_loop: &ActiveEventLoop,
        id: u64,
        spec: Spec,
        view: Box<dyn View>,
        open: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        use winit::platform::wayland::WindowAttributesExtWayland;
        let attributes = Window::default_attributes()
            .with_title(spec.title.clone())
            // Wayland's application ID and X11's window class are set as one.
            .with_name(APPLICATION_ID, APPLICATION_ID)
            .with_inner_size(LogicalSize::new(spec.size.0, spec.size.1))
            .with_min_inner_size(LogicalSize::new(spec.min_size.0, spec.min_size.1))
            .with_resizable(spec.resizable)
            .with_active(spec.activate)
            .with_window_icon(icon())
            .with_window_level(if spec.on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        let window = Arc::new(event_loop.create_window(attributes)?);
        let context = softbuffer::Context::new(Arc::clone(&window))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let surface = softbuffer::Surface::new(&context, Arc::clone(&window))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let egui = egui::Context::default();
        style(&egui);
        egui.add_font_provider(Arc::new(super::fonts::SystemFonts));
        let input = egui_winit::State::new(
            egui.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(4096),
        );
        if !spec.activate {
            window.request_user_attention(Some(UserAttentionType::Informational));
        }
        window.request_redraw();
        open.store(true, Ordering::SeqCst);
        Ok(Self {
            id,
            spec,
            window,
            surface,
            egui,
            input,
            textures: Textures::default(),
            view,
            open,
            next_paint: None,
        })
    }

    /// Runs the view and draws the window. Returns `false` when the view
    /// closed it.
    fn paint(&mut self) -> bool {
        let raw_input = self.input.take_egui_input(&self.window);
        let view = &mut self.view;
        let mut keep = true;
        let mut output = self.egui.run_ui(raw_input, |ui| keep &= view.ui(ui));
        self.input
            .handle_platform_output(&self.window, output.platform_output);
        let delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(IDLE, |viewport| viewport.repaint_delay);
        self.next_paint = (delay <= IDLE).then(|| Instant::now() + delay);
        self.textures.set(&mut output.textures_delta);
        let primitives = self.egui.tessellate(output.shapes, output.pixels_per_point);
        if let Err(error) = self.draw(output.pixels_per_point, &primitives) {
            tracing::warn!(error = ?error, "could not draw a window");
        }
        self.textures.free(&mut output.textures_delta);
        keep
    }

    fn draw(
        &mut self,
        pixels_per_point: f32,
        primitives: &[egui::ClippedPrimitive],
    ) -> anyhow::Result<()> {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(());
        };
        self.surface
            .resize(width, height)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut buffer = self
            .surface
            .buffer_mut()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        raster::paint(
            &mut Target {
                pixels: &mut buffer,
                width: width.get() as usize,
                height: height.get() as usize,
            },
            self.egui.global_style().visuals.panel_fill,
            pixels_per_point,
            primitives,
            &self.textures,
        );
        self.window.pre_present_notify();
        buffer.present().map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn close(&mut self) {
        if self.open.swap(false, Ordering::SeqCst) {
            self.view.closed();
        }
    }
}

/// How the windows look: egui's light or dark style, as the desktop says
/// when it does, a little larger for reading.
fn style(context: &egui::Context) {
    context.options_mut(|options| options.fallback_theme = egui::Theme::Light);
    context.all_styles_mut(|style| {
        for (text_style, size) in [
            (egui::TextStyle::Small, 11.0),
            (egui::TextStyle::Body, 14.0),
            (egui::TextStyle::Button, 14.0),
            (egui::TextStyle::Heading, 18.0),
            (egui::TextStyle::Monospace, 13.0),
        ] {
            if let Some(font) = style.text_styles.get_mut(&text_style) {
                font.size = size;
            }
        }
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    });
}

#[derive(Default)]
struct Windows {
    windows: HashMap<WindowId, Open>,
}

impl Windows {
    fn find(&mut self, id: u64) -> Option<(WindowId, &mut Open)> {
        self.windows
            .iter_mut()
            .find(|(_, window)| window.id == id)
            .map(|(window_id, window)| (*window_id, window))
    }

    /// Closes a window and opens it again with the same view and the
    /// keyboard focus. Wayland lets no program bring its own window to the
    /// front, but a new window comes to the front.
    fn reopen(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId) {
        let Some(old) = self.windows.remove(&window_id) else {
            return;
        };
        let Open {
            id,
            mut spec,
            view,
            open,
            ..
        } = old;
        spec.activate = true;
        let closed = Arc::clone(&open);
        match Open::create(event_loop, id, spec, view, open) {
            Ok(window) => {
                self.windows.insert(window.window.id(), window);
            }
            Err(error) => {
                closed.store(false, Ordering::SeqCst);
                tracing::warn!(error = ?error, "could not open a window again");
            }
        }
    }

    fn remove(&mut self, window_id: WindowId) {
        if let Some(mut window) = self.windows.remove(&window_id) {
            window.close();
        }
    }
}

impl ApplicationHandler<Command> for Windows {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, command: Command) {
        match command {
            Command::Open {
                id,
                spec,
                view,
                open,
                opened,
            } => {
                let result = Open::create(event_loop, id, spec, view, open).map(|window| {
                    self.windows.insert(window.window.id(), window);
                });
                let _ = opened.send(result);
            }
            Command::Raise { id, activate } => {
                use winit::platform::wayland::ActiveEventLoopExtWayland;
                if let Some((window_id, window)) = self.find(id) {
                    if activate && event_loop.is_wayland() && !window.window.has_focus() {
                        self.reopen(event_loop, window_id);
                        return;
                    }
                    window.window.set_minimized(false);
                    if activate {
                        window.window.focus_window();
                    } else if !window.window.has_focus() {
                        window
                            .window
                            .request_user_attention(Some(UserAttentionType::Informational));
                    }
                    window.window.request_redraw();
                }
            }
            Command::Repaint(id) => {
                if let Some((_, window)) = self.find(id) {
                    window.window.request_redraw();
                }
            }
            Command::Close(id) => {
                if let Some((window_id, _)) = self.find(id) {
                    self.remove(window_id);
                }
            }
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                if window.view.close_requested() {
                    self.remove(id);
                }
            }
            WindowEvent::RedrawRequested => {
                if !window.paint() {
                    self.remove(id);
                }
            }
            event => {
                let response = window.input.on_window_event(&window.window, &event);
                if response.repaint {
                    window.window.request_redraw();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let mut next = None::<Instant>;
        for window in self.windows.values_mut() {
            match window.next_paint {
                Some(at) if at <= now => {
                    window.next_paint = None;
                    window.window.request_redraw();
                }
                Some(at) => next = Some(next.map_or(at, |next| next.min(at))),
                None => {}
            }
        }
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
