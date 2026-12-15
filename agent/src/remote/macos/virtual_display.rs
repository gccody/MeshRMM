//! A virtual display for a Mac with no monitor, so there is a desktop to
//! capture.
//!
//! macOS has no public API for one. CoreGraphics' `CGVirtualDisplay`
//! classes are private but long stable; DeskPad, BetterDisplay and Chromium's
//! display tests declare them as below. The session helper adds
//! the display when a stream finds no active display, resizes it when the
//! viewer chooses another size, and removes it when the remote session ends
//! or the helper exits: macOS removes a virtual display once nothing holds
//! its object.
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use dispatch2::DispatchQueue;
use meshrmm_protocol::HeadlessResolution;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, NSObject};
use objc2::{AllocAnyThread, ClassType, extern_class, extern_methods, sel};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayBounds};
use objc2_foundation::{NSArray, NSString};

/// The name System Settings shows for the display.
const NAME: &str = "MeshRMM Virtual Display";
/// Identify the display to macOS, which keeps its arrangement and settings
/// under them from one session to the next.
const VENDOR_ID: u32 = 0x4d52;
const PRODUCT_ID: u32 = 0x0001;
const SERIAL_NUMBER: u32 = 0x0001;
/// The largest size the viewers offer, which the display may later be
/// resized to without being added again.
const LARGEST: HeadlessResolution = HeadlessResolution::new(7680, 4320);
const REFRESH_RATE: f64 = 60.0;
/// How long macOS may take to show the display, or its new size.
const ARRIVAL: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

extern_class!(
    /// What a virtual display is: its name, identity and largest size.
    #[unsafe(super(NSObject))]
    #[name = "CGVirtualDisplayDescriptor"]
    struct Descriptor;
);

impl Descriptor {
    extern_methods!(
        #[unsafe(method(init))]
        fn init(this: Allocated<Self>) -> Retained<Self>;
        #[unsafe(method(setQueue:))]
        fn set_queue(&self, queue: &DispatchQueue);
        #[unsafe(method(setName:))]
        fn set_name(&self, name: &NSString);
        #[unsafe(method(setMaxPixelsWide:))]
        fn set_max_pixels_wide(&self, pixels: u32);
        #[unsafe(method(setMaxPixelsHigh:))]
        fn set_max_pixels_high(&self, pixels: u32);
        #[unsafe(method(setSizeInMillimeters:))]
        fn set_size_in_millimeters(&self, size: CGSize);
        #[unsafe(method(setVendorID:))]
        fn set_vendor_id(&self, id: u32);
        #[unsafe(method(setProductID:))]
        fn set_product_id(&self, id: u32);
        #[unsafe(method(setSerialNum:))]
        fn set_serial_number(&self, serial: u32);
    );
}

extern_class!(
    /// One mode a virtual display offers.
    #[unsafe(super(NSObject))]
    #[name = "CGVirtualDisplayMode"]
    struct Mode;
);

impl Mode {
    extern_methods!(
        #[unsafe(method(initWithWidth:height:refreshRate:))]
        fn init_with_integers(
            this: Allocated<Self>,
            width: usize,
            height: usize,
            refresh_rate: f64,
        ) -> Retained<Self>;
        #[unsafe(method(initWithWidth:height:refreshRate:))]
        fn init_with_ints(
            this: Allocated<Self>,
            width: u32,
            height: u32,
            refresh_rate: f64,
        ) -> Retained<Self>;
    );

    /// A mode of `width` × `height` pixels. Published declarations of the
    /// initializer disagree on whether the sizes are `NSUInteger` (DeskPad)
    /// or `unsigned int` (Chromium), so the method's own type encoding
    /// decides.
    fn new(width: u32, height: u32, refresh_rate: f64) -> Retained<Self> {
        let takes_ints = Self::class()
            .instance_method(sel!(initWithWidth:height:refreshRate:))
            .and_then(|method| method.argument_type(2))
            .is_some_and(|encoding| encoding.to_bytes() == b"I");
        if takes_ints {
            Self::init_with_ints(Self::alloc(), width, height, refresh_rate)
        } else {
            Self::init_with_integers(Self::alloc(), width as usize, height as usize, refresh_rate)
        }
    }
}

extern_class!(
    /// The modes a virtual display offers; it takes the first.
    #[unsafe(super(NSObject))]
    #[name = "CGVirtualDisplaySettings"]
    struct Settings;
);

impl Settings {
    extern_methods!(
        #[unsafe(method(init))]
        fn init(this: Allocated<Self>) -> Retained<Self>;
        #[unsafe(method(setModes:))]
        fn set_modes(&self, modes: &NSArray<Mode>);
        #[unsafe(method(setHiDPI:))]
        fn set_hi_dpi(&self, hi_dpi: u32);
    );
}

extern_class!(
    /// A virtual display, which lasts as long as this object.
    #[unsafe(super(NSObject))]
    #[name = "CGVirtualDisplay"]
    struct CgVirtualDisplay;
);

impl CgVirtualDisplay {
    extern_methods!(
        #[unsafe(method(initWithDescriptor:))]
        fn init(this: Allocated<Self>, descriptor: &Descriptor) -> Option<Retained<Self>>;
        #[unsafe(method(applySettings:))]
        fn apply_settings(&self, settings: &Settings) -> bool;
        #[unsafe(method(displayID))]
        fn display_id(&self) -> u32;
    );
}

/// The physical size to report for `resolution`, at 96 pixels an inch, so
/// that macOS neither enlarges nor shrinks what it draws.
fn size_in_millimeters(resolution: HeadlessResolution) -> (f64, f64) {
    let millimeters = |pixels: u32| (f64::from(pixels) * 25.4 / 96.0).round();
    (
        millimeters(resolution.width),
        millimeters(resolution.height),
    )
}

/// A virtual display, removed when this is dropped.
pub(crate) struct VirtualDisplay {
    display: Option<Retained<CgVirtualDisplay>>,
    id: CGDirectDisplayID,
    resolution: HeadlessResolution,
}

// SAFETY: the display object is created, changed and released on the main
// thread only (see `super::on_main`); other threads read the plain fields.
unsafe impl Send for VirtualDisplay {}

/// Moves a value to the main thread.
struct ToMain<T>(T);
// SAFETY: the value is only used on the main thread it is sent to.
unsafe impl<T> Send for ToMain<T> {}

impl<T> ToMain<T> {
    /// The value. A closure that calls this moves the whole wrapper, where
    /// one that named the field would move only the field.
    fn into_inner(self) -> T {
        self.0
    }
}

impl VirtualDisplay {
    /// Adds a display of `resolution` and waits until macOS shows it.
    pub(crate) fn add(resolution: HeadlessResolution) -> anyhow::Result<Self> {
        anyhow::ensure!(resolution.valid(), "unsupported virtual display size");
        if AnyClass::get(c"CGVirtualDisplay").is_none() {
            bail!("this version of macOS cannot add a virtual display");
        }
        let created = super::on_main(move |_| create(resolution).map(ToMain));
        let display = created?.into_inner();
        let id = display.display_id();
        let display = Self {
            display: Some(display),
            id,
            resolution,
        };
        display.wait_for(resolution)?;
        tracing::info!(
            id,
            width = resolution.width,
            height = resolution.height,
            "added a virtual display"
        );
        Ok(display)
    }

    pub(crate) fn id(&self) -> CGDirectDisplayID {
        self.id
    }

    /// Changes the display's size, waiting until macOS shows it.
    pub(crate) fn resize(&mut self, resolution: HeadlessResolution) -> anyhow::Result<()> {
        if resolution == self.resolution {
            return Ok(());
        }
        anyhow::ensure!(resolution.valid(), "unsupported virtual display size");
        let display = ToMain(self.display.clone().context("the display was removed")?);
        let applied =
            super::on_main(move |_| display.into_inner().apply_settings(&settings(resolution)));
        anyhow::ensure!(applied, "macOS did not resize the virtual display");
        self.resolution = resolution;
        self.wait_for(resolution)?;
        tracing::info!(
            width = resolution.width,
            height = resolution.height,
            "resized the virtual display"
        );
        Ok(())
    }

    /// Waits until the display is active at `resolution`.
    fn wait_for(&self, resolution: HeadlessResolution) -> anyhow::Result<()> {
        let deadline = Instant::now() + ARRIVAL;
        loop {
            if super::display::active_ids()?.contains(&self.id) {
                let bounds = CGDisplayBounds(self.id);
                if (
                    bounds.size.width.round() as u32,
                    bounds.size.height.round() as u32,
                ) == (resolution.width, resolution.height)
                {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                bail!("macOS did not show the virtual display");
            }
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        if let Some(display) = self.display.take() {
            let display = ToMain(display);
            super::on_main(move |_| drop(display));
            tracing::info!(id = self.id, "removed the virtual display");
        }
    }
}

/// One mode of `resolution`, at 1 pixel a point.
fn settings(resolution: HeadlessResolution) -> Retained<Settings> {
    let settings = Settings::init(Settings::alloc());
    let mode = Mode::new(resolution.width, resolution.height, REFRESH_RATE);
    settings.set_modes(&NSArray::from_retained_slice(&[mode]));
    settings.set_hi_dpi(0);
    settings
}

fn create(resolution: HeadlessResolution) -> anyhow::Result<Retained<CgVirtualDisplay>> {
    let descriptor = Descriptor::init(Descriptor::alloc());
    descriptor.set_queue(DispatchQueue::main());
    descriptor.set_name(&NSString::from_str(NAME));
    descriptor.set_max_pixels_wide(LARGEST.width);
    descriptor.set_max_pixels_high(LARGEST.height);
    let (width, height) = size_in_millimeters(resolution);
    descriptor.set_size_in_millimeters(CGSize::new(width, height));
    descriptor.set_vendor_id(VENDOR_ID);
    descriptor.set_product_id(PRODUCT_ID);
    descriptor.set_serial_number(SERIAL_NUMBER);
    let display = CgVirtualDisplay::init(CgVirtualDisplay::alloc(), &descriptor)
        .context("macOS refused to add a virtual display")?;
    anyhow::ensure!(
        display.apply_settings(&settings(resolution)),
        "macOS did not set the virtual display's size"
    );
    Ok(display)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_display_reports_96_pixels_an_inch() {
        assert_eq!(size_in_millimeters(HeadlessResolution::HD), (339.0, 191.0));
        assert_eq!(
            size_in_millimeters(HeadlessResolution::new(3840, 2160)),
            (1016.0, 572.0)
        );
        assert!(
            HeadlessResolution::PRESETS
                .iter()
                .all(|preset| { preset.width <= LARGEST.width && preset.height <= LARGEST.height })
        );
    }
}
