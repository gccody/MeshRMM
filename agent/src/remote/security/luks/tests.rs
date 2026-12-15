//! The parsers, the choice of how to add a key, and, with a real cryptsetup
//! on a LUKS2 container in a file (no root needed), the whole escrow: first
//! key, replacement, an escrow that fails then succeeds, an interrupted
//! commit, an unfinished slot left behind, the TPM2 path and no way at all.
//! dmsetup and systemd-cryptenroll are stood in for. Set
//! `MESHRMM_TEST_CRYPTSETUP` to a cryptsetup to use; the tests that need one
//! say so and pass when there is none.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[test]
fn headers_give_their_slots_and_tokens() {
    let json = r#"{
        "keyslots": {"0": {"type": "luks2"}, "1": {"type": "luks2"}, "4": {"type": "luks2"}},
        "tokens": {
            "0": {"type": "systemd-tpm2", "keyslots": ["1"], "tpm2-pin": true},
            "2": {"type": "meshrmm-recovery", "keyslots": ["4"], "key_id": "u:1"},
            "3": {"type": "meshrmm-recovery-pending", "keyslots": ["9"], "key_id": "u:2"}
        },
        "segments": {}
    }"#;
    let header = parse_header(json).unwrap();
    assert_eq!(header.key_slots, BTreeSet::from([0, 1, 4]));
    assert_eq!(header.tokens.len(), 3);
    assert!(header.tokens[0].pin);
    assert_eq!(header.committed(), ["u:1"]);
    assert_eq!(header.slot_of("u:1"), Some(4));
    assert_eq!(header.slot_of("u:2"), None, "its slot is gone");
    assert!(header.only_ours(4));
    assert!(!header.only_ours(1), "the TPM2's");
    assert!(!header.only_ours(0), "no token names it: the user's");
    assert_eq!(header.free_slot(), Some(2));
    assert!(parse_header("{}").is_err());
}

#[test]
fn crypt_tables_give_the_key_or_say_it_is_in_the_keyring() {
    let key =
        parse_crypt_table("0 2048 crypt aes-xts-plain64 00ff10 0 8:3 32768 1 allow_discards\n")
            .unwrap()
            .unwrap();
    assert_eq!(key.as_slice(), [0x00, 0xff, 0x10]);
    assert!(
        parse_crypt_table("0 2048 crypt aes-xts-plain64 :64:logon:cryptsetup:abc-d0 0 8:3 32768\n")
            .unwrap()
            .is_none()
    );
    assert!(parse_crypt_table("0 2048 linear 8:3 0\n").is_err());
    assert!(parse_crypt_table("0 2048 crypt aes-xts-plain64 0g 0 8:3 0\n").is_err());
}

#[test]
fn tool_output_is_read() {
    assert_eq!(
        parse_systemd_version("systemd 256 (256.5-1)\n+PAM +AUDIT"),
        Some(256)
    );
    assert_eq!(
        parse_systemd_version("systemd 259 (259.9-0ubuntu0.1)"),
        Some(259)
    );
    assert_eq!(parse_systemd_version("cryptenroll 1"), None);
    assert_eq!(
        parse_opened_slot(
            "No usable token is available.\nKey slot 7 unlocked.\nCommand successful.\n"
        ),
        Some(7)
    );
    assert_eq!(parse_opened_slot("Command successful.\n"), None);
}

#[test]
fn keys_are_modhex_in_eight_groups() {
    let pending = new_key("41c9667b-680a-43d7-8c40-562d17889aa9").unwrap();
    let groups = pending.key.split('-').collect::<Vec<_>>();
    assert_eq!(groups.len(), 8);
    assert!(
        groups
            .iter()
            .all(|group| group.len() == 8 && group.bytes().all(|byte| MODHEX.contains(&byte)))
    );
    assert!(
        pending
            .key_id
            .starts_with("41c9667b-680a-43d7-8c40-562d17889aa9:")
    );
    assert_ne!(pending.key, new_key("x").unwrap().key);
}

/// Stands in for the tools: cryptsetup is the real one when there is one.
struct Fake {
    cryptsetup: Option<PathBuf>,
    /// What `dmsetup table --showkeys` prints.
    table: String,
    /// What `systemd-cryptenroll --version` prints; `None` when it isn't
    /// installed.
    cryptenroll: Option<&'static str>,
    /// A passphrase file systemd-cryptenroll's stand-in unlocks with, as the
    /// TPM2 would.
    passphrase_file: PathBuf,
    /// How many `token import`s to fail before they work.
    failing_imports: Cell<u32>,
    ran: RefCell<Vec<String>>,
}

impl Tools for Fake {
    fn run(
        &self,
        program: &str,
        arguments: &[&str],
        environment: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> anyhow::Result<Finished> {
        self.ran
            .borrow_mut()
            .push(format!("{program} {}", arguments.join(" ")));
        let answer = |code: i32, stdout: &str| Finished {
            code: Some(code),
            stdout: stdout.to_owned(),
            stderr: String::new(),
            truncated: false,
        };
        let cryptsetup = || {
            self.cryptsetup
                .as_ref()
                .expect("a cryptsetup")
                .to_str()
                .unwrap()
                .to_owned()
        };
        match program {
            "dmsetup" => Ok(answer(0, &self.table)),
            "systemd-cryptenroll" => {
                let Some(version) = self.cryptenroll else {
                    anyhow::bail!("could not run systemd-cryptenroll: not found");
                };
                if arguments == ["--version"] {
                    return Ok(answer(0, version));
                }
                assert_eq!(&arguments[..2], ["--unlock-tpm2-device=auto", "--password"]);
                let new = environment
                    .iter()
                    .find(|(name, _)| *name == "NEWPASSWORD")
                    .expect("the new key in NEWPASSWORD")
                    .1;
                assert!(
                    input.is_none() && !arguments.contains(&new),
                    "never in arguments"
                );
                command::run_with(
                    &cryptsetup(),
                    &[
                        "luksAddKey",
                        "--batch-mode",
                        "--pbkdf",
                        "pbkdf2",
                        "--pbkdf-force-iterations",
                        "1000",
                        "--key-file",
                        self.passphrase_file.to_str().unwrap(),
                        arguments[2],
                        "-",
                    ],
                    &[],
                    Some(new.as_bytes()),
                    TOOL_TIMEOUT,
                )
            }
            "cryptsetup" => {
                if arguments.first() == Some(&"token")
                    && arguments.get(1) == Some(&"import")
                    && self.failing_imports.get() > 0
                {
                    self.failing_imports.set(self.failing_imports.get() - 1);
                    return Ok(answer(1, "the Agent stopped here"));
                }
                command::run_with(&cryptsetup(), arguments, environment, input, TOOL_TIMEOUT)
            }
            other => panic!("ran {other}"),
        }
    }
}

/// Keeps what was escrowed, or refuses.
#[derive(Default)]
struct Server {
    refusing: AtomicBool,
    keys: Mutex<Vec<RecoveryKeyEscrow>>,
}

impl Escrow for Server {
    fn escrow(&self, key: &RecoveryKeyEscrow) -> Result<(), String> {
        if self.refusing.load(Ordering::SeqCst) {
            return Err("the server answered 503".into());
        }
        self.keys.lock().unwrap().push(key.clone());
        Ok(())
    }
}

impl Server {
    fn refuse(&self, refusing: bool) {
        self.refusing.store(refusing, Ordering::SeqCst);
    }

    fn escrowed(&self) -> Vec<RecoveryKeyEscrow> {
        self.keys.lock().unwrap().clone()
    }

    fn key(&self, key_id: &str) -> String {
        self.escrowed()
            .iter()
            .rev()
            .find(|key| key.key_id == key_id)
            .unwrap_or_else(|| panic!("{key_id} wasn't escrowed"))
            .key
            .clone()
    }
}

const PASSPHRASE: &str = "the user's own passphrase";

/// A LUKS2 container in a file, with the user's passphrase in slot 0, and
/// its volume key.
struct Scratch {
    directory: PathBuf,
    volume_key: Vec<u8>,
}

impl Scratch {
    fn new(cryptsetup: &Path) -> Self {
        let directory = std::env::temp_dir().join(format!("meshrmm-luks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let volume_key = (0..64_u8)
            .map(|n| n.wrapping_mul(37).wrapping_add(11))
            .collect::<Vec<_>>();
        std::fs::write(directory.join("volume-key"), &volume_key).unwrap();
        std::fs::write(directory.join("passphrase"), PASSPHRASE).unwrap();
        std::fs::File::create(directory.join("disk"))
            .unwrap()
            .set_len(20 * 1024 * 1024)
            .unwrap();
        let path = |name: &str| directory.join(name).to_str().unwrap().to_owned();
        let finished = command::run_with(
            cryptsetup.to_str().unwrap(),
            &[
                "luksFormat",
                "--type",
                "luks2",
                "--batch-mode",
                "--pbkdf",
                "pbkdf2",
                "--pbkdf-force-iterations",
                "1000",
                "--key-size",
                "512",
                "--volume-key-file",
                &path("volume-key"),
                "--key-file",
                &path("passphrase"),
                &path("disk"),
            ],
            &[],
            None,
            TOOL_TIMEOUT,
        )
        .unwrap();
        assert_eq!(finished.code, Some(0), "{}", finished.complaint());
        Self {
            directory,
            volume_key,
        }
    }

    fn disk(&self) -> String {
        self.directory.join("disk").to_str().unwrap().to_owned()
    }

    fn store(&self) -> Store {
        Store::new(self.directory.join("pending"))
    }

    fn container(&self) -> Container {
        Container {
            mapping: "luks-test".into(),
            device: self.disk(),
            volume: "/".into(),
        }
    }

    fn table(&self, readable: bool) -> String {
        let key = if readable {
            self.volume_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        } else {
            ":64:logon:cryptsetup:test-d0".to_owned()
        };
        format!("0 8192 crypt aes-xts-plain64 {key} 0 7:0 32768 1 sector_size:4096\n")
    }

    fn fake(&self, cryptsetup: &Path, readable: bool) -> Fake {
        Fake {
            cryptsetup: Some(cryptsetup.to_owned()),
            table: self.table(readable),
            cryptenroll: None,
            passphrase_file: self.directory.join("passphrase"),
            failing_imports: Cell::new(0),
            ran: RefCell::default(),
        }
    }

    fn pending_files(&self) -> usize {
        std::fs::read_dir(self.directory.join("pending"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn cryptsetup() -> Option<PathBuf> {
    let found = std::env::var_os("MESHRMM_TEST_CRYPTSETUP")
        .map(PathBuf::from)
        .into_iter()
        .chain(
            [
                "/usr/sbin/cryptsetup",
                "/sbin/cryptsetup",
                "/usr/bin/cryptsetup",
            ]
            .into_iter()
            .map(PathBuf::from),
        )
        .find(|path| path.is_file());
    if found.is_none() {
        eprintln!("skipped: no cryptsetup (set MESHRMM_TEST_CRYPTSETUP)");
    }
    found
}

fn header(fake: &Fake, disk: &str) -> Header {
    Luks {
        tools: fake,
        device: disk,
    }
    .header()
    .unwrap()
}

/// The slot `key` opens on `disk`.
fn opens(fake: &Fake, disk: &str, key: &str) -> Option<u32> {
    Luks {
        tools: fake,
        device: disk,
    }
    .opens(key, None)
    .unwrap()
}

/// The user's passphrase still opens slot 0, whatever happened.
fn assert_user_slot_kept(fake: &Fake, disk: &str) {
    assert_eq!(opens(fake, disk, PASSPHRASE), Some(0));
}

#[test]
fn a_key_is_added_with_the_volume_key_escrowed_committed_and_replaced() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let fake = scratch.fake(&cryptsetup, true);
    let server = Server::default();
    let none = BTreeSet::new();
    let disk = scratch.disk();

    let first = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &none,
    );
    assert_eq!(first.problem, None);
    assert_eq!(first.key_ids.len(), 1);
    let first_id = first.key_ids[0].clone();
    let first_key = server.key(&first_id);
    assert_eq!(server.escrowed()[0].volume, "/");
    let slot = opens(&fake, &disk, &first_key).expect("the escrowed key opens a slot");
    assert_ne!(slot, 0);
    let after = header(&fake, &disk);
    assert_eq!(after.committed(), std::slice::from_ref(&first_id));
    assert!(
        after.tokens.iter().all(|token| token.kind == TOKEN),
        "{after:?}"
    );
    assert_eq!(scratch.pending_files(), 0);
    assert_user_slot_kept(&fake, &disk);
    assert!(
        fake.ran
            .borrow()
            .iter()
            .all(|line| !line.contains(&first_key)),
        "the key is never in a tool's arguments"
    );

    // Nothing to do the second time.
    let again = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &none,
    );
    assert_eq!(again, first);
    assert_eq!(server.escrowed().len(), 1);

    // Replaced: a new key, and the old slot gone, the user's kept.
    let replace = BTreeSet::from([first_id.clone()]);
    let second = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &replace,
    );
    assert_eq!(second.problem, None);
    assert_eq!(second.key_ids.len(), 1);
    assert_ne!(second.key_ids[0], first_id);
    assert_eq!(
        opens(&fake, &disk, &first_key),
        None,
        "the old key no longer opens"
    );
    assert!(opens(&fake, &disk, &server.key(&second.key_ids[0])).is_some());
    assert_eq!(header(&fake, &disk).key_slots.len(), 2);
    assert_user_slot_kept(&fake, &disk);
}

#[test]
fn a_key_the_server_hasnt_taken_waits_and_the_old_one_stays() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let fake = scratch.fake(&cryptsetup, true);
    let server = Server::default();
    let disk = scratch.disk();
    let first = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    let first_id = first.key_ids[0].clone();

    server.refuse(true);
    let replace = BTreeSet::from([first_id.clone()]);
    let waiting = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &replace,
    );
    assert_eq!(
        waiting.key_ids,
        std::slice::from_ref(&first_id),
        "the escrowed key is still in use"
    );
    assert!(
        waiting
            .problem
            .as_deref()
            .unwrap()
            .contains("couldn't be escrowed"),
        "{waiting:?}"
    );
    assert_eq!(scratch.pending_files(), 1);
    assert!(opens(&fake, &disk, &server.key(&first_id)).is_some());
    let pending = header(&fake, &disk);
    assert_eq!(
        pending
            .tokens
            .iter()
            .filter(|token| token.kind == PENDING_TOKEN)
            .count(),
        1
    );

    // The next check sends the same key, then commits it.
    server.refuse(false);
    let done = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert_eq!(done.problem, None);
    assert_ne!(done.key_ids, std::slice::from_ref(&first_id));
    assert_eq!(server.escrowed().len(), 2);
    assert_eq!(opens(&fake, &disk, &server.key(&first_id)), None);
    assert_eq!(scratch.pending_files(), 0);
    assert_user_slot_kept(&fake, &disk);
}

#[test]
fn an_interrupted_key_is_found_by_testing_it_and_finished() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let fake = scratch.fake(&cryptsetup, true);
    let server = Server::default();
    let disk = scratch.disk();
    // As if the Agent stopped after adding the slot, before marking it.
    fake.failing_imports.set(1);
    let stopped = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert!(stopped.key_ids.is_empty());
    assert!(stopped.problem.is_some());
    assert_eq!(scratch.pending_files(), 1);
    assert_eq!(
        header(&fake, &disk).key_slots.len(),
        2,
        "the slot was added"
    );
    assert!(
        server.escrowed().is_empty(),
        "nothing escrowed before it's checked"
    );

    let done = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert_eq!(done.problem, None);
    assert_eq!(done.key_ids.len(), 1);
    assert_eq!(header(&fake, &disk).key_slots.len(), 2, "no second slot");
    assert!(opens(&fake, &disk, &server.key(&done.key_ids[0])).is_some());
    assert_user_slot_kept(&fake, &disk);
}

#[test]
fn an_unfinished_slot_whose_key_was_lost_is_replaced() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let fake = scratch.fake(&cryptsetup, true);
    let server = Server::default();
    let disk = scratch.disk();
    server.refuse(true);
    ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    // The pending key's file is lost: its slot is MeshRMM's, by its token.
    std::fs::remove_dir_all(scratch.directory.join("pending")).unwrap();
    assert_eq!(header(&fake, &disk).key_slots.len(), 2);

    server.refuse(false);
    let done = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert_eq!(done.problem, None);
    assert_eq!(done.key_ids.len(), 1);
    let after = header(&fake, &disk);
    assert_eq!(
        after.key_slots.len(),
        2,
        "the unfinished slot went: {after:?}"
    );
    assert!(after.tokens.iter().all(|token| token.kind == TOKEN));
    assert_user_slot_kept(&fake, &disk);
}

#[test]
fn the_tpm2_adds_a_key_when_the_volume_key_is_in_the_keyring() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let mut fake = scratch.fake(&cryptsetup, false);
    fake.cryptenroll = Some("systemd 257 (257.1)\n");
    let disk = scratch.disk();
    let luks = Luks {
        tools: &fake,
        device: &disk,
    };
    // The TPM2's token, on the user's slot here: it must stay. A real one
    // holds a sealed key, which systemd's cryptsetup plugin checks for.
    luks.succeed(
        "add a TPM2 token",
        &["token", "import", "--disable-external-tokens", &disk],
        Some(br#"{"type":"systemd-tpm2","keyslots":["0"]}"#),
    )
    .unwrap();
    let server = Server::default();

    let first = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert_eq!(first.problem, None);
    assert!(
        fake.ran
            .borrow()
            .iter()
            .any(|line| line.starts_with("systemd-cryptenroll --unlock"))
    );
    let first_id = first.key_ids[0].clone();
    assert!(opens(&fake, &disk, &server.key(&first_id)).is_some());

    let second = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::from([first_id.clone()]),
    );
    assert_eq!(second.problem, None);
    assert_eq!(opens(&fake, &disk, &server.key(&first_id)), None);
    let after = header(&fake, &disk);
    assert_eq!(after.key_slots.len(), 2);
    assert!(after.tokens.iter().any(|token| token.kind == TPM2_TOKEN));
    assert_user_slot_kept(&fake, &disk);
}

#[test]
fn without_a_way_to_add_a_key_the_volume_says_why_and_nothing_changes() {
    let Some(cryptsetup) = cryptsetup() else {
        return;
    };
    let scratch = Scratch::new(&cryptsetup);
    let fake = scratch.fake(&cryptsetup, false);
    let server = Server::default();
    let disk = scratch.disk();
    let outcome = ensure(
        &fake,
        &server,
        &scratch.store(),
        &scratch.container(),
        &BTreeSet::new(),
    );
    assert!(outcome.key_ids.is_empty());
    assert_eq!(
        outcome.problem.as_deref(),
        Some(
            "No recovery key can be added without a passphrase: its volume key is in the kernel keyring, which no program can read, and it has no TPM2 key slot (systemd-cryptenroll --tpm2-device)."
        )
    );
    assert_eq!(header(&fake, &disk).key_slots.len(), 1);
    assert_eq!(scratch.pending_files(), 0);
}

#[test]
fn the_tpm2_is_used_only_without_a_pin_and_with_a_recent_systemd() {
    let header = |pin: bool| Header {
        key_slots: BTreeSet::from([0, 1]),
        tokens: vec![Token {
            id: 0,
            kind: TPM2_TOKEN.into(),
            key_slots: vec![1],
            key_id: None,
            pin,
        }],
    };
    let fake = |cryptenroll| Fake {
        cryptsetup: None,
        table: "0 8 crypt aes-xts-plain64 :64:logon:cryptsetup:x-d0 0 8:3 0\n".into(),
        cryptenroll,
        passphrase_file: PathBuf::new(),
        failing_imports: Cell::new(0),
        ran: RefCell::default(),
    };
    let container = Container {
        mapping: "luks-x".into(),
        device: "/dev/sda3".into(),
        volume: "/".into(),
    };
    let why = |fake: &Fake, header: &Header| match unlock(fake, &container, header) {
        Ok(Unlock::Tpm2) => "tpm2".to_owned(),
        Ok(Unlock::VolumeKey(_)) => "volume key".to_owned(),
        Err(problem) => problem,
    };
    assert_eq!(
        why(&fake(Some("systemd 256 (256.1)")), &header(false)),
        "tpm2"
    );
    assert!(
        why(&fake(Some("systemd 256 (256.1)")), &header(true))
            .ends_with("its TPM2 key slot needs a PIN.")
    );
    assert!(
        why(&fake(Some("systemd 255 (255.4)")), &header(false))
            .ends_with("systemd-cryptenroll 255 can't use one to add a key (256 or later can).")
    );
    assert!(why(&fake(None), &header(false)).ends_with("systemd-cryptenroll isn't installed."));
    let mut readable = fake(None);
    readable.table = "0 8 crypt aes-xts-plain64 0011 0 8:3 0\n".into();
    assert_eq!(why(&readable, &header(true)), "volume key");
}
