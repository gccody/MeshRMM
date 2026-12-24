# Security posture

Every Agent reports its computer's security posture: its antivirus and
endpoint protection, firewall, disk encryption, local administrators and
Secure Boot. It also escrows the recovery keys of the volumes it encrypts.
The website shows the posture on each device's **Security** tab and lists
the fleet by it on the **Security** page. Four [alert](alerts.md) conditions
watch it. Seeing a posture needs `devices.view`. Revealing a recovery key
needs `recovery_keys.reveal`, and each reveal is recorded in the
[audit log](users-and-roles.md).

## What a posture holds

The wire format is `SecurityPosture` in
`crates/protocol-types/src/security.rs`. A part the Agent couldn't read is
`null`, and `problems` says why; the rest still arrives.

- **Antivirus:** each product's name, whether it's on, whether real-time
  protection is on (when the product says), and its definitions' version,
  date and whether they're up to date. A product **protects** the computer
  when it's on and its real-time protection isn't off. An empty list means
  no antivirus was found.
- **Firewall:** the product and its profiles, each on or off. The firewall
  is on when it has profiles and every one is on.
- **Encryption:** each fixed volume: whether it's the system volume, its
  state (`encrypted`, `encrypting`, `decrypting`, `suspended` or
  `unencrypted`), the method, and its recovery keys. `encrypted` and
  `encrypting` count as encrypted. `suspended` doesn't, because the key
  sits in the clear until protection resumes. A key the Agent made and
  escrowed itself is listed by its ID only (`escrowed_key_ids`), and
  `escrow_problem` says why an encrypted volume has no escrowed key.
- **Local administrators:** the accounts and groups with administrator
  rights.
- **Secure Boot:** on, off, or unknown.

Every text is bounded as system information is, lists to 64 entries, and
each volume to 16 recovery keys (`MAX_RECOVERY_KEYS`). Lists are sorted, so
the same posture always has the same JSON.

### Windows

- **Antivirus:** the products Windows Security Center lists
  (`root\SecurityCenter2`, `AntiVirusProduct`), with Microsoft Defender's own
  status (`root\Microsoft\Windows\Defender`, `MSFT_MpComputerStatus`) for its
  real-time protection and definitions. Windows Server has no Security
  Center, so there Defender is the only product, and it counts as on only in
  normal mode, not passive mode. If Security Center can't be read, the
  antivirus is unknown rather than Defender alone, since a passive Defender
  behind another product would look like no protection.
- **Firewall:** Windows Firewall's domain, private and public profiles
  (`INetFwPolicy2`). If some are off and Security Center lists another
  firewall that's on, that firewall is reported instead.
- **Encryption:** each fixed drive with a letter, joined with BitLocker
  (`root\CIMV2\Security\MicrosoftVolumeEncryption`,
  `Win32_EncryptableVolume`). The state comes from the conversion and
  protection status, so a fully encrypted volume with protection off reads
  as `suspended`; this includes Windows 11 device encryption that's waiting
  for a Microsoft account or BitLocker to be turned on. A drive BitLocker
  doesn't list is unencrypted. Recovery keys are the volume's numerical
  recovery passwords (`GetKeyProtectors` type 3, then
  `GetKeyProtectorNumericalPassword`), each identified by its protector ID.
- **Administrators:** the members of the built-in Administrators group
  (`S-1-5-32-544`, whatever the system's language calls it).
- **Secure Boot:** `UEFISecureBootEnabled` under
  `HKLM\SYSTEM\CurrentControlSet\Control\SecureBoot\State`.

### macOS

- **Antivirus:** XProtect, with its bundle's version and date. Its
  real-time protection is on: it checks every app when it first opens and
  after it changes, and no setting turns that off. XProtect Remediator
  (`XProtect.app`), which scans for known malware on a schedule, with its
  version and date; its real-time protection is unknown, as it doesn't
  scan files as they open. Then the endpoint protection products the Agent
  recognizes by their processes. Microsoft Defender for Endpoint's
  real-time protection and definitions' version come from its own tool
  (`mdatp health --field real_time_protection_enabled` and
  `definitions_version`), which the Agent, running as root, runs only from
  Defender's app and only if nobody but root and administrators could have
  changed it. The Agent doesn't ask other products' tools,
  which differ by product and some of which need a passphrase of their
  own, so their real-time protection is unknown.
- **Firewall:** the Application Firewall (`socketfilterfw
  --getglobalstate`).
- **Encryption:** FileVault on the startup volume (`fdesetup status`).
  No recovery key is escrowed, and the volume says so. A personal recovery
  key is shown once, when it's made, and can't be read back. Making a new
  personal or institutional one (`fdesetup changerecovery`) has to unwrap
  FileVault's key, which only a FileVault user's password or the current
  personal recovery key can do: root alone can't, and on T2 and Apple
  silicon Macs the key never leaves the Secure Enclave. Even an MDM
  server's `RotateFileVaultKey` command sends the current key or a
  password. Without either, a key can only be captured as FileVault is
  turned on (`fdesetup enable -defer`, or an MDM escrow profile), and the
  Agent doesn't turn FileVault on. Escrow FileVault keys with an MDM
  server.
- **Administrators:** the `admin` group (`dscl`).
- **Secure Boot:** the startup security policy, as Startup Security
  Utility sets it. On Apple silicon it is the booted macOS's LocalPolicy's
  security mode (`bputil -d`, which root runs without a password: `Security
  Mode: Full`). On an Intel Mac it is the T2's
  `94b73556-2197-4702-82a8-3e1337dafbfb:AppleSecureBootPolicy` NVRAM
  variable, read from the IOKit registry (`IODeviceTree:/options`): 2 for
  Full Security, 1 for Medium, 0 for No Security. A Mac without a T2 has no
  such variable and no Secure Boot, so it reads off. Full, Medium and
  Reduced Security count as on: each boots only macOS that Apple signed,
  Medium and Reduced any version of it, much as a PC's Secure Boot accepts
  any signed loader. Permissive Security (Apple silicon, where kernels and
  kernel extensions the owner signed load and System Integrity Protection
  can be turned off) and No Security count as off.

### Linux

- **Antivirus:** ClamAV, which counts as on while `clamd` runs and as
  protecting in real time while `clamonacc` runs, with its definitions'
  version and date taken from its database. Also the endpoint protection
  products recognized by their processes: CrowdStrike Falcon, SentinelOne,
  Microsoft Defender for Endpoint, Sophos, ESET, Trend Micro, Bitdefender,
  Malwarebytes, Cortex XDR, Carbon Black and Elastic Defend.
- **Firewall:** firewalld while it runs. Otherwise ufw when its
  configuration enables it. Otherwise nftables or iptables rules that filter
  incoming traffic: a chain on the input hook that drops by default or has
  rules.
- **Encryption:** each mounted local block device except `/boot`, the EFI
  partition, loop images, RAM disks, optical and removable drives. A device
  counts as encrypted when dm-crypt (LUKS or plain) sits anywhere under it,
  for example LVM on LUKS. Each LUKS2 container gets a recovery key of
  MeshRMM's, below. LUKS1 and plain dm-crypt get none, and say why.
- **Administrators:** root, and the members of `sudo`, `wheel` and `admin`
  in `/etc/passwd` and `/etc/group`. Directory accounts aren't listed.
- **Secure Boot:** the firmware's `SecureBoot` EFI variable. Unknown on a
  computer that boots from BIOS.

### MeshRMM's LUKS recovery key

LUKS keeps only a hash of each passphrase, so there is nothing to read back
and escrow, as there is with BitLocker. The Linux root service adds a key of
its own to each open LUKS2 container instead, during its checks, and
escrows it before it counts on it. Its code is
`agent/src/remote/security/luks.rs`.

**The key** is 32 random bytes written as 64 modhex characters in eight
groups of eight, the format of systemd-cryptenroll's recovery keys, which
reads the same on any keyboard layout. It sits in a key slot of its own,
with PBKDF2 at 1,000 iterations (a key of 256 random bits needs no slow
derivation). Its ID is the container's LUKS UUID, a colon and 8 random hex
digits. It goes to cryptsetup and systemd-cryptenroll on standard input or
in `$NEWPASSWORD`, never in arguments.

**Authorizing it.** Adding a key slot normally takes an existing
passphrase, which root doesn't have. The Agent uses, in this order:

1. **The volume key**, when the mapping's table shows it (`dmsetup table
   --showkeys`), with `cryptsetup luksAddKey --volume-key-file`, which
   checks it against the header's digest. The key goes to cryptsetup as a
   memory file that is never on disk. A LUKS2 container opened by
   cryptsetup 2.0 or later, or by systemd, keeps its volume key in the
   kernel keyring as a logon key, which no program can read, so this
   rarely applies.
2. **The TPM2**, when the container has a `systemd-tpm2` token that needs
   no PIN and systemd-cryptenroll is version 256 or later
   (`--unlock-tpm2-device=auto --password`). It fails when the TPM2 policy
   no longer matches the running system, such as one bound to PCR 15.

With neither, the volume's `escrow_problem` says which was missing, such
as "No recovery key can be added without a passphrase: its volume key is
in the kernel keyring, which no program can read, and it has no TPM2 key
slot (systemd-cryptenroll --tpm2-device)." A person can then add a TPM2
key slot, or a recovery key of their own.

**Never lost.** Each step survives the Agent stopping after it:

1. The new key and its ID are written to a file in the Agent's private
   state directory (`recovery-keys/<LUKS UUID>.json`, mode 600) before
   anything else, so no slot is added with a key nobody knows.
2. The slot is added and marked with a `meshrmm-recovery-pending` LUKS2
   token naming the key's ID, so the slot is known to be MeshRMM's even if
   that file is lost.
3. The slot is checked to open with the key (`cryptsetup open
   --test-passphrase --key-slot`). A slot that doesn't isn't escrowed; the
   next key replaces it.
4. The key is escrowed over HTTPS, `POST /v1/agents/{id}/recovery-keys`.
   Until the server answers with a success nothing more happens, and the
   volume's `escrow_problem` says the key waits; the next check sends the
   same key again.
5. Committed: a `meshrmm-recovery` token marks the slot.
6. MeshRMM's older slots are removed with `cryptsetup luksKillSlot`, which
   is given the new key and refuses unless it opens a slot that remains.
   Only slots that MeshRMM's tokens name, and no other token does, are
   ever removed; the user's passphrases, TPM2, FIDO2 and recovery slots are
   never touched.
7. The pending token and the file go.

An Agent that stopped partway finishes at the next check: it finds the
slot by its token, or else by testing the key against every slot, and goes
on from step 2. A file whose slot was never added is dropped. A pending
slot whose file was lost is removed once a new key is committed.

**A new key** is made when a container has no committed key, when it has
an unfinished pending slot, and when the server asks for one: a posture
that lists an escrowed key ID the server doesn't hold (the device was
deleted and enrolled again, say) is answered with
`{"type":"replace_recovery_keys","key_ids":[…]}`, and the Agent replaces
those keys at once. The Agent keeps no copy of a committed key, so it
can't send one again.

The posture lists each committed key's ID under every volume on its
container (`/` and `/home` on LVM on LUKS, say); the server files the key
under the first. A key whose slot goes stops being listed, and the server
marks it removed like any other.

## Checking and reporting

The coordinator checks the posture: the Windows service's SYSTEM worker,
the Mac's root daemon or the Linux root service. It runs the first check at
a random moment 5 seconds to 2 minutes after the Agent starts, then every 15
minutes (`SECURITY_INTERVAL_SECONDS`), coming early by up to a fifth at
random so devices drift apart. It also checks at once when the server sends
`check_security`. Checks run on a blocking thread, one at a time, and one
still running after 2 minutes is given up on.

The Agent reports a posture on the control connection
(`{"type":"security_posture","posture":…}`). On every connection it sends
the latest posture first; after that it sends only postures that differ from
the last one that connection carried, ignoring when each was checked. A
check the server asked for is always reported. Recovery keys travel only on
this connection, which is TLS, or, for a key the Agent made, over HTTPS to
the escrow route; they are never written to the Agent's logs.

## Storing

`device_security` keeps each device's latest posture: the states the
Security page filters and counts by as columns (`antivirus`,
`definitions_updated_at`, `firewall`, `encryption`, `secure_boot`), the
rest as JSON without the keys, and the SHA-256 hash of the whole posture
with its keys. A report whose hash matches the stored one costs a single
read and writes nothing. `received_at` is therefore when the posture last
changed, not when it was last checked.

`device_recovery_keys` keeps each recovery key reported or escrowed,
sealed with the instance key (AES-256-GCM) and bound to its device and key
ID, so a sealed key copied to another row won't open. When a volume stops
reporting a key (or, for a key the Agent escrowed, its ID), the key stays
and gets a `removed_at` time, because a backup or old image of the volume,
or of its LUKS header, may still need it. A key reported again is in use
again. A
posture whose encryption couldn't be read removes nothing. Deleting a
device deletes its posture and keys.

## The website

- **Device page, Security tab:** the firewall and its profiles, Secure Boot,
  the local administrators, each antivirus product with its definitions'
  version and age, and each volume's encryption with its recovery key:
  **Escrowed** while the server holds one in use, otherwise why not (the
  volume's `escrow_problem`). The recovery keys come
  next: volume, key ID, when it was first reported, and whether it's in use
  or was removed. **Reveal** shows a key to users with
  `recovery_keys.reveal`. **Check now** asks an online device to check
  again and waits up to a minute for a change.
- **Security** (`/security`): every device with its antivirus, firewall,
  encryption, Secure Boot and when its posture last changed. Tiles count
  the devices with antivirus off, firewall off, or a volume not encrypted,
  and each tile is also a filter. You can also filter by name, company,
  tag, each state (including "unknown" for devices that haven't reported
  it) and definitions older than some number of days. The list loads 100
  devices at a time.
- **Alert rules:** see below. An alert links to the device's Security tab.

## Alerts

| Condition | Breaches when | Value |
|---|---|---|
| `antivirus_off` | No antivirus protects the device: none is installed, or each one is off or has real-time protection off. | 0 |
| `antivirus_outdated` | A protecting antivirus's definitions are older than the rule's `days` (1 to 365), or, for one that gives no date, it says they're out of date. | Age in days of the oldest |
| `disk_unencrypted` | A volume doesn't count as encrypted. Each volume is its own alert, with the volume as its subject. | 0 |
| `firewall_off` | The firewall, or any of its profiles, is off. | Profiles off |

Each condition waits until the device has reported the part it judges,
resolves itself once the device reports it fixed, and takes no threshold
or duration. The alert engine judges a device again as soon as its
posture changes.

## API

| Route | |
|---|---|
| `GET /v1/agents/{id}/security` | The latest posture, with `collected_at` (by the device's clock), `received_at` (when it last changed) and `recovery_keys` (`key_id`, `volume`, `first_reported_at`, `removed_at`; never the value). 404 `not_reported` before the first one. |
| `POST /v1/agents/{id}/security/check` | Asks the online Agent to check now: 202, or 409 `device_offline`. |
| `POST /v1/agents/{id}/recovery-keys` | The Agent escrows a key it made, with its own credential: `{volume, key_id, key}`. 204, also for a key it already has. 400 `invalid_recovery_key` for one that is empty, too long (an ID over 128 characters, a key over 256) or has control characters. |
| `POST /v1/agents/{id}/recovery-keys/{key_id}/reveal` | `{key_id, volume, key}`. Needs `recovery_keys.reveal` and `devices.view` in the device's company, and records `recovery_key.reveal` in the audit log with the key's ID and volume. 404 `recovery_key_not_found` for a key the device never reported. |
| `GET /v1/security?q=&company=&tag=&antivirus=&firewall=&encryption=&definitions_older_than_days=&limit=&offset=` | `{devices, matching, counts}`: a page of the enrolled devices matching every filter given, by name, each with its states and their details (`antivirus_products`, `unencrypted_volumes`, `firewall_off`), plus how many match. `counts` holds `devices`, `reported`, `antivirus_unprotected`, `firewall_off` and `unencrypted` for the devices in the `q`, `company` and `tag` scope. `antivirus` takes `protected`, `unprotected` or `unknown`; `firewall` takes `on`, `off` or `unknown`; `encryption` takes `encrypted`, `unencrypted` or `unknown`; `definitions_older_than_days` takes 1 to 365. The default is 100 devices a page, at most 500; `limit=0` returns only the counts. |

Every route except reveal and the Agent's escrow needs `devices.view`. That includes asking for a
check, which only makes the Agent check again and isn't audited.

## Tests

`cargo test -p meshrmm-server --test integration security::` covers postures reported
over a real control connection, unchanged reports that write nothing,
recovery keys sealed at rest, kept after removal and revealed with the
permission (including roles limited to some companies), the audit
record, the Security page's filters and counts, the four alert conditions,
deleting a device, and escrowed LUKS keys: escrowing again, listing by ID,
removal, and asking the Agent to replace a key the server doesn't hold. `cargo test -p meshrmm-server --lib
alerts::evaluate` judges each condition's details.

`cargo test -p meshrmm-agent security` checks the parsers and the
reporting schedule, then checks the real computer. On Linux,
`security::luks` runs the whole LUKS escrow with a real cryptsetup on a
LUKS2 container in a file, which needs no root, with dmsetup and
systemd-cryptenroll stood in for: the first key, a replacement, an escrow
that fails then succeeds, an interrupted commit, an unfinished slot whose
file was lost, the TPM2 path and neither path; every time the user's slot
still opens. Without cryptsetup those tests pass without running; set
`MESHRMM_TEST_CRYPTSETUP` to use one that isn't installed. On Windows that reads
Security Center, Defender, Windows Firewall, BitLocker (including recovery
passwords), the Administrators group and Secure Boot. The website's tests
are in `dashboard/tests/security.test.mjs`.
