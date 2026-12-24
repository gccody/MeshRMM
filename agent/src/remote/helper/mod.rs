//! The installed Agent's session helpers and the coordinator's link to them.
//! The root coordinator runs outside every graphical session, so a helper in
//! each session captures it and shows the session's windows. On macOS launchd
//! starts the helpers, which connect to the coordinator's socket, and each
//! helper injects input into its session; on Linux the coordinator starts one
//! in each logind session itself and, since only root may open `/dev/uinput`,
//! keeps the input descriptors and does the injection itself.
pub(crate) mod coordinator;
pub(crate) mod host;
#[cfg(target_os = "macos")]
mod peer;
pub(crate) mod protocol;

#[cfg(target_os = "linux")]
pub(crate) use crate::remote::linux as platform;
#[cfg(target_os = "macos")]
pub(crate) use crate::remote::macos as platform;

/// The helper socket. Only a development build may move it: a user can set
/// the environment launchd starts their helper with, and the helper, which
/// may see and control the screen, does what the socket's owner asks.
#[cfg(target_os = "macos")]
pub(crate) fn socket_path() -> std::path::PathBuf {
    std::env::var_os("MESHRMM_HELPER_SOCKET")
        .filter(|_| cfg!(debug_assertions))
        .map_or_else(
            || crate::installer::HELPER_SOCKET.into(),
            std::path::PathBuf::from,
        )
}

/// The size of the virtual display a Mac or Linux session adds when it has
/// no monitor, as the viewer chose it, and whether the running stream shows
/// one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VirtualDisplaySize {
    pub resolution: meshrmm_protocol::HeadlessResolution,
    pub shown: bool,
}

impl VirtualDisplaySize {
    /// Sets the size the next stream asks for. Returns true when the running
    /// stream shows a virtual display of another size, which only a new
    /// stream can resize.
    pub(crate) fn set(&mut self, resolution: meshrmm_protocol::HeadlessResolution) -> bool {
        if !resolution.valid() {
            tracing::warn!(
                width = resolution.width,
                height = resolution.height,
                "ignoring an unsupported virtual display size"
            );
            return false;
        }
        let changed = resolution != self.resolution;
        self.resolution = resolution;
        changed && self.shown
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::HeadlessResolution;

    use super::VirtualDisplaySize;

    #[test]
    fn only_a_shown_virtual_display_restarts_the_stream_for_a_new_size() {
        let mut size = VirtualDisplaySize::default();
        assert_eq!(size.resolution, HeadlessResolution::HD);
        // With a real monitor the size is kept for later.
        assert!(!size.set(HeadlessResolution::new(1920, 1080)));
        assert_eq!(size.resolution, HeadlessResolution::new(1920, 1080));
        size.shown = true;
        assert!(!size.set(HeadlessResolution::new(1920, 1080)));
        assert!(size.set(HeadlessResolution::new(2560, 1440)));
        // A size no driver accepts changes nothing.
        assert!(!size.set(HeadlessResolution::new(100, 100)));
        assert_eq!(size.resolution, HeadlessResolution::new(2560, 1440));
    }
}
