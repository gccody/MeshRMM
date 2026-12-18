use super::*;

/// Shown over the video while the connection is being restored: the reason,
/// how long it has been down, when the next attempt starts, and "Retry now".
/// It also shows a switch of sessions, with the Agent's reason and no
/// "Retry now", and grows with that reason's lines.
pub(super) struct ReconnectPanel {
    pub(super) panel: Retained<NSView>,
    pub(super) title: Retained<NSTextField>,
    pub(super) detail: Retained<NSTextField>,
    pub(super) retry: Retained<NSButton>,
}

impl ReconnectPanel {
    const WIDTH: f64 = 500.0;
    const HEIGHT: f64 = 120.0;
    const TITLE_HEIGHT: f64 = 24.0;
    /// The detail's height for one line, and the least it gets.
    const DETAIL_HEIGHT: f64 = 20.0;
    /// The detail's height at most: past it, the text is cut off.
    const DETAIL_MAX_HEIGHT: f64 = 160.0;

    /// A hidden panel centered over the video area of a view of `frame`.
    pub(super) fn new(mtm: MainThreadMarker, frame: NSRect) -> Self {
        let panel = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(
                    ((frame.size.width - Self::WIDTH) / 2.0).max(0.0),
                    ((frame.size.height - VIEWER_TOOLBAR_HEIGHT - Self::HEIGHT) / 2.0).max(0.0),
                ),
                NSSize::new(Self::WIDTH, Self::HEIGHT),
            ),
        );
        panel.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin
                | NSAutoresizingMaskOptions::ViewMaxXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin
                | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );
        panel.setWantsLayer(true);
        if let Some(layer) = panel.layer() {
            let background = NSColor::colorWithWhite_alpha(0.04, 0.88).CGColor();
            layer.setBackgroundColor(Some(&background));
            layer.setCornerRadius(10.0);
        }
        let label = |y: f64, height: f64, font: &NSFont, white: f64| {
            let label = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
            label.setPreferredMaxLayoutWidth(Self::WIDTH - 32.0);
            label.setAlignment(NSTextAlignment::Center);
            label.setTextColor(Some(&NSColor::colorWithWhite_alpha(white, 1.0)));
            label.setFont(Some(font));
            label.setFrame(NSRect::new(
                NSPoint::new(16.0, y),
                NSSize::new(Self::WIDTH - 32.0, height),
            ));
            panel.addSubview(&label);
            label
        };
        let title = label(
            78.0,
            Self::TITLE_HEIGHT,
            &NSFont::boldSystemFontOfSize(16.0),
            1.0,
        );
        let detail = label(
            52.0,
            Self::DETAIL_HEIGHT,
            &NSFont::systemFontOfSize(13.0),
            0.8,
        );
        // The target is set once the view exists.
        let retry = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Retry now"),
                None,
                None,
                mtm,
            )
        };
        retry.setFrame(NSRect::new(
            NSPoint::new((Self::WIDTH - 120.0) / 2.0, 12.0),
            NSSize::new(120.0, 28.0),
        ));
        retry.setEnabled(false);
        panel.addSubview(&retry);
        panel.setHidden(true);
        Self {
            panel,
            title,
            detail,
            retry,
        }
    }

    /// Fits the panel to its detail's lines and whether it has "Retry
    /// now", keeping it centered where it is.
    fn fit(&self, retry_shown: bool) {
        let detail_height = self
            .detail
            .fittingSize()
            .height
            .clamp(Self::DETAIL_HEIGHT, Self::DETAIL_MAX_HEIGHT)
            .ceil();
        // Bottom up: the button, the detail, the title.
        let detail_y = if retry_shown { 52.0 } else { 16.0 };
        let title_y = detail_y + detail_height + 6.0;
        let height = title_y + Self::TITLE_HEIGHT + 18.0;
        let place = |view: &NSView, y: f64, height: f64| {
            view.setFrame(NSRect::new(
                NSPoint::new(16.0, y),
                NSSize::new(Self::WIDTH - 32.0, height),
            ));
        };
        place(&self.detail, detail_y, detail_height);
        place(&self.title, title_y, Self::TITLE_HEIGHT);
        self.retry.setHidden(!retry_shown);
        let frame = self.panel.frame();
        if frame.size.height != height {
            let center = frame.origin.y + frame.size.height / 2.0;
            self.panel.setFrame(NSRect::new(
                NSPoint::new(frame.origin.x, (center - height / 2.0).max(0.0)),
                NSSize::new(frame.size.width, height),
            ));
        }
    }
}

impl RemoteView {
    /// Shows why and for how long the connection is being restored, or
    /// hides that (`None`); input waits until then. Returns whether the
    /// caller should start refreshing the elapsed time and countdown.
    pub(in crate::platform::macos) fn set_reconnect_status(
        &self,
        status: Option<ReconnectStatus>,
    ) -> bool {
        let shown = status.is_some();
        self.ivars().reconnect_status.replace(status);
        self.refresh_reconnect_status();
        shown && !self.ivars().reconnect_ticking.replace(shown)
    }

    /// Redraws the reconnect panel for the current time. Returns whether it
    /// is still shown, so the refresh continues.
    pub(in crate::platform::macos) fn refresh_reconnect_status(&self) -> bool {
        let panel = &self.ivars().reconnect_panel;
        let Some(text) = self
            .ivars()
            .reconnect_status
            .borrow()
            .as_ref()
            .map(|status| status.render(Instant::now()))
        else {
            panel.panel.setHidden(true);
            self.ivars().reconnect_ticking.set(false);
            return false;
        };
        panel.title.setStringValue(&NSString::from_str(text.title));
        panel
            .detail
            .setStringValue(&NSString::from_str(&text.detail));
        panel.retry.setEnabled(text.retry_enabled);
        panel.fit(text.retry_shown);
        panel.panel.setHidden(false);
        true
    }
}
