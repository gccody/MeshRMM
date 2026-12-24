use tokio::time::{Duration, Instant};

use super::*;

pub(crate) const PERMISSION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// `Permission` represents a TURN permission. TURN permissions mimic the address-restricted
/// filtering mechanism of NATs that comply with [RFC4787].
///
/// MeshRMM: it holds when it ends, rather than a task that removes it then.
/// See MESHRMM.md.
///
/// https://tools.ietf.org/html/rfc5766#section-2.3
pub struct Permission {
    pub(crate) addr: SocketAddr,
    pub(crate) expires_at: Instant,
}

impl Permission {
    /// Creates a new [`Permission`], which lasts for `PERMISSION_TIMEOUT`.
    pub fn new(addr: SocketAddr) -> Self {
        Permission {
            addr,
            expires_at: Instant::now() + PERMISSION_TIMEOUT,
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        Instant::now() < self.expires_at
    }
}
