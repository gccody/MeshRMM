use super::*;
use meshrmm_protocol::RunAs;

/// A stand-in for a 12.5-pixel UI font.
fn measure(text: &str) -> f64 {
    text.chars().count() as f64 * 7.0
}

fn state() -> State {
    State {
        grant: SessionGrant::FULL,
        sessions: vec!["Console".into(), "probe (RDP 2)".into()],
        session: 0,
        displays: vec!["Display 1".into(), "Display 2".into()],
        display: 1,
        pointer_display: Some(0),
        chroma: Some((ChromaMode::Yuv420, true)),
        chat_available: true,
        annotation_available: true,
        caption: Some(false),
        ..State::default()
    }
}

fn find(items: &[Item], action: Action) -> Option<&Item> {
    items.iter().find(|item| item.action == action)
}

#[test]
fn items_are_icons_with_short_labels() {
    let items = items(&state());
    let labels: Vec<_> = items
        .iter()
        .filter_map(|item| item.label.as_deref())
        .collect();
    assert_eq!(labels, ["Console", "2"]);
    assert!(items.iter().all(|item| !item.tooltip.is_empty()));
    let single = items_for(|state| {
        state.sessions.truncate(1);
        state.displays.truncate(1);
        state.display = 0;
    });
    let user = find(&single, Action::User).unwrap();
    assert_eq!(user.label, None);
    assert!(!user.enabled && !user.chevron);
    assert_eq!(user.tooltip, "User session: Console");
    let display = find(&single, Action::Display).unwrap();
    assert_eq!(display.label.as_deref(), Some("1"));
    assert!(!display.enabled);
}

fn items_for(change: impl FnOnce(&mut State)) -> Vec<Item> {
    let mut state = state();
    change(&mut state);
    items(&state)
}

#[test]
fn a_support_session_has_nothing_that_is_for_devices() {
    let items = items_for(|state| state.support_session = true);
    for action in [Action::Credentials, Action::Power, Action::Toolbox] {
        assert!(find(&items, action).is_none(), "{action:?}");
    }
    for action in [Action::TypeClipboard, Action::Files, Action::Chat] {
        assert!(find(&items, action).is_some(), "{action:?}");
    }
}

#[test]
fn items_follow_the_session_state() {
    let items = items_for(|state| {
        state.recording = true;
        state.diagnostics = true;
        state.chat_unread = 2;
        state.credentials.can_autofill = true;
        state.credentials.message = "Waiting for the remote user…".into();
        state.input_blocked = true;
    });
    let recording = find(&items, Action::Recording).unwrap();
    assert_eq!(recording.label.as_deref(), Some("REC"));
    assert_eq!(style(recording, false, false).foreground, RED);
    assert!(find(&items, Action::Diagnostics).unwrap().active);
    let chat = find(&items, Action::Chat).unwrap();
    assert_eq!(chat.badge, Some(Badge::Unread));
    assert_eq!(chat.tooltip, "Chat: 2 unread messages");
    let key = find(&items, Action::Credentials).unwrap();
    assert_eq!(key.badge, Some(Badge::Attention));
    assert_eq!(key.tooltip, "Credentials: Waiting for the remote user…");
    for action in [
        Action::Credentials,
        Action::SecureAttention,
        Action::TypeClipboard,
    ] {
        assert!(!find(&items, action).unwrap().enabled, "{action:?}");
    }
    // Annotations are not input.
    assert!(find(&items, Action::Annotate).unwrap().enabled);
    // Typing that is under way can be stopped, even with input blocked.
    let typing = items_for(|state| {
        state.typing = true;
        state.input_blocked = true;
    });
    let stop = find(&typing, Action::TypeClipboard).unwrap();
    assert!(stop.enabled && stop.active);
    assert_eq!(stop.tooltip, "Stop typing the clipboard text");
    assert!(
        !find(&items_for(|_| {}), Action::TypeClipboard)
            .unwrap()
            .active
    );
    assert!(find(&items_for(|_| {}), Action::Recording).is_none());
    let maximized = items_for(|state| state.caption = Some(true));
    assert_eq!(
        find(&maximized, Action::Maximize).unwrap().icon,
        Icon::Restore
    );
    assert!(find(&items_for(|state| state.caption = None), Action::Close).is_none());
}

#[test]
fn a_view_only_session_offers_nothing_that_acts_on_the_device() {
    let items = items_for(|state| {
        state.grant = SessionGrant::default();
        state.power = Some(false);
    });
    let view_only = find(&items, Action::ViewOnly).unwrap();
    assert_eq!(view_only.label.as_deref(), Some("View only"));
    assert_eq!(
        view_only.tooltip,
        "Your role lets you view this device, not control it"
    );
    assert!(!view_only.enabled);
    for action in [
        Action::Credentials,
        Action::SecureAttention,
        Action::Power,
        Action::TypeClipboard,
    ] {
        assert!(find(&items, action).is_none(), "{action:?}");
    }
    let files = find(&items, Action::Files).unwrap();
    assert!(!files.enabled);
    assert!(files.tooltip.starts_with("Your role doesn't let you"));
    assert!(find(&items, Action::Annotate).unwrap().enabled);
    assert!(find(&items_for(|_| {}), Action::ViewOnly).is_none());
}

#[test]
fn the_clipboard_and_files_go_only_the_granted_way() {
    let grant = SessionGrant {
        clipboard_to_device: false,
        files_to_device: false,
        ..SessionGrant::FULL
    };
    let items = items_for(|state| state.grant = grant);
    let type_clipboard = find(&items, Action::TypeClipboard).unwrap();
    assert!(!type_clipboard.enabled);
    assert_eq!(
        type_clipboard.tooltip,
        "Your role doesn't let you send your clipboard to this device"
    );
    assert!(find(&items, Action::Files).unwrap().enabled);
    let entries = menu(Action::Files, &State { grant, ..state() });
    let enabled = |wanted| {
        entries.iter().any(|entry| {
            matches!(entry, MenuEntry::Item { command: Some(command), enabled: true, .. } if *command == wanted)
        })
    };
    assert!(!enabled(Command::SendFiles) && enabled(Command::ReceiveFiles));
    assert!(entries.iter().any(|entry| matches!(
        entry,
        MenuEntry::Item { label, command: None, .. }
            if label == "Your role doesn't let you send files to this device"
    )));
}

#[test]
fn annotating_is_a_toggle_the_background_desktop_disables() {
    let off = items_for(|_| {});
    let annotate = find(&off, Action::Annotate).unwrap();
    assert!(annotate.enabled && !annotate.active && !annotate.menu);
    assert_eq!(annotate.icon, Icon::Pen);
    let on = items_for(|state| state.annotating = true);
    let annotate = find(&on, Action::Annotate).unwrap();
    assert!(annotate.active);
    assert_eq!(annotate.tooltip, "Stop annotating and erase the drawing");
    let background = items_for(|state| state.annotation_available = false);
    assert!(!find(&background, Action::Annotate).unwrap().enabled);
}

#[test]
fn layout_places_groups_without_overlap() {
    let items = items_for(|state| state.recording = true);
    let layout = layout(&items, 1000.0, 0.0, &measure);
    assert_eq!(layout.rects.len(), items.len());
    let mut sorted: Vec<_> = layout.rects.clone();
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x));
    for pair in sorted.windows(2) {
        assert!(pair[0].right() <= pair[1].x, "{pair:?}");
    }
    // The caption buttons fill the top-right corner.
    let close = layout.rects[items.len() - 1];
    assert_eq!(
        (close.right(), close.y, close.height),
        (1000.0, 0.0, HEIGHT)
    );
    // One line between each pair of trailing groups before the captions.
    assert_eq!(layout.separators.len(), 3);
    // Each line is centered in the gap between two items.
    for x in &layout.separators {
        let left = sorted
            .iter()
            .filter(|rect| rect.right() <= *x)
            .map(|rect| rect.right());
        let right = sorted.iter().filter(|rect| rect.x >= *x).map(|rect| rect.x);
        let (left, right) = (
            left.fold(f64::MIN, f64::max),
            right.fold(f64::MAX, f64::min),
        );
        assert!(
            ((x - left) - (right - x)).abs() < 0.01,
            "{left} {x} {right}"
        );
    }
    for rect in &layout.rects {
        assert!(rect.y >= 0.0 && rect.bottom() <= HEIGHT);
    }
    assert_eq!(layout.hit(close.x + 1.0, 1.0), Some(items.len() - 1));
    // The space between the two sides moves the window.
    assert_eq!(layout.hit(300.0, 20.0), None);
}

#[test]
fn layout_leaves_room_for_the_macos_window_buttons() {
    let items = items_for(|state| state.caption = None);
    let layout = layout(&items, 900.0, 84.0, &measure);
    assert!(layout.rects[0].x >= 84.0);
    assert!(layout.rects.last().unwrap().right() <= 900.0 - EDGE);
}

#[test]
fn minimum_width_fits_every_item() {
    let items = items_for(|state| state.recording = true);
    let width = minimum_width(&items, 0.0, &measure);
    assert!(width < 850.0, "{width}");
    let layout = layout(&items, width, 0.0, &measure);
    let mut sorted: Vec<_> = layout.rects.clone();
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x));
    for pair in sorted.windows(2) {
        assert!(pair[0].right() <= pair[1].x, "{pair:?}");
    }
}

#[test]
fn long_labels_fit_at_both_platform_minimum_widths() {
    for (width, inset, caption) in [(730.0, 84.0, None), (834.0, 0.0, Some(false))] {
        for session in [
            "administrator (RDP 2)",
            "非常に長いユーザー名".repeat(20).as_str(),
        ] {
            let state = State {
                sessions: vec!["Console".into(), session.into()],
                session: 1,
                displays: vec!["VeryLongDisplayName".repeat(20), "Display 2".into()],
                recording: true,
                caption,
                ..State::default()
            };
            let items = items(&state);
            let fitted = layout(&items, width, inset, &measure);
            for (index, rect) in fitted.rects.iter().enumerate() {
                assert!(rect.x >= inset && rect.right() <= width);
                assert_eq!(fitted.hit(rect.x + rect.width / 2.0, 20.0), Some(index));
                for other in &fitted.rects[index + 1..] {
                    assert!(rect.right() <= other.x || other.right() <= rect.x);
                }
                let text_width = fitted.labels[index].as_deref().map_or(0.0, &measure);
                assert!(item_width(&items[index], text_width) <= rect.width);
            }
            assert_eq!(items[0].label.as_deref(), Some(session));
            assert!(fitted.labels[0].as_ref().unwrap().len() < session.len());
            let recording = items
                .iter()
                .position(|i| i.action == Action::Recording)
                .unwrap();
            assert_eq!(fitted.labels[recording].as_deref(), Some("REC"));
        }
    }
}

#[test]
fn fitting_labels_preserves_unicode_and_full_labels_when_space_allows() {
    assert_eq!(fit_label("日本語の名前", 28.0, &measure), "日本語…");
    assert_eq!(fit_label("日本語", 21.0, &measure), "日本語");
    assert_eq!(fit_label("日本語", 0.0, &measure), "");
    let items = items(&state());
    assert_eq!(
        layout(&items, 1400.0, 0.0, &measure).labels,
        items.iter().map(|i| i.label.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn parts_fit_inside_their_item() {
    let items = items(&state());
    let layout = layout(&items, 1000.0, 0.0, &measure);
    for (item, rect) in items.iter().zip(&layout.rects) {
        let text = item.label.as_deref().map_or(0.0, measure);
        let parts = parts(item, *rect, text);
        for part in [Some(parts.icon), parts.label, parts.chevron]
            .into_iter()
            .flatten()
        {
            assert!(
                part.x >= rect.x && part.right() <= rect.right() + 0.01,
                "{item:?}"
            );
        }
    }
}

#[test]
fn styles_show_hover_press_and_disabled_states() {
    let items = items(&state());
    let chat = find(&items, Action::Chat).unwrap();
    assert_eq!(style(chat, false, false).background, None);
    assert_eq!(style(chat, true, false).background, Some(HOVER));
    assert_eq!(style(chat, true, true).background, Some(PRESSED));
    // Pressed, then dragged off the item.
    assert_eq!(style(chat, false, true).background, None);
    let close = find(&items, Action::Close).unwrap();
    assert_eq!(style(close, true, false).background, Some(CLOSE_HOVER));
    assert_eq!(style(close, true, false).foreground, WHITE);
    assert_eq!(style(close, true, false).radius, 0.0);
    let user = find(&items_for(|state| state.sessions.truncate(1)), Action::User)
        .unwrap()
        .clone();
    assert_eq!(style(&user, true, true).background, None);
    assert_eq!(style(&user, true, true).foreground, DISABLED);
}

#[test]
fn icons_stay_inside_the_grid() {
    let all = [
        Icon::User,
        Icon::Display,
        Icon::Quality,
        Icon::Record,
        Icon::Eye,
        Icon::Key,
        Icon::Keyboard,
        Icon::Clipboard,
        Icon::Pen,
        Icon::Folder,
        Icon::Chat,
        Icon::Pulse,
        Icon::Gear,
        Icon::Minimize,
        Icon::Maximize,
        Icon::Restore,
        Icon::Close,
        Icon::Chevron,
    ];
    for icon in all {
        let shapes = super::icon(icon);
        assert!(!shapes.is_empty());
        for shape in shapes {
            assert!(matches!(shape.segments.first(), Some(Segment::Move(..))));
            for segment in shape.segments {
                let points: Vec<(f64, f64)> = match segment {
                    Segment::Move(x, y) | Segment::Line(x, y) => vec![(x, y)],
                    Segment::Cubic(ax, ay, bx, by, x, y) => vec![(ax, ay), (bx, by), (x, y)],
                    Segment::Close => vec![],
                };
                for (x, y) in points {
                    assert!(
                        (0.5..=19.5).contains(&x) && (0.5..=19.5).contains(&y),
                        "{icon:?}: ({x}, {y})"
                    );
                }
            }
        }
    }
}

#[test]
fn circles_are_round() {
    let segments = circle(10.0, 10.0, 5.0);
    assert_eq!(segments.len(), 6);
    let Segment::Cubic(_, _, _, _, x, y) = segments[1] else {
        panic!("{segments:?}");
    };
    assert!(
        (x - 10.0).abs() < 1e-9 && (y - 15.0).abs() < 1e-9,
        "({x}, {y})"
    );
    let (placed, paint) = place(&stroke(segments), Rect::new(100.0, 10.0, 40.0, 40.0));
    assert_eq!(placed[0], Segment::Move(130.0, 30.0));
    assert_eq!(paint, Paint::Stroke(3.0));
}

#[test]
fn power_waits_for_the_agent_and_offers_both_restarts() {
    let unavailable = items_for(|_| {});
    let power = find(&unavailable, Action::Power).unwrap();
    assert!(!power.enabled && power.menu && power.label.is_none());
    assert!(menu(Action::Power, &state()).is_empty());

    // Restarting is not input, so blocking the technician's input leaves it.
    let normal = State {
        power: Some(false),
        input_blocked: true,
        ..state()
    };
    let power = find(&items(&normal), Action::Power).cloned().unwrap();
    assert!(power.enabled && power.label.is_none());
    assert_eq!(power.icon, Icon::Power);
    assert_eq!(
        commands(&menu(Action::Power, &normal)),
        [
            Some(Command::Restart { safe_mode: false }),
            Some(Command::Restart { safe_mode: true })
        ]
    );

    let safe = State {
        power: Some(true),
        ..state()
    };
    let power = find(&items(&safe), Action::Power).cloned().unwrap();
    assert_eq!(power.label.as_deref(), Some("Safe Mode"));
    let entries = menu(Action::Power, &safe);
    assert_eq!(
        commands(&entries),
        [
            None,
            None,
            Some(Command::Restart { safe_mode: false }),
            Some(Command::Restart { safe_mode: true })
        ]
    );
    assert!(matches!(
        &entries[2],
        MenuEntry::Item { label, .. } if label == "Restart normally…"
    ));
    for safe_mode in [false, true] {
        let (title, detail, button) = restart_confirmation(safe_mode);
        assert!(title.ends_with('?') && !detail.contains("  ") && !button.is_empty());
        assert_eq!(title.contains("Safe Mode"), safe_mode);
    }
}

#[test]
fn only_windows_has_ctrl_alt_del_and_safe_mode() {
    let both_restarts = [
        Some(Command::Restart { safe_mode: false }),
        Some(Command::Restart { safe_mode: true }),
    ];
    // Until the agent reports its platform, the toolbar offers Windows's.
    for device in [None, Some(DevicePlatform::Windows)] {
        let windows = State {
            power: Some(false),
            device,
            ..state()
        };
        let items = items(&windows);
        assert!(
            find(&items, Action::SecureAttention).is_some(),
            "{device:?}"
        );
        assert!(find(&items, Action::Credentials).is_some(), "{device:?}");
        assert_eq!(
            find(&items, Action::Power).unwrap().tooltip,
            "Restart the remote computer"
        );
        assert_eq!(commands(&menu(Action::Power, &windows)), both_restarts);
    }
    for (device, tooltip) in [
        (DevicePlatform::Macos, "Restart the remote Mac"),
        (DevicePlatform::Linux, "Restart the remote computer"),
    ] {
        let state = State {
            power: Some(false),
            device: Some(device),
            ..state()
        };
        let items = items(&state);
        assert!(
            find(&items, Action::SecureAttention).is_none(),
            "{device:?}"
        );
        // Stored credentials fill prompts on every platform.
        assert!(find(&items, Action::Credentials).is_some(), "{device:?}");
        assert_eq!(find(&items, Action::Power).unwrap().tooltip, tooltip);
        assert_eq!(
            commands(&menu(Action::Power, &state)),
            [Some(Command::Restart { safe_mode: false })]
        );
    }
}

#[test]
fn menus_list_choices_and_status() {
    let state = State {
        credentials: CredentialState {
            available: true,
            saved: true,
            prompt_active: false,
            can_autofill: true,
            prompt_ready: true,
            message: "Saved".into(),
        },
        file_status: "Sent 2 files".into(),
        quality: VideoQuality {
            preset: QualityPreset::Sharp,
            bandwidth_limit_bits_per_second: Some(2_000_000),
        },
        ..state()
    };
    let labels = |entries: Vec<MenuEntry>| -> Vec<(String, bool, bool)> {
        entries
            .into_iter()
            .map(|entry| match entry {
                MenuEntry::Item {
                    label,
                    checked,
                    enabled,
                    ..
                } => (label, checked, enabled),
                MenuEntry::Separator => ("-".into(), false, false),
                MenuEntry::Submenu { label, .. } => (format!("{label} ▸"), false, true),
            })
            .collect()
    };
    assert_eq!(
        labels(menu(Action::Display, &state)),
        [
            ("➤ Display 1".into(), false, true),
            ("Display 2".into(), true, true)
        ]
    );
    let quality = menu(Action::Quality, &state);
    assert_eq!(quality.len(), 12);
    assert_eq!(
        commands(&quality)[1],
        Some(Command::Quality(QualityPreset::Sharp))
    );
    assert_eq!(
        commands(&quality)[7],
        Some(Command::BandwidthLimit(Some(2_000_000)))
    );
    let quality = labels(quality);
    assert_eq!(
        quality[1],
        ("Sharp: fewer frames, crisp text".into(), true, true)
    );
    assert_eq!(quality[0], ("Auto".into(), false, true));
    assert_eq!(quality[4], ("No bandwidth limit".into(), false, true));
    assert_eq!(quality[7], ("Limit to 2 Mbps".into(), true, true));
    assert!(menu(Action::Quality, &State::default()).len() == 9);
    let credentials = menu(Action::Credentials, &state);
    assert_eq!(
        commands(&credentials),
        [
            Some(Command::AutofillCredentials),
            Some(Command::PromptCredentials),
            Some(Command::ForgetCredentials)
        ]
    );
    assert!(labels(credentials).iter().all(|(_, _, enabled)| *enabled));
    let no_prompt = State {
        credentials: CredentialState {
            can_autofill: false,
            ..state.credentials.clone()
        },
        ..state.clone()
    };
    assert_eq!(
        labels(menu(Action::Credentials, &no_prompt))[0],
        ("Autofill saved credentials".into(), false, false)
    );
    let blocked = State {
        input_blocked: true,
        ..state.clone()
    };
    assert!(
        labels(menu(Action::Credentials, &blocked))
            .iter()
            .all(|(_, _, enabled)| !enabled)
    );
    assert_eq!(
        labels(menu(Action::Files, &state)).last().unwrap().0,
        "Sent 2 files"
    );
    assert!(menu(Action::Settings, &state).is_empty());
}

fn listing() -> crate::toolbox::Snapshot {
    use meshrmm_protocol::{ScriptLanguage, ToolboxFile, ToolboxListing, ToolboxScript};
    let script = |id: &str, name: &str, folder: &str| ToolboxScript {
        id: id.into(),
        name: name.into(),
        folder: folder.into(),
        language: ScriptLanguage::Powershell,
        description: String::new(),
        shared: true,
    };
    crate::toolbox::Snapshot {
        available: true,
        listing: Some(ToolboxListing {
            scripts: vec![
                script("top", "Top level", ""),
                script("disk", "Disk report", "Maintenance/Disk"),
                script("temp", "Clear temp", "Maintenance"),
            ],
            files: vec![ToolboxFile {
                id: "setup".into(),
                name: "setup.exe".into(),
                folder: "Installers".into(),
                size_bytes: 3 * 1024 * 1024 / 2,
                shared: false,
            }],
        }),
        status: "Saved C:\\Users\\ada\\Documents\\setup.exe".into(),
        ..Default::default()
    }
}

/// The labels of `entries`, with submenus' entries indented below them.
fn outline(entries: &[MenuEntry], depth: usize, lines: &mut Vec<String>) {
    for entry in entries {
        let indent = "  ".repeat(depth);
        match entry {
            MenuEntry::Item { label, command, .. } => lines.push(format!(
                "{indent}{label}{}",
                if command.is_some() { "" } else { " (status)" }
            )),
            MenuEntry::Separator => lines.push(format!("{indent}-")),
            MenuEntry::Submenu { label, entries } => {
                lines.push(format!("{indent}{label} >"));
                outline(entries, depth + 1, lines);
            }
        }
    }
}

#[test]
fn the_toolbox_menu_nests_folders_and_offers_both_accounts() {
    let entries = toolbox_menu(&listing());
    let mut lines = Vec::new();
    outline(&entries, 0, &mut lines);
    assert_eq!(
        lines,
        [
            "Run a script (status)",
            "Maintenance >",
            "  Disk >",
            "    Disk report >",
            "      As the signed-in user",
            "      As SYSTEM",
            "  Clear temp >",
            "    As the signed-in user",
            "    As SYSTEM",
            "Top level >",
            "  As the signed-in user",
            "  As SYSTEM",
            "-",
            "Send a file to Documents (status)",
            "Installers >",
            "  setup.exe (1.5 MiB)",
            "-",
            "Refresh the toolbox",
            "Saved C:\\Users\\ada\\Documents\\setup.exe (status)",
        ]
    );
    // Commands are numbered in that order, submenus included, and name
    // items by their place in the listing.
    let commands = commands(&entries);
    assert_eq!(commands.len(), lines.len());
    assert_eq!(
        commands[4],
        Some(Command::RunScript {
            index: 1,
            run_as: RunAs::User
        })
    );
    assert_eq!(
        commands[8],
        Some(Command::RunScript {
            index: 2,
            run_as: RunAs::System
        })
    );
    assert_eq!(
        commands[11],
        Some(Command::RunScript {
            index: 0,
            run_as: RunAs::System
        })
    );
    assert_eq!(commands[15], Some(Command::SendToolboxFile(0)));
    assert_eq!(commands[17], Some(Command::RefreshToolbox));
    assert_eq!(commands[3], None, "a submenu is not a command");
}

#[test]
fn the_toolbox_menu_explains_an_empty_or_missing_toolbox() {
    let mut empty = listing();
    empty.listing = Some(Default::default());
    empty.status.clear();
    let mut lines = Vec::new();
    outline(&toolbox_menu(&empty), 0, &mut lines);
    assert_eq!(
        lines,
        [
            "Run a script (status)",
            "No scripts yet. Add them in the dashboard's Toolbox. (status)",
            "-",
            "Send a file to Documents (status)",
            "No files yet. Upload them in the dashboard's Toolbox. (status)",
            "-",
            "Refresh the toolbox",
        ]
    );
    let failed = crate::toolbox::Snapshot {
        available: true,
        error: Some("the remote session has ended".into()),
        ..Default::default()
    };
    let mut lines = Vec::new();
    outline(&toolbox_menu(&failed), 0, &mut lines);
    assert_eq!(
        lines[0],
        "The toolbox could not be loaded: the remote session has ended (status)"
    );
    let loading = crate::toolbox::Snapshot {
        available: true,
        loading: true,
        ..Default::default()
    };
    let entries = toolbox_menu(&loading);
    assert!(
        matches!(&entries[0], MenuEntry::Item { label, .. } if label == "Loading the toolbox…")
    );
    assert!(
        matches!(entries.last(), Some(MenuEntry::Item { enabled: false, .. })),
        "a refresh waits for the one running"
    );
}

#[test]
fn the_toolbox_item_shows_progress_and_waits_for_the_session() {
    let item = |state: &State| {
        items(state)
            .into_iter()
            .find(|item| item.action == Action::Toolbox)
            .unwrap()
    };
    let mut state = state();
    let unavailable = item(&state);
    assert!(!unavailable.enabled);
    state.toolbox_available = true;
    state.toolbox_busy = true;
    state.toolbox_status = "Running Disk report…".into();
    let busy = item(&state);
    assert!(busy.enabled && busy.active && busy.menu);
    assert_eq!(busy.tooltip, "Toolbox: Running Disk report…");
}

fn stored(credentials: &[(&str, &str)]) -> crate::stored_credentials::Snapshot {
    use meshrmm_protocol::{CredentialOwner, SessionCredential, SessionCredentials};
    crate::stored_credentials::Snapshot {
        available: true,
        listing: Some(SessionCredentials {
            unavailable: None,
            credentials: credentials
                .iter()
                .map(|(name, username)| SessionCredential {
                    id: name.to_lowercase(),
                    name: (*name).into(),
                    username: (*username).into(),
                    owner: CredentialOwner::Company,
                })
                .collect(),
        }),
        ..Default::default()
    }
}

/// A state whose session shows a Windows prompt that stored credentials,
/// but not the endpoint's own, can fill.
fn prompt_ready() -> State {
    let mut state = state();
    state.credentials.available = true;
    state.credentials.prompt_ready = true;
    state
}

/// The labels and whether each is enabled, with `(status)` on status lines.
fn enabled_outline(entries: &[MenuEntry]) -> Vec<(String, bool)> {
    entries
        .iter()
        .map(|entry| match entry {
            MenuEntry::Item {
                label,
                enabled,
                command,
                ..
            } => (
                if command.is_some() {
                    label.clone()
                } else {
                    format!("{label} (status)")
                },
                *enabled,
            ),
            MenuEntry::Separator => ("-".into(), false),
            MenuEntry::Submenu { label, .. } => (format!("{label} >"), true),
        })
        .collect()
}

#[test]
fn the_key_menu_offers_stored_credentials_while_a_prompt_shows() {
    let mut offered = stored(&[
        ("Local admin", r".\Administrator"),
        ("Domain admin", r"CONTOSO\admin"),
    ]);
    offered.status = "Sent “Local admin” to the prompt. Review the account and sign in.".into();
    let entries = credentials_menu(&prompt_ready(), &offered);
    assert_eq!(
        enabled_outline(&entries),
        [
            ("Autofill saved credentials".into(), false),
            ("Prompt for credentials".into(), true),
            ("Forget saved credentials".into(), false),
            ("-".into(), false),
            ("Fill a stored credential (status)".into(), false),
            (r"Local admin (.\Administrator)".into(), true),
            (r"Domain admin (CONTOSO\admin)".into(), true),
            (
                "Sent “Local admin” to the prompt. Review the account and sign in. (status)".into(),
                false
            ),
        ]
    );
    // Commands are numbered in that order and name credentials by their
    // place in the listing.
    assert_eq!(
        commands(&entries),
        [
            Some(Command::AutofillCredentials),
            Some(Command::PromptCredentials),
            Some(Command::ForgetCredentials),
            None,
            None,
            Some(Command::FillStoredCredential(0)),
            Some(Command::FillStoredCredential(1)),
            None,
        ]
    );

    let fill_enabled = |state: &State, offered: &crate::stored_credentials::Snapshot| {
        credentials_menu(state, offered)
            .iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item {
                    command: Some(Command::FillStoredCredential(_)),
                    enabled,
                    ..
                } => Some(*enabled),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let offered = stored(&[("Local admin", r".\Administrator")]);
    assert_eq!(fill_enabled(&prompt_ready(), &offered), [true]);
    // No supported prompt shows.
    let mut no_prompt = prompt_ready();
    no_prompt.credentials.prompt_ready = false;
    assert_eq!(fill_enabled(&no_prompt, &offered), [false]);
    assert_eq!(
        enabled_outline(&credentials_menu(&no_prompt, &offered))
            .last()
            .unwrap()
            .0,
        "Available while a Windows sign-in or UAC prompt shows (status)"
    );
    // The technician's input is blocked.
    let blocked = State {
        input_blocked: true,
        ..prompt_ready()
    };
    assert_eq!(fill_enabled(&blocked, &offered), [false]);
    // A fill is in progress.
    let busy = crate::stored_credentials::Snapshot {
        busy: true,
        status: "Filling “Local admin”…".into(),
        ..offered.clone()
    };
    assert_eq!(fill_enabled(&prompt_ready(), &busy), [false]);
}

#[test]
fn macs_and_linux_computers_offer_autofill_and_stored_credentials() {
    let offered = stored(&[("Local admin", "admin")]);
    for (device, hint) in [
        (
            DevicePlatform::Macos,
            "Available while the login window, the lock screen or an authorization dialog asks for a password (status)",
        ),
        (
            DevicePlatform::Linux,
            "Available while a login screen, a lock screen or a polkit dialog other than GNOME's asks for a password (status)",
        ),
    ] {
        let mut state = prompt_ready();
        state.device = Some(device);
        state.credentials.saved = true;
        state.credentials.can_autofill = true;
        assert_eq!(
            enabled_outline(&credentials_menu(&state, &offered)),
            [
                ("Autofill saved credentials".into(), true),
                ("Prompt for credentials".into(), true),
                ("Forget saved credentials".into(), true),
                ("-".into(), false),
                ("Fill a stored credential (status)".into(), false),
                ("Local admin (admin)".into(), true),
            ],
            "{device:?}"
        );
        state.credentials.prompt_ready = false;
        state.credentials.can_autofill = false;
        assert_eq!(
            enabled_outline(&credentials_menu(&state, &offered)),
            [
                ("Autofill saved credentials".into(), false),
                ("Prompt for credentials".into(), true),
                ("Forget saved credentials".into(), true),
                ("-".into(), false),
                ("Fill a stored credential (status)".into(), false),
                ("Local admin (admin)".into(), false),
                (hint.into(), false),
            ],
            "{device:?}"
        );
        // Without a session to ask the server, the menu is autofill's alone.
        assert_eq!(
            enabled_outline(&credentials_menu(&state, &Default::default())),
            [
                ("Autofill saved credentials".into(), false),
                ("Prompt for credentials".into(), true),
                ("Forget saved credentials".into(), true),
            ],
            "{device:?}"
        );
    }
}

#[test]
fn the_key_menu_explains_missing_stored_credentials() {
    let stored_lines = |offered: &crate::stored_credentials::Snapshot| {
        enabled_outline(&credentials_menu(&prompt_ready(), offered))
            .into_iter()
            .skip(4)
            .map(|(label, _)| label)
            .collect::<Vec<_>>()
    };
    let unavailable = crate::stored_credentials::Snapshot {
        available: true,
        listing: Some(meshrmm_protocol::SessionCredentials {
            unavailable: Some("Credential passthrough is turned off in Settings.".into()),
            credentials: Vec::new(),
        }),
        ..Default::default()
    };
    assert_eq!(
        stored_lines(&unavailable),
        ["Credential passthrough is turned off in Settings. (status)"]
    );
    let loading = crate::stored_credentials::Snapshot {
        available: true,
        loading: true,
        ..Default::default()
    };
    assert_eq!(
        stored_lines(&loading),
        ["Loading stored credentials… (status)"]
    );
    let failed = crate::stored_credentials::Snapshot {
        available: true,
        error: Some("the remote session has ended".into()),
        ..Default::default()
    };
    assert_eq!(
        stored_lines(&failed),
        ["Stored credentials could not be loaded: the remote session has ended (status)"]
    );
    assert_eq!(
        stored_lines(&stored(&[])),
        ["No stored credentials for this device. Add them in the website. (status)"]
    );
    // Without a session to ask the server, the menu is autofill's alone,
    // as the generic menu builds it.
    let state = prompt_ready();
    let alone = credentials_menu(&state, &Default::default());
    assert_eq!(alone.len(), 3);
    assert_eq!(alone, menu(Action::Credentials, &state));
}

#[test]
fn the_key_badge_shows_when_a_prompt_can_be_filled() {
    let key = |state: &State| {
        items(state)
            .into_iter()
            .find(|item| item.action == Action::Credentials)
            .unwrap()
    };
    let mut state = prompt_ready();
    assert_eq!(key(&state).badge, None, "nothing to fill it with");
    state.stored_credentials_offered = true;
    assert_eq!(key(&state).badge, Some(Badge::Attention));
    state.credentials.prompt_ready = false;
    assert_eq!(key(&state).badge, None, "no prompt to fill");
    state.credentials.message = "Waiting for the remote user…".into();
    state.stored_credentials_status = "Filling “Local admin”…".into();
    assert_eq!(
        key(&state).tooltip,
        "Credentials: Waiting for the remote user… · Filling “Local admin”…"
    );
}
