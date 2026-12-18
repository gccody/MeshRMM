//! macOS's Local Network privacy. Since macOS 15 an app needs the user's
//! permission to connect to addresses on the local network, such as a
//! MeshRMM server or a remote computer on the same LAN. The first such
//! connection shows the system's prompt and fails at once with "No route to
//! host" while the prompt is open; once the user allows it, connections
//! succeed. The viewer waits for that answer instead of failing, and says
//! where to turn the permission on when it was refused.
use std::time::Duration;

/// How long the viewer waits for the user to answer macOS's prompt.
pub const WAIT: Duration = Duration::from_secs(120);

/// How often it tries again while it waits.
pub const RETRY: Duration = Duration::from_secs(1);

/// What to tell a user whose Mac refuses the viewer the local network.
pub const REFUSED: &str = "macOS isn't letting MeshRMM Remote reach your local network. Turn on MeshRMM Remote in System Settings → Privacy & Security → Local Network, then connect again.";

/// macOS's `EHOSTUNREACH`, which a connection refused by Local Network
/// privacy fails with.
const EHOSTUNREACH: i32 = 65;

/// Whether `error` is macOS refusing the viewer the local network.
pub fn refused(error: &anyhow::Error) -> bool {
    cfg!(target_os = "macos") && unreachable_host(error)
}

fn unreachable_host(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            == Some(EHOSTUNREACH)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreachable_host_anywhere_in_the_chain_is_recognised() {
        let blocked = anyhow::Error::new(std::io::Error::from_raw_os_error(EHOSTUNREACH))
            .context("tcp connect error")
            .context("session API request failed");
        assert!(unreachable_host(&blocked));
        assert_eq!(refused(&blocked), cfg!(target_os = "macos"));
        let other =
            anyhow::Error::new(std::io::Error::from_raw_os_error(61)).context("tcp connect error");
        assert!(!unreachable_host(&other));
        assert!(!unreachable_host(&anyhow::anyhow!("no route")));
    }
}
