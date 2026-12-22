use super::*;

const WIDTH: f64 = 540.0;
const PADDING: f64 = 12.0;

/// Shown under the toolbar while a desktop's own user is asked to accept
/// the session, and for a while once they refused.
pub(super) struct ApprovalBanner {
    pub(super) panel: Retained<NSView>,
    text: Retained<NSTextField>,
}

impl ApprovalBanner {
    pub(super) fn new(mtm: MainThreadMarker) -> Self {
        let panel = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, 40.0)),
        );
        panel.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin
                | NSAutoresizingMaskOptions::ViewMaxXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        panel.setWantsLayer(true);
        if let Some(layer) = panel.layer() {
            let background = NSColor::colorWithWhite_alpha(0.04, 0.92).CGColor();
            layer.setBackgroundColor(Some(&background));
            layer.setCornerRadius(8.0);
        }
        let text = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
        // The mouse over it is still the device's.
        text.setSelectable(false);
        text.setPreferredMaxLayoutWidth(WIDTH - 2.0 * PADDING);
        text.setAlignment(NSTextAlignment::Center);
        text.setTextColor(Some(&NSColor::whiteColor()));
        text.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        panel.addSubview(&text);
        panel.setHidden(true);
        Self { panel, text }
    }

    /// Fits the banner to its text, centered under the toolbar of a view of
    /// `size`.
    fn show(&self, text: &str, size: NSSize) {
        self.text.setStringValue(&NSString::from_str(text));
        let height = self.text.fittingSize().height.ceil();
        self.text.setFrame(NSRect::new(
            NSPoint::new(PADDING, PADDING),
            NSSize::new(WIDTH - 2.0 * PADDING, height),
        ));
        let height = height + 2.0 * PADDING;
        self.panel.setFrame(NSRect::new(
            NSPoint::new(
                ((size.width - WIDTH) / 2.0).max(0.0),
                (size.height - VIEWER_TOOLBAR_HEIGHT - 12.0 - height).max(0.0),
            ),
            NSSize::new(WIDTH, height),
        ));
        self.panel.setHidden(false);
    }
}

impl RemoteView {
    /// Shows or hides the banner for what the session says now. Returns
    /// whether the caller should start refreshing its countdown.
    pub(in crate::platform::macos) fn show_approval_banner(&self) -> bool {
        self.refresh_approval_banner() && !self.ivars().approval_ticking.replace(true)
    }

    /// Redraws the banner for the current time. Returns whether it is still
    /// shown, so the refresh continues.
    pub(in crate::platform::macos) fn refresh_approval_banner(&self) -> bool {
        let banner = &self.ivars().approval_banner;
        let Some(text) = self.ivars().control.desktop_approval_text() else {
            banner.panel.setHidden(true);
            self.ivars().approval_ticking.set(false);
            return false;
        };
        banner.show(&text, self.bounds().size);
        true
    }
}
