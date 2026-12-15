//! MeshRMM's own LUKS recovery key: one for each open LUKS2 container, in a
//! key slot of its own, escrowed to the server before it is committed. See
//! docs/security-posture.md.
//!
//! LUKS keeps only a hash of each passphrase, so unlike BitLocker's recovery
//! passwords there is nothing to read back and escrow. The Agent adds a key
//! of its own instead: 32 random bytes written as 64 modhex characters in
//! groups of 8 (the format of systemd-cryptenroll's recovery keys, which
//! reads the same on any keyboard layout). Adding a key slot normally takes
//! an existing passphrase, which root doesn't have; the Agent authorizes it
//! with one of:
//!
//! - **the volume key**, when the open mapping's table shows it (`dmsetup
//!   table --showkeys`): LUKS1, or LUKS2 opened without the kernel keyring.
//!   `cryptsetup luksAddKey --volume-key-file` checks it against the
//!   header's digest. LUKS2 opened by a current cryptsetup or systemd keeps
//!   the key in the kernel keyring as a logon key, which no program can
//!   read, and the table shows only its name.
//! - **the TPM2**, when the container has a `systemd-tpm2` token that needs
//!   no PIN and systemd-cryptenroll is 256 or later
//!   (`--unlock-tpm2-device=auto --password`, with the new key in
//!   `$NEWPASSWORD`).
//!
//! The steps, each of which survives the Agent stopping after it:
//!
//! 1. The new key and its ID are written to a file of their own in the
//!    Agent's private state directory before anything else, so a slot is
//!    never added with a key nobody knows.
//! 2. The key slot is added and marked with a `meshrmm-recovery-pending`
//!    token naming the key's ID, so the slot is known to be MeshRMM's even
//!    if that file is lost.
//! 3. The slot is checked to open with the key (`cryptsetup open
//!    --test-passphrase --key-slot`).
//! 4. The key is escrowed (`POST /v1/agents/{id}/recovery-keys`). Until the
//!    server answers with a success, nothing more happens: the key is sent
//!    again at the next check.
//! 5. Committed: a `meshrmm-recovery` token marks the slot.
//! 6. MeshRMM's older slots are removed (`cryptsetup luksKillSlot`, which
//!    takes the new key and refuses unless it opens a slot that remains),
//!    with their tokens. No other slot is ever touched: only slots a MeshRMM
//!    token names and no other token does.
//! 7. The pending token and the file go.
//!
//! A container whose committed key the server asks to replace, or that has
//! none, or that has a pending slot nobody finished, gets a new key the same
//! way. LUKS1 has no tokens to mark MeshRMM's slot with, so it gets no key.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context as _;
use meshrmm_protocol::RecoveryKeyEscrow;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::Escrow;
use crate::remote::monitors::command::{self, Finished};

/// The token that marks MeshRMM's committed key slot.
const TOKEN: &str = "meshrmm-recovery";
/// The token that marks a key slot MeshRMM added and hasn't committed.
const PENDING_TOKEN: &str = "meshrmm-recovery-pending";
const TPM2_TOKEN: &str = "systemd-tpm2";
/// LUKS2's most key slots.
const MAX_KEY_SLOTS: u32 = 32;
/// The first systemd whose cryptenroll can unlock with a TPM2.
const CRYPTENROLL_TPM2_UNLOCK: u32 = 256;
/// How long one tool may take: a TPM2 unseal and an Argon2 key derivation
/// take seconds.
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// How many random bytes a key has, and the alphabet it is written in.
const KEY_BYTES: usize = 32;
const MODHEX: &[u8; 16] = b"cbdefghijklnrtuv";
/// cryptsetup's exit code for a key that opens no slot.
const WRONG_KEY: i32 = 2;

/// One key change at a time: a check given up on may still be running.
static WORKING: Mutex<()> = Mutex::new(());

/// Runs the system's tools; tests stand in for some of them.
pub(super) trait Tools {
    fn run(
        &self,
        program: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> anyhow::Result<Finished>;
}

pub(super) struct System;

impl Tools for System {
    fn run(
        &self,
        program: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> anyhow::Result<Finished> {
        command::run_with(program, arguments, environment, input, TOOL_TIMEOUT)
    }
}

/// An open LUKS container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Container {
    /// Its device-mapper name, such as `luks-…` or `cryptroot`.
    pub mapping: String,
    /// The device its header is on, such as `/dev/nvme0n1p3`.
    pub device: String,
    /// The volume the server files its key under: the first mounted on it.
    pub volume: String,
}

/// What a container's recovery key came to.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    /// The IDs of its committed keys, all escrowed.
    pub key_ids: Vec<String>,
    /// Why it has no committed key, or why a new one isn't committed yet.
    pub problem: Option<String>,
}

/// A key on its way: written before its slot is added, removed once it is
/// committed.
#[derive(Serialize, Deserialize)]
struct Pending {
    key_id: String,
    key: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

/// The files pending keys wait in, one per container by its LUKS UUID.
pub(super) struct Store {
    directory: PathBuf,
}

impl Store {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self, uuid: &str) -> PathBuf {
        self.directory.join(format!("{uuid}.json"))
    }

    fn load(&self, uuid: &str) -> anyhow::Result<Option<Pending>> {
        match std::fs::read(self.path(uuid)) {
            Ok(bytes) => {
                let bytes = Zeroizing::new(bytes);
                Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                    format!("{} is not a pending key", self.path(uuid).display())
                })?))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("could not read the pending recovery key"),
        }
    }

    fn save(&self, uuid: &str, pending: &Pending) -> anyhow::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        std::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))?;
        let bytes = Zeroizing::new(serde_json::to_vec(pending)?);
        crate::installer::replace_file(&self.path(uuid), &bytes)?;
        // The new name must be on disk before the slot it describes is.
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn remove(&self, uuid: &str) -> anyhow::Result<()> {
        match std::fs::remove_file(self.path(uuid)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).context("could not remove the pending recovery key")
            }
            _ => Ok(()),
        }
    }
}

/// A LUKS2 header's key slots and tokens, from `cryptsetup luksDump
/// --dump-json-metadata`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Header {
    key_slots: BTreeSet<u32>,
    tokens: Vec<Token>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    id: u32,
    kind: String,
    key_slots: Vec<u32>,
    /// MeshRMM's tokens: the ID of the key in the slot.
    key_id: Option<String>,
    /// systemd-tpm2's: whether unlocking needs a PIN.
    pin: bool,
}

impl Token {
    fn ours(&self) -> bool {
        self.kind == TOKEN || self.kind == PENDING_TOKEN
    }
}

impl Header {
    /// The live slots `token` names.
    fn live_slots(&self, token: &Token) -> Vec<u32> {
        token
            .key_slots
            .iter()
            .copied()
            .filter(|slot| self.key_slots.contains(slot))
            .collect()
    }

    /// The committed keys, by ID, whose slots are there.
    fn committed(&self) -> Vec<String> {
        let mut ids = self
            .tokens
            .iter()
            .filter(|token| token.kind == TOKEN && !self.live_slots(token).is_empty())
            .filter_map(|token| token.key_id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        ids
    }

    /// The slot a token of ours names for `key_id`.
    fn slot_of(&self, key_id: &str) -> Option<u32> {
        self.tokens
            .iter()
            .filter(|token| token.ours() && token.key_id.as_deref() == Some(key_id))
            .find_map(|token| self.live_slots(token).first().copied())
    }

    /// Whether only MeshRMM's tokens name `slot`, so it is MeshRMM's alone.
    fn only_ours(&self, slot: u32) -> bool {
        let naming = self
            .tokens
            .iter()
            .filter(|token| token.key_slots.contains(&slot))
            .collect::<Vec<_>>();
        !naming.is_empty() && naming.iter().all(|token| token.ours())
    }

    fn free_slot(&self) -> Option<u32> {
        (0..MAX_KEY_SLOTS).find(|slot| !self.key_slots.contains(slot))
    }
}

fn parse_header(json: &str) -> anyhow::Result<Header> {
    let value: serde_json::Value =
        serde_json::from_str(json).context("the LUKS2 metadata is not JSON")?;
    let number = |text: &str| text.parse::<u32>().ok();
    let key_slots = value
        .get("keyslots")
        .and_then(serde_json::Value::as_object)
        .context("the LUKS2 metadata has no key slots")?
        .keys()
        .filter_map(|id| number(id))
        .collect();
    let mut tokens = Vec::new();
    if let Some(entries) = value.get("tokens").and_then(serde_json::Value::as_object) {
        for (id, token) in entries {
            let Some(id) = number(id) else { continue };
            tokens.push(Token {
                id,
                kind: token
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                key_slots: token
                    .get("keyslots")
                    .and_then(serde_json::Value::as_array)
                    .map(|slots| {
                        slots
                            .iter()
                            .filter_map(|slot| slot.as_str().and_then(number))
                            .collect()
                    })
                    .unwrap_or_default(),
                key_id: token
                    .get("key_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                pin: token
                    .get("tpm2-pin")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }
    Ok(Header { key_slots, tokens })
}

/// The volume key in a dm-crypt table line (`dmsetup table --showkeys`):
/// `Ok(Some)` when it is there, `Ok(None)` when the table names a key in the
/// kernel keyring instead.
fn parse_crypt_table(table: &str) -> anyhow::Result<Option<Zeroizing<Vec<u8>>>> {
    let line = table
        .lines()
        .find(|line| line.split_whitespace().nth(2) == Some("crypt"))
        .context("the mapping is not dm-crypt")?;
    let key = line
        .split_whitespace()
        .nth(4)
        .context("the dm-crypt table has no key")?;
    if key.starts_with(':') {
        return Ok(None);
    }
    if key.len() % 2 != 0 || key.is_empty() {
        anyhow::bail!("the dm-crypt table's key is not hexadecimal");
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(key.len() / 2));
    for pair in key.as_bytes().chunks(2) {
        let text = std::str::from_utf8(pair).ok();
        let byte = text
            .and_then(|text| u8::from_str_radix(text, 16).ok())
            .context("the dm-crypt table's key is not hexadecimal")?;
        bytes.push(byte);
    }
    Ok(Some(bytes))
}

/// The major version in `systemd-cryptenroll --version`'s first line
/// (`systemd 256 (256.5-1)`).
fn parse_systemd_version(text: &str) -> Option<u32> {
    let mut words = text.lines().next()?.split_whitespace();
    (words.next()? == "systemd").then_some(())?;
    words
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The slot `cryptsetup open --test-passphrase -v` says the key opened.
fn parse_opened_slot(output: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix("Key slot ")?
            .strip_suffix(" unlocked.")?
            .parse()
            .ok()
    })
}

/// A new recovery key and its ID.
fn new_key(uuid: &str) -> anyhow::Result<Pending> {
    let mut bytes = Zeroizing::new([0_u8; KEY_BYTES]);
    getrandom::fill(bytes.as_mut()).context("could not generate a recovery key")?;
    let mut key = String::with_capacity(KEY_BYTES * 2 + KEY_BYTES / 4);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && index % 4 == 0 {
            key.push('-');
        }
        key.push(MODHEX[usize::from(byte >> 4)] as char);
        key.push(MODHEX[usize::from(byte & 0x0f)] as char);
    }
    let mut tag = [0_u8; 4];
    getrandom::fill(&mut tag).context("could not generate a recovery key ID")?;
    let tag: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(Pending {
        key_id: format!("{uuid}:{tag}"),
        key,
    })
}

/// How a slot can be added without a passphrase.
enum Unlock {
    VolumeKey(Zeroizing<Vec<u8>>),
    Tpm2,
}

/// The container's tools, with what failed said plainly.
struct Luks<'a> {
    tools: &'a dyn Tools,
    device: &'a str,
}

impl Luks<'_> {
    fn cryptsetup(&self, arguments: &[&str], input: Option<&[u8]>) -> anyhow::Result<Finished> {
        self.tools.run("cryptsetup", arguments, &[], input)
    }

    /// Runs cryptsetup, failing unless it succeeds.
    fn succeed(
        &self,
        what: &str,
        arguments: &[&str],
        input: Option<&[u8]>,
    ) -> anyhow::Result<Finished> {
        let finished = self.cryptsetup(arguments, input)?;
        if finished.code != Some(0) {
            anyhow::bail!("could not {what}: {}", finished.complaint());
        }
        Ok(finished)
    }

    fn uuid(&self) -> anyhow::Result<String> {
        let finished = self.succeed("read the LUKS UUID", &["luksUUID", self.device], None)?;
        let uuid = finished.stdout.trim().to_ascii_lowercase();
        if uuid.is_empty() || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            anyhow::bail!("cryptsetup gave an unexpected LUKS UUID");
        }
        Ok(uuid)
    }

    fn header(&self) -> anyhow::Result<Header> {
        let finished = self.succeed(
            "read the LUKS2 metadata (cryptsetup 2.4 or later is needed)",
            &["luksDump", "--dump-json-metadata", self.device],
            None,
        )?;
        parse_header(&finished.stdout)
    }

    /// The slot `key` opens, only `slot` if given; `None` when it opens none.
    fn opens(&self, key: &str, slot: Option<u32>) -> anyhow::Result<Option<u32>> {
        let slot_text = slot.map(|slot| slot.to_string());
        let mut arguments = vec![
            "open",
            "--test-passphrase",
            "--disable-external-tokens",
            "-v",
        ];
        if let Some(slot) = &slot_text {
            arguments.extend(["--key-slot", slot]);
        }
        arguments.extend(["--key-file", "-", self.device]);
        let finished = self.cryptsetup(&arguments, Some(key.as_bytes()))?;
        match finished.code {
            Some(0) => Ok(parse_opened_slot(&finished.stdout)
                .or_else(|| parse_opened_slot(&finished.stderr))
                .or(slot)),
            Some(WRONG_KEY) => Ok(None),
            _ => anyhow::bail!("could not test the recovery key: {}", finished.complaint()),
        }
    }

    fn import_token(&self, kind: &str, slot: u32, key_id: &str) -> anyhow::Result<()> {
        let token = serde_json::json!({
            "type": kind,
            "keyslots": [slot.to_string()],
            "key_id": key_id,
        });
        self.succeed(
            "mark MeshRMM's key slot",
            &["token", "import", self.device],
            Some(token.to_string().as_bytes()),
        )?;
        Ok(())
    }

    fn remove_token(&self, id: u32) -> anyhow::Result<()> {
        self.succeed(
            "remove a MeshRMM token",
            &[
                "token",
                "remove",
                "--token-id",
                &id.to_string(),
                self.device,
            ],
            None,
        )?;
        Ok(())
    }

    /// Removes `slot`, which only succeeds when `key` opens a slot that
    /// remains.
    fn kill_slot(&self, slot: u32, key: &str) -> anyhow::Result<()> {
        self.succeed(
            "remove MeshRMM's older key slot",
            &[
                "luksKillSlot",
                "--disable-external-tokens",
                "--key-file",
                "-",
                self.device,
                &slot.to_string(),
            ],
            Some(key.as_bytes()),
        )?;
        Ok(())
    }
}

/// How the container can get a slot without a passphrase, or why it can't.
fn unlock(tools: &dyn Tools, container: &Container, header: &Header) -> Result<Unlock, String> {
    let volume_key = match tools.run(
        "dmsetup",
        &["table", "--showkeys", &container.mapping],
        &[],
        None,
    ) {
        Ok(finished) if finished.code == Some(0) => match parse_crypt_table(&finished.stdout) {
            Ok(Some(key)) => return Ok(Unlock::VolumeKey(key)),
            Ok(None) => {
                "its volume key is in the kernel keyring, which no program can read".to_owned()
            }
            Err(error) => format!("{error:#}"),
        },
        Ok(finished) => format!("dmsetup couldn't read its table: {}", finished.complaint()),
        Err(error) => format!("{error:#}"),
    };
    let tpm2 = header
        .tokens
        .iter()
        .filter(|token| token.kind == TPM2_TOKEN)
        .collect::<Vec<_>>();
    let tpm2 = if tpm2.is_empty() {
        "it has no TPM2 key slot (systemd-cryptenroll --tpm2-device)".to_owned()
    } else if tpm2.iter().all(|token| token.pin) {
        "its TPM2 key slot needs a PIN".to_owned()
    } else {
        match tools.run("systemd-cryptenroll", &["--version"], &[], None) {
            Ok(finished) if finished.code == Some(0) => {
                match parse_systemd_version(&finished.stdout) {
                    Some(version) if version >= CRYPTENROLL_TPM2_UNLOCK => return Ok(Unlock::Tpm2),
                    Some(version) => format!(
                        "its TPM2 key slot can unlock it, but systemd-cryptenroll {version} can't use one to add a key (256 or later can)"
                    ),
                    None => "systemd-cryptenroll gave an unexpected version".to_owned(),
                }
            }
            _ => "it has a TPM2 key slot, but systemd-cryptenroll isn't installed".to_owned(),
        }
    };
    Err(format!(
        "No recovery key can be added without a passphrase: {volume_key}, and {tpm2}."
    ))
}

/// Adds a slot with `pending`'s key, authorized by `how`, and says which.
fn add(luks: &Luks, header: &Header, how: Unlock, pending: &Pending) -> anyhow::Result<u32> {
    match how {
        Unlock::VolumeKey(volume_key) => {
            let slot = header
                .free_slot()
                .context("the container has no free key slot")?;
            let file = SecretFile::new(&volume_key)?;
            luks.succeed(
                "add a key slot with the volume key",
                &[
                    "luksAddKey",
                    "--batch-mode",
                    // A key of 256 random bits needs no slow derivation.
                    "--pbkdf",
                    "pbkdf2",
                    "--pbkdf-force-iterations",
                    "1000",
                    "--key-slot",
                    &slot.to_string(),
                    "--volume-key-file",
                    &file.path(),
                    luks.device,
                    "-",
                ],
                Some(pending.key.as_bytes()),
            )?;
            Ok(slot)
        }
        Unlock::Tpm2 => {
            let finished = luks.tools.run(
                "systemd-cryptenroll",
                &["--unlock-tpm2-device=auto", "--password", luks.device],
                &[("NEWPASSWORD", &pending.key)],
                None,
            )?;
            if finished.code != Some(0) {
                anyhow::bail!(
                    "systemd-cryptenroll couldn't add a key slot with the TPM2: {}",
                    finished.complaint()
                );
            }
            let after = luks.header()?;
            let added = after
                .key_slots
                .difference(&header.key_slots)
                .copied()
                .collect::<Vec<_>>();
            match added.as_slice() {
                [slot] => Ok(*slot),
                _ => anyhow::bail!(
                    "systemd-cryptenroll added {} key slots, not one",
                    added.len()
                ),
            }
        }
    }
}

/// A secret handed to a tool as a file that is never on disk: a memory file,
/// closed on exec, which the tool opens through `/proc`.
struct SecretFile {
    file: std::fs::File,
}

impl SecretFile {
    fn new(contents: &[u8]) -> anyhow::Result<Self> {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        // SAFETY: the name is a valid C string; the descriptor returned is
        // new and owned by the File.
        let fd = unsafe { libc::memfd_create(c"meshrmm-volume-key".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("could not make a memory file");
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(contents)?;
        Ok(Self { file })
    }

    fn path(&self) -> String {
        use std::os::fd::AsRawFd;
        format!("/proc/{}/fd/{}", std::process::id(), self.file.as_raw_fd())
    }
}

/// Makes sure the container has a committed, escrowed key of MeshRMM's,
/// replacing one whose ID is in `replace`. See the module's description.
pub(super) fn ensure(
    tools: &dyn Tools,
    escrow: &dyn Escrow,
    store: &Store,
    container: &Container,
    replace: &BTreeSet<String>,
) -> Outcome {
    let _working = WORKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let luks = Luks {
        tools,
        device: &container.device,
    };
    match ensure_in(&luks, escrow, store, container, replace) {
        Ok(outcome) => outcome,
        Err(error) => {
            // What's committed is still in use whatever failed after.
            let key_ids = luks
                .header()
                .map(|header| header.committed())
                .unwrap_or_default();
            Outcome {
                key_ids,
                problem: Some(format!("{error:#}")),
            }
        }
    }
}

fn ensure_in(
    luks: &Luks,
    escrow: &dyn Escrow,
    store: &Store,
    container: &Container,
    replace: &BTreeSet<String>,
) -> anyhow::Result<Outcome> {
    let uuid = luks.uuid()?;
    let mut header = luks.header()?;
    if let Some(pending) = store.load(&uuid)? {
        let slot = match header.slot_of(&pending.key_id) {
            Some(slot) => Some(slot),
            // Stopped after adding the slot, before marking it.
            None => luks.opens(&pending.key, None)?,
        };
        if let Some(slot) = slot {
            return finish(luks, escrow, store, container, &uuid, slot, &pending);
        }
        // The slot was never added, or was removed: start again.
        store.remove(&uuid)?;
        header = luks.header()?;
    }
    let committed = header.committed();
    let unfinished = header
        .tokens
        .iter()
        .any(|token| token.kind == PENDING_TOKEN && !header.live_slots(token).is_empty());
    if !committed.is_empty() && !unfinished && !committed.iter().any(|id| replace.contains(id)) {
        // Tokens whose slots someone removed say nothing; tidy them away.
        for token in header
            .tokens
            .iter()
            .filter(|token| token.ours() && header.live_slots(token).is_empty())
        {
            luks.remove_token(token.id)?;
        }
        return Ok(Outcome {
            key_ids: committed,
            problem: None,
        });
    }
    let how = match unlock(luks.tools, container, &header) {
        Ok(how) => how,
        Err(problem) => {
            return Ok(Outcome {
                key_ids: committed,
                problem: Some(problem),
            });
        }
    };
    let pending = new_key(&uuid)?;
    store.save(&uuid, &pending)?;
    let slot = match add(luks, &header, how, &pending) {
        Ok(slot) => slot,
        Err(error) => {
            // A tool that failed may still have added it.
            if let Ok(Some(slot)) = luks.opens(&pending.key, None) {
                slot
            } else {
                store.remove(&uuid)?;
                return Err(error);
            }
        }
    };
    finish(luks, escrow, store, container, &uuid, slot, &pending)
}

/// Steps 2 to 7 for `pending`'s key, in `slot`.
fn finish(
    luks: &Luks,
    escrow: &dyn Escrow,
    store: &Store,
    container: &Container,
    uuid: &str,
    slot: u32,
    pending: &Pending,
) -> anyhow::Result<Outcome> {
    let header = luks.header()?;
    if !header
        .tokens
        .iter()
        .any(|token| token.ours() && token.key_slots.contains(&slot))
    {
        luks.import_token(PENDING_TOKEN, slot, &pending.key_id)?;
    }
    if luks.opens(&pending.key, Some(slot))? != Some(slot) {
        // Not a key worth escrowing. The slot stays marked as MeshRMM's
        // unfinished one, and the next key added replaces it.
        store.remove(uuid)?;
        anyhow::bail!("the new key slot {slot} doesn't open with the new recovery key");
    }
    let committed = header.committed();
    if let Err(error) = escrow.escrow(&RecoveryKeyEscrow {
        volume: container.volume.clone(),
        key_id: pending.key_id.clone(),
        key: pending.key.clone(),
    }) {
        return Ok(Outcome {
            key_ids: committed,
            problem: Some(format!(
                "A new recovery key is ready in key slot {slot} but couldn't be escrowed yet ({error}); it is sent again at the next check."
            )),
        });
    }
    let header = luks.header()?;
    if !header
        .tokens
        .iter()
        .any(|token| token.kind == TOKEN && token.key_slots.contains(&slot))
    {
        luks.import_token(TOKEN, slot, &pending.key_id)?;
    }
    // Only now may MeshRMM's older slots go.
    let header = luks.header()?;
    let mut problems = Vec::new();
    for token in header
        .tokens
        .iter()
        .filter(|token| token.ours() && !token.key_slots.contains(&slot))
    {
        let mut removed = true;
        for old in header.live_slots(token) {
            if !header.only_ours(old) {
                problems.push(format!(
                    "key slot {old} is also another tool's, so it was kept"
                ));
                removed = false;
            } else if let Err(error) = luks.kill_slot(old, &pending.key) {
                problems.push(format!("{error:#}"));
                removed = false;
            }
        }
        if removed {
            luks.remove_token(token.id)?;
        }
    }
    let header = luks.header()?;
    for token in header
        .tokens
        .iter()
        .filter(|token| token.kind == PENDING_TOKEN && token.key_slots.contains(&slot))
    {
        luks.remove_token(token.id)?;
    }
    store.remove(uuid)?;
    tracing::info!(
        volume = container.volume,
        key_id = pending.key_id,
        slot,
        "escrowed and committed a new LUKS recovery key"
    );
    Ok(Outcome {
        key_ids: luks.header()?.committed(),
        problem: (!problems.is_empty()).then(|| problems.join("; ")),
    })
}

/// The device a LUKS mapping's header is on: the one block device under it.
pub(super) fn header_device(mapping_sysfs: &Path) -> Option<String> {
    let mut slaves = std::fs::read_dir(mapping_sysfs.join("slaves"))
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if slaves.len() != 1 {
        return None;
    }
    let name = slaves.pop()?;
    let device = format!("/dev/{name}");
    Path::new(&device).exists().then_some(device)
}

#[cfg(test)]
mod tests;
