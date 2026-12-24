//! Who connected to the coordinator's helper socket, which every user of the
//! Mac can reach.
//!
//! A helper gets credentials to fill, and what it says of its session's
//! prompts is believed, so only the Agent's own code may be one. The path of
//! the peer's program says too little: whoever may start the Agent's program
//! could load code of their own into it. The kernel keeps each process's
//! code directory hash, which covers all of its code and the flags it was
//! signed with. A peer has to have the coordinator's own. Every build is
//! signed with the hardened runtime (`scripts/macos-signing.sh`), so macOS
//! lets nothing load libraries into such a process or debug it, unless System
//! Integrity Protection is off.
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use anyhow::{Context, bail};

// From <sys/codesign.h>, which libc leaves out.
const CS_OPS_STATUS: libc::c_uint = 0;
const CS_OPS_CDHASH: libc::c_uint = 5;
const CS_VALID: u32 = 0x0000_0001;
const CS_RUNTIME: u32 = 0x0001_0000;
const CS_DEBUGGED: u32 = 0x1000_0000;

/// The kernel's name for one process, which no later process with the same
/// ID shares: an `audit_token_t`.
type AuditToken = [u32; 8];
type CodeHash = [u8; 20];

unsafe extern "C" {
    fn csops(
        pid: libc::pid_t,
        operation: libc::c_uint,
        buffer: *mut libc::c_void,
        length: libc::size_t,
    ) -> libc::c_int;
    fn csops_audittoken(
        pid: libc::pid_t,
        operation: libc::c_uint,
        buffer: *mut libc::c_void,
        length: libc::size_t,
        token: *const AuditToken,
    ) -> libc::c_int;
}

/// Which code a process runs, as the kernel holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Code {
    hash: CodeHash,
    flags: u32,
}

impl Code {
    /// This process's own.
    pub(super) fn own() -> anyhow::Result<Self> {
        let code = Self::read(None).context("the Agent's program isn't code signed")?;
        if code.flags & CS_RUNTIME == 0 {
            tracing::warn!(
                "the Agent is signed without the hardened runtime, so other programs can pose as its session helpers"
            );
        }
        Ok(code)
    }

    /// The process `token` names, or this one.
    fn read(token: Option<&AuditToken>) -> anyhow::Result<Self> {
        let query = |operation, buffer: *mut libc::c_void, length| {
            // SAFETY: `buffer` is writable for `length` bytes, which is what
            // the operation writes, and the token outlives the call.
            let result = unsafe {
                match token {
                    Some(token) => {
                        csops_audittoken(pid_of(token), operation, buffer, length, token)
                    }
                    None => csops(libc::getpid(), operation, buffer, length),
                }
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        let mut flags = 0_u32;
        query(CS_OPS_STATUS, (&raw mut flags).cast(), size_of::<u32>())?;
        let mut hash = CodeHash::default();
        query(CS_OPS_CDHASH, hash.as_mut_ptr().cast(), hash.len())?;
        Ok(Self { hash, flags })
    }

    /// Whether `peer` runs this same code, with nothing changed in it.
    fn admits(&self, peer: &Self) -> bool {
        peer.hash == self.hash && peer.flags & CS_VALID != 0 && peer.flags & CS_DEBUGGED == 0
    }
}

/// The user a helper runs as, once its code is known to be `own`.
pub(super) fn identify(stream: &UnixStream, own: &Code) -> anyhow::Result<u32> {
    let mut token = AuditToken::default();
    let mut length = size_of::<AuditToken>() as libc::socklen_t;
    // SAFETY: the descriptor is a connected socket and the token is writable
    // for `length` bytes.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            (&raw mut token).cast(),
            &mut length,
        )
    };
    if result != 0 || length as usize != size_of::<AuditToken>() {
        return Err(std::io::Error::last_os_error()).context("could not identify the helper");
    }
    let pid = pid_of(&token);
    let code =
        Code::read(Some(&token)).with_context(|| format!("process {pid} isn't code signed"))?;
    if !own.admits(&code) {
        bail!("process {pid} doesn't run this Agent's code");
    }
    // Its effective user.
    Ok(token[1])
}

fn pid_of(token: &AuditToken) -> libc::pid_t {
    token[5] as libc::pid_t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_running_the_same_code_is_admitted() {
        let own = Code::own().unwrap();
        let (coordinator, _helper) = UnixStream::pair().unwrap();
        // SAFETY: geteuid has no preconditions.
        assert_eq!(identify(&coordinator, &own).unwrap(), unsafe {
            libc::geteuid()
        });
    }

    #[test]
    fn other_or_changed_code_is_refused() {
        let own = Code {
            hash: [7; 20],
            flags: CS_VALID | CS_RUNTIME,
        };
        assert!(own.admits(&own));
        for other in [
            Code {
                hash: [8; 20],
                ..own
            },
            Code { flags: 0, ..own },
            Code {
                flags: own.flags | CS_DEBUGGED,
                ..own
            },
        ] {
            assert!(!own.admits(&other), "{other:?}");
        }

        // A system program at the other end of a real socket.
        let directory = std::env::temp_dir().join(format!("meshrmm-peer-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("socket");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut child = std::process::Command::new("/usr/bin/nc")
            .arg("-U")
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (stream, _) = listener.accept().unwrap();
        let refused = identify(&stream, &Code::own().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("doesn't run this Agent's code")
        );
    }
}
