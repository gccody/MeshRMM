//! The Agent's icon in the desktop's tray while a session helper runs, as
//! the Windows Agent keeps one in the notification area. It is a
//! StatusNotifierItem, which KDE Plasma, Ubuntu's GNOME (through its
//! AppIndicator extension) and other StatusNotifierItem trays show.
//! During a remote session, clicking it opens the chat window, and otherwise
//! the support window. Its menu has what the user can do
//! (`support/menu.rs`), as a `com.canonical.dbusmenu`, which GNOME opens on
//! a click.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::support_window::SupportWindow;
use crate::remote::support::menu::{Action, Entry};
use anyhow::Context;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Type, Value};

pub(super) const ICON: &[u8] = include_bytes!("../../../assets/tray.ico");
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
/// How often a changed menu or chat is looked for.
const CHAT_CHECK: Duration = Duration::from_secs(1);

/// What a click on the icon does, and whether it can do it now.
pub(crate) trait TrayChat: Send + Sync + 'static {
    fn chat_available(&self) -> bool;
    fn open_chat(&self);
}

/// An ARGB32 image as the item's properties carry it: width, height and the
/// pixels in network byte order.
type Pixmap = (i32, i32, Vec<u8>);

struct Item {
    support: Arc<SupportWindow>,
    icon: Vec<Pixmap>,
}

fn tooltip(chat_available: bool) -> &'static str {
    if chat_available {
        "Click to chat with the remote viewer"
    } else {
        "MeshRMM Agent is running"
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "meshrmm-agent"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        "MeshRMM Agent"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.icon.clone()
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        (
            String::new(),
            Vec::new(),
            "MeshRMM Agent".to_owned(),
            tooltip(self.support.chat_available()).to_owned(),
        )
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        ObjectPath::from_static_str_unchecked(MENU_PATH).into()
    }

    fn activate(&self, _x: i32, _y: i32) {
        if self.support.chat_available() {
            self.support.act(Action::Chat);
        } else {
            self.support.open();
        }
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        self.activate(x, y);
    }

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// One entry of the menu's layout: its ID, properties and child entries.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Type, Value, OwnedValue)]
struct Layout {
    id: i32,
    properties: HashMap<String, OwnedValue>,
    children: Vec<OwnedValue>,
}

fn text(value: &str) -> OwnedValue {
    OwnedValue::from(zbus::zvariant::Str::from(value.to_owned()))
}

/// The properties of the item an entry becomes.
fn properties(entry: &Entry) -> HashMap<String, OwnedValue> {
    // An underscore marks an access key unless it is doubled.
    let labelled = |label: &str, enabled: bool| {
        HashMap::from([
            ("label".to_owned(), text(&label.replace('_', "__"))),
            ("enabled".to_owned(), OwnedValue::from(enabled)),
        ])
    };
    match entry {
        Entry::Item(label, _) => labelled(label, true),
        Entry::Text(label) => labelled(label, false),
        Entry::Submenu(label, _) => {
            let mut properties = labelled(label, true);
            properties.insert("children-display".to_owned(), text("submenu"));
            properties
        }
        Entry::Separator => HashMap::from([("type".to_owned(), text("separator"))]),
    }
}

/// The menu's root, as an entry.
fn root(entries: Vec<Entry>) -> Entry {
    Entry::Submenu(String::new(), entries)
}

/// The layout of `entry`, whose ID is `id` and whose children's start at
/// `*next`.
fn layout(entry: &Entry, id: i32, next: &mut i32) -> Layout {
    Layout {
        id,
        properties: properties(entry),
        children: match entry {
            Entry::Submenu(_, entries) => entries
                .iter()
                .filter_map(|entry| {
                    let id = *next;
                    *next += 1;
                    OwnedValue::try_from(Value::from(layout(entry, id, next))).ok()
                })
                .collect(),
            _ => Vec::new(),
        },
    }
}

/// `entry` and the ones in it, in the order [`layout`] numbers them.
fn flattened(entry: &Entry) -> Vec<&Entry> {
    let mut all = vec![entry];
    if let Entry::Submenu(_, entries) = entry {
        all.extend(entries.iter().flat_map(flattened));
    }
    all
}

/// The entries a host was last given, and their IDs.
struct Shown {
    root: Entry,
    /// What the IDs are counted from; the root's is always 0. Changed
    /// entries get new ones: Plasma keeps what it knows of an ID, so a used
    /// one would show the old item, and a late click would do the wrong
    /// thing.
    base: i32,
}

impl Shown {
    fn new(entries: Vec<Entry>) -> Self {
        Self {
            root: root(entries),
            base: 0,
        }
    }

    fn update(&mut self, entries: Vec<Entry>) {
        let root = root(entries);
        if root != self.root {
            let used = self.base + flattened(&self.root).len() as i32;
            *self = Self { root, base: used };
        }
    }

    /// Every entry with its ID.
    fn entries(&self) -> impl Iterator<Item = (i32, &Entry)> {
        let ids = std::iter::once(0).chain(self.base + 1..);
        ids.zip(flattened(&self.root))
    }

    fn find(&self, id: i32) -> Option<&Entry> {
        self.entries()
            .find_map(|(other, entry)| (other == id).then_some(entry))
    }

    fn layout(&self, id: i32) -> Option<Layout> {
        let mut next = if id == 0 { self.base } else { id } + 1;
        Some(layout(self.find(id)?, id, &mut next))
    }
}

struct Menu {
    support: Arc<SupportWindow>,
    shown: Mutex<Shown>,
    /// Counts layout changes, which hosts fetch again.
    revision: Arc<AtomicU32>,
}

impl Menu {
    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, Layout) {
        let revision = self.revision.load(Ordering::SeqCst);
        let mut shown = self.shown();
        if parent_id == 0 {
            shown.update(self.support.entries());
        }
        let layout = shown.layout(parent_id).unwrap_or_else(|| Layout {
            id: parent_id,
            properties: HashMap::new(),
            children: Vec::new(),
        });
        (revision, layout)
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        self.shown()
            .entries()
            .filter(|(id, _)| ids.is_empty() || ids.contains(id))
            .map(|(id, entry)| (id, properties(entry)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        self.shown()
            .find(id)
            .and_then(|entry| properties(entry).remove(name))
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!("no property {name} on item {id}"))
            })
    }

    fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let action = match self.shown().find(id) {
            Some(Entry::Item(_, action)) => action.clone(),
            _ => return,
        };
        self.support.act(action);
    }

    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, event_id, data, timestamp) in events {
            self.event(id, &event_id, data, timestamp);
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

/// The icon, shown until dropped.
pub(crate) struct Tray {
    _connection: zbus::blocking::Connection,
    stopped: Arc<AtomicBool>,
}

impl Tray {
    /// Puts the icon in the tray, now and whenever a tray host starts again.
    pub(crate) fn start(support: Arc<SupportWindow>) -> anyhow::Result<Self> {
        let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let item = Item {
            support: Arc::clone(&support),
            icon: icon_pixmaps(),
        };
        let revision = Arc::new(AtomicU32::new(1));
        let menu = Menu {
            support: Arc::clone(&support),
            shown: Mutex::new(Shown::new(support.entries())),
            revision: Arc::clone(&revision),
        };
        let connection = zbus::blocking::connection::Builder::session()?
            .name(name.as_str())?
            .serve_at(ITEM_PATH, item)?
            .serve_at(MENU_PATH, menu)?
            .build()
            .context("could not connect to the session's D-Bus")?;
        // Another session of the same user may have it already.
        if let Err(error) = super::support_window::serve_launcher(&connection, Arc::clone(&support))
        {
            tracing::info!(%error, "the application launcher opens another session's window");
        }
        let stopped = Arc::new(AtomicBool::new(false));
        // The watcher may start after the helper, or restart with the shell.
        let changes = zbus::blocking::fdo::DBusProxy::new(&connection)?
            .receive_name_owner_changed_with_args(&[(0, WATCHER)])?;
        let (registering, item_name) = (connection.clone(), name.clone());
        std::thread::Builder::new()
            .name("meshrmm-tray-watcher".into())
            .spawn(move || {
                register(&registering, &item_name);
                for change in changes {
                    if change.args().is_ok_and(|args| args.new_owner().is_some()) {
                        register(&registering, &item_name);
                    }
                }
            })?;
        let (updating, running) = (connection.clone(), Arc::clone(&stopped));
        std::thread::Builder::new()
            .name("meshrmm-tray-tooltip".into())
            .spawn(move || {
                let mut available = support.chat_available();
                let mut menu = 0;
                support.client().changed(&mut menu);
                while !running.load(Ordering::SeqCst) {
                    std::thread::sleep(CHAT_CHECK);
                    let now = support.chat_available();
                    let chat_changed = std::mem::replace(&mut available, now) != now;
                    let menu_changed = support.client().changed(&mut menu);
                    let server = updating.object_server();
                    if chat_changed && let Ok(item) = server.interface::<_, Item>(ITEM_PATH) {
                        let _ = zbus::block_on(Item::new_tool_tip(item.signal_emitter()));
                    }
                    if !(chat_changed || menu_changed) {
                        continue;
                    }
                    let revision = revision.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Ok(menu) = server.interface::<_, Menu>(MENU_PATH) {
                        let _ = zbus::block_on(Menu::layout_updated(
                            menu.signal_emitter(),
                            revision,
                            0,
                        ));
                    }
                }
            })?;
        Ok(Self {
            _connection: connection,
            stopped,
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

/// Asks the tray host to show the item. Without one, such as GNOME without
/// its AppIndicator extension, nothing is shown.
fn register(connection: &zbus::blocking::Connection, name: &str) {
    match connection.call_method(
        Some(WATCHER),
        WATCHER_PATH,
        Some(WATCHER),
        "RegisterStatusNotifierItem",
        &(name,),
    ) {
        Ok(_) => tracing::info!("the Agent's icon is in the tray"),
        Err(error) => tracing::info!(%error, "this desktop shows no tray icons"),
    }
}

/// The tray icon as ARGB32 pixmaps: the Windows icon's 32-bit image, which
/// stores its rows bottom up as BGRA.
fn icon_pixmaps() -> Vec<Pixmap> {
    pixmap_from_ico(ICON).into_iter().collect()
}

/// The tray icon as RGBA rows, top down, with its width and height, for the
/// Agent's windows.
pub(super) fn icon_rgba() -> Option<(u32, u32, Vec<u8>)> {
    let (width, height, argb) = pixmap_from_ico(ICON)?;
    let rgba = argb
        .chunks_exact(4)
        .flat_map(|pixel| [pixel[1], pixel[2], pixel[3], pixel[0]])
        .collect();
    Some((width as u32, height as u32, rgba))
}

/// The tray icon as a PNG, for the desktop entry, which names the icon the
/// desktop shows for the Agent's windows.
pub(crate) fn icon_png() -> anyhow::Result<Vec<u8>> {
    let (width, height, rgba) =
        icon_rgba().ok_or_else(|| anyhow::anyhow!("the Agent's icon does not decode"))?;
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(png)
}

pub(super) fn pixmap_from_ico(ico: &[u8]) -> Option<Pixmap> {
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            ico.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    // The first directory entry's image.
    let offset = word(18)? as usize;
    let header = word(offset)? as usize;
    let width = word(offset + 4)? as usize;
    // The height counts the colour image and its mask.
    let height = word(offset + 8)? as usize / 2;
    let bits = u16::from_le_bytes(ico.get(offset + 14..offset + 16)?.try_into().ok()?);
    if bits != 32 || width == 0 || height == 0 {
        return None;
    }
    let pixels = ico.get(offset + header..offset + header + width * height * 4)?;
    let mut argb = Vec::with_capacity(width * height * 4);
    for row in pixels.chunks_exact(width * 4).rev() {
        for pixel in row.chunks_exact(4) {
            argb.extend_from_slice(&[pixel[3], pixel[2], pixel[1], pixel[0]]);
        }
    }
    Some((width as i32, height as i32, argb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_is_a_32_pixel_argb_image() {
        let (width, height, pixels) = pixmap_from_ico(ICON).expect("the tray icon decodes");
        assert_eq!((width, height), (32, 32));
        assert_eq!(pixels.len(), 32 * 32 * 4);
        // Not blank: some pixels are opaque.
        assert!(pixels.chunks_exact(4).any(|pixel| pixel[0] == 255));
        assert!(pixmap_from_ico(&ICON[..40]).is_none());
    }

    #[test]
    fn the_icon_encodes_as_a_png() {
        let png = icon_png().unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let reader = decoder.read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (32, 32));
        assert_eq!(reader.info().color_type, png::ColorType::Rgba);
    }

    #[test]
    fn rows_are_turned_top_down_and_bytes_into_argb() {
        // A 1 by 2 image: bottom row blue, top row red, in BGRA, then the mask.
        let mut ico = vec![0, 0, 1, 0, 1, 0, 1, 2, 0, 0, 1, 0, 32, 0];
        ico.extend_from_slice(&48_u32.to_le_bytes());
        ico.extend_from_slice(&22_u32.to_le_bytes());
        for word in [40_u32, 1, 4] {
            ico.extend_from_slice(&word.to_le_bytes());
        }
        ico.extend_from_slice(&[1, 0, 32, 0]);
        ico.extend_from_slice(&[0; 24]);
        ico.extend_from_slice(&[255, 0, 0, 255, 0, 0, 255, 255]);
        let (width, height, pixels) = pixmap_from_ico(&ico).unwrap();
        assert_eq!((width, height), (1, 2));
        assert_eq!(pixels, [255, 255, 0, 0, 255, 0, 0, 255]);
    }

    #[test]
    fn the_menu_layout_has_the_dbusmenu_shape() {
        assert_eq!(Layout::SIGNATURE.to_string(), "(ia{sv}av)");
        let entries = vec![
            Entry::Text("Running".into()),
            Entry::Submenu(
                "Self-service".into(),
                vec![Entry::Item("Fix_it".into(), Action::Help)],
            ),
            Entry::Separator,
            Entry::Item("Chat…".into(), Action::Chat),
        ];
        let mut menu = Shown::new(entries.clone());
        let made = menu.layout(0).unwrap();
        assert_eq!((made.id, made.children.len()), (0, 4));
        let children: Vec<Layout> = made
            .children
            .into_iter()
            .map(|child| Layout::try_from(child).unwrap())
            .collect();
        // Numbered in order, a submenu's items after it.
        assert_eq!(
            children.iter().map(|child| child.id).collect::<Vec<_>>(),
            [1, 2, 4, 5]
        );
        assert!(matches!(menu.find(3), Some(Entry::Item(_, Action::Help))));
        assert!(matches!(menu.find(5), Some(Entry::Item(_, Action::Chat))));
        assert!(menu.find(6).is_none() && menu.find(-1).is_none());
        // A host that asks for one submenu gets it with the same numbers.
        let submenu = menu.layout(2).unwrap();
        let item = Layout::try_from(submenu.children[0].clone()).unwrap();
        assert_eq!(item.id, 3);
        let property = |id: i32, name: &str| properties(menu.find(id).unwrap()).remove(name);
        assert_eq!(property(3, "label"), Some(text("Fix__it")));
        assert_eq!(property(1, "enabled"), Some(OwnedValue::from(false)));
        assert_eq!(property(4, "type"), Some(text("separator")));
        assert_eq!(property(2, "children-display"), Some(text("submenu")));

        // The same entries keep their IDs, and changed ones get unused ones.
        menu.update(entries);
        assert!(menu.find(5).is_some());
        menu.update(vec![Entry::Item("Chat…".into(), Action::Chat)]);
        let made = menu.layout(0).unwrap();
        let item = Layout::try_from(made.children[0].clone()).unwrap();
        assert_eq!((made.id, item.id), (0, 7));
        assert!(matches!(menu.find(7), Some(Entry::Item(_, Action::Chat))));
        assert!((1..=6).all(|id| menu.find(id).is_none()));
    }

    #[test]
    fn the_tooltip_says_when_a_click_opens_chat() {
        assert_eq!(tooltip(false), "MeshRMM Agent is running");
        assert_eq!(tooltip(true), "Click to chat with the remote viewer");
    }
}
