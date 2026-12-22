use meshrmm_protocol::{ChromaMode, DevicePlatform, SessionCapability};

use super::{Action, Badge, Icon, Item, State, Tone};

/// The toolbar's items, from the left.
pub fn items(state: &State) -> Vec<Item> {
    let mut items = Vec::with_capacity(16);
    push_view_items(&mut items, state);
    if state.recording {
        let mut recording = Item::new(
            Action::Recording,
            Icon::Record,
            "Recording to Downloads. Click to stop and save.",
            1,
        );
        recording.label = Some("REC".into());
        recording.tone = Tone::Recording;
        items.push(recording);
    }
    push_remote_control_items(&mut items, state);
    push_tool_items(&mut items, state);
    push_viewer_items(&mut items, state);
    if let Some(maximized) = state.caption {
        push_caption_items(&mut items, maximized);
    }
    items
}

/// The leading user session, monitor and quality items.
fn push_view_items(items: &mut Vec<Item>, state: &State) {
    let session = state
        .sessions
        .get(state.session)
        .cloned()
        .unwrap_or_default();
    let mut user = Item::new(
        Action::User,
        Icon::User,
        format!("User session: {session}"),
        0,
    );
    user.trailing = false;
    user.menu = state.sessions.len() > 1;
    user.chevron = user.menu;
    user.enabled = user.menu;
    if state.sessions.len() > 1 {
        user.label = Some(session);
    }
    items.push(user);

    let display = state
        .displays
        .get(state.display)
        .cloned()
        .unwrap_or_default();
    let mut monitor = Item::new(
        Action::Display,
        Icon::Display,
        format!("Monitor: {display}"),
        0,
    );
    monitor.trailing = false;
    monitor.label = Some(short_display_label(&display, state.display));
    monitor.menu = state.displays.len() > 1;
    monitor.chevron = monitor.menu;
    monitor.enabled = monitor.menu;
    items.push(monitor);

    let mut quality_tip = format!("Quality: {}", state.quality.preset.label());
    if let Some(limit) = state.quality.bandwidth_limit_bits_per_second {
        quality_tip.push_str(&format!(
            ", up to {}",
            meshrmm_protocol::VideoQuality::bandwidth_limit_label(Some(limit))
        ));
    }
    if let Some((ChromaMode::Yuv444, _)) = state.chroma {
        quality_tip.push_str(", 4:4:4 color");
    }
    let mut quality = Item::new(Action::Quality, Icon::Quality, quality_tip, 0).with_menu();
    quality.trailing = false;
    items.push(quality);
}

/// Credentials, Ctrl+Alt+Del, restart and typing the clipboard, or that the
/// session may do none of it.
fn push_remote_control_items(items: &mut Vec<Item>, state: &State) {
    if !state.grant.control {
        let mut view_only = Item::new(
            Action::ViewOnly,
            Icon::Eye,
            SessionCapability::Control.denied(),
            2,
        );
        view_only.label = Some("View only".into());
        view_only.enabled = false;
        items.push(view_only);
        return;
    }
    // Credential autofill and passthrough fill sign-in, lock screen and
    // system password prompts on every platform (see the menu).
    let credentials = &state.credentials;
    let message = [
        credentials.message.as_str(),
        state.stored_credentials_status.as_str(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let mut key = Item::new(
        Action::Credentials,
        Icon::Key,
        if message.is_empty() {
            "Credentials".to_owned()
        } else {
            format!("Credentials: {message}")
        },
        2,
    )
    .with_menu();
    key.enabled = !state.input_blocked;
    key.active = credentials.prompt_active;
    let fillable =
        credentials.can_autofill || (credentials.prompt_ready && state.stored_credentials_offered);
    key.badge = fillable.then_some(Badge::Attention);
    if !state.support_session {
        items.push(key);
    }
    if state.windows_device() {
        let mut secure_attention = Item::new(
            Action::SecureAttention,
            Icon::Keyboard,
            "Send Ctrl+Alt+Del",
            2,
        );
        secure_attention.enabled = !state.input_blocked;
        items.push(secure_attention);
    }
    // Not input: blocking the technician's own input leaves this.
    let mut power = Item::new(
        Action::Power,
        Icon::Power,
        match state.power {
            None => "Restart is unavailable until the agent connects",
            Some(false) if state.device == Some(DevicePlatform::Macos) => "Restart the remote Mac",
            Some(false) => "Restart the remote computer",
            Some(true) => "Restart the remote computer, which is in Safe Mode",
        },
        2,
    )
    .with_menu();
    power.enabled = state.power.is_some();
    power.label = (state.power == Some(true)).then(|| "Safe Mode".to_owned());
    if !state.support_session {
        items.push(power);
    }
    // While the agent types, the same item stops it.
    let mut type_clipboard = Item::new(
        Action::TypeClipboard,
        Icon::Clipboard,
        if state.typing {
            "Stop typing the clipboard text"
        } else if !state.grant.clipboard_to_device {
            SessionCapability::ClipboardToDevice.denied()
        } else {
            "Type clipboard text into the remote computer"
        },
        2,
    );
    type_clipboard.enabled =
        state.typing || (!state.input_blocked && state.grant.clipboard_to_device);
    type_clipboard.active = state.typing;
    items.push(type_clipboard);
}

/// Annotation, files, the toolbox and chat.
fn push_tool_items(items: &mut Vec<Item>, state: &State) {
    // Not control: view-only sessions annotate too.
    let mut annotate = Item::new(
        Action::Annotate,
        Icon::Pen,
        if !state.annotation_available {
            "Annotations are unavailable on the background desktop"
        } else if state.annotating {
            "Stop annotating and erase the drawing"
        } else {
            "Annotate: drag to draw on the remote screen, right-click to erase"
        },
        3,
    );
    annotate.enabled = state.annotation_available;
    annotate.active = state.annotating;
    items.push(annotate);

    let file_transfers = state.grant.files_to_device || state.grant.files_from_device;
    let mut files = Item::new(
        Action::Files,
        Icon::Folder,
        if !file_transfers {
            "Your role doesn't let you send or receive files in this session".to_owned()
        } else if state.file_status.is_empty() {
            "Send or receive files".to_owned()
        } else {
            format!("Files: {}", state.file_status)
        },
        3,
    )
    .with_menu();
    files.enabled = file_transfers;
    items.push(files);
    let mut toolbox = Item::new(
        Action::Toolbox,
        Icon::Toolbox,
        if !state.toolbox_available {
            "The toolbox is unavailable until the session connects".to_owned()
        } else if state.toolbox_status.is_empty() {
            "Toolbox: run scripts and send files".to_owned()
        } else {
            format!("Toolbox: {}", state.toolbox_status)
        },
        3,
    )
    .with_menu();
    toolbox.enabled = state.toolbox_available;
    toolbox.active = state.toolbox_busy;
    if !state.support_session {
        items.push(toolbox);
    }
    let mut chat = Item::new(
        Action::Chat,
        Icon::Chat,
        if !state.chat_available {
            "Chat is unavailable until the agent connects".to_owned()
        } else if state.chat_unread > 0 {
            format!(
                "Chat: {} unread {}",
                state.chat_unread,
                if state.chat_unread == 1 {
                    "message"
                } else {
                    "messages"
                }
            )
        } else {
            "Chat".to_owned()
        },
        3,
    );
    chat.enabled = state.chat_available;
    chat.badge = (state.chat_unread > 0).then_some(Badge::Unread);
    items.push(chat);
}

/// Diagnostics and settings.
fn push_viewer_items(items: &mut Vec<Item>, state: &State) {
    let mut diagnostics = Item::new(Action::Diagnostics, Icon::Pulse, "Diagnostics", 4);
    diagnostics.active = state.diagnostics;
    items.push(diagnostics);
    let mut settings = Item::new(
        Action::Settings,
        Icon::Gear,
        if state.settings_menu {
            "Session controls"
        } else {
            "Settings"
        },
        4,
    );
    settings.menu = state.settings_menu;
    items.push(settings);
}

/// The window's minimize, maximize or restore, and close buttons.
fn push_caption_items(items: &mut Vec<Item>, maximized: bool) {
    for (action, icon, tooltip, tone) in [
        (Action::Minimize, Icon::Minimize, "Minimize", Tone::Caption),
        (
            Action::Maximize,
            if maximized {
                Icon::Restore
            } else {
                Icon::Maximize
            },
            if maximized { "Restore" } else { "Maximize" },
            Tone::Caption,
        ),
        (Action::Close, Icon::Close, "Close", Tone::CloseCaption),
    ] {
        let mut caption = Item::new(action, icon, tooltip, 5);
        caption.tone = tone;
        items.push(caption);
    }
}

/// "1" for "Display 1", and the first word of other labels.
fn short_display_label(label: &str, index: usize) -> String {
    match label.strip_prefix("Display ") {
        Some(_) => (index + 1).to_string(),
        None => label
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned(),
    }
}
