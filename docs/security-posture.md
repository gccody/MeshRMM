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
  sits in the clear until protection resumes.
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

- **Antivirus:** XProtect, with its bundle's version and date, plus the
  endpoint protection products the Agent recognizes by their processes.
- **Firewall:** the Application Firewall (`socketfilterfw
  --getglobalstate`).
- **Encryption:** FileVault on the startup volume (`fdesetup status`).
  A personal recovery key can't be read back once it's made, so none is
  escrowed.
- **Administrators:** the `admin` group (`dscl`).
- **Secure Boot:** not reported. Reading the boot policy needs tools that
  ask for a password.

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
  for example LVM on LUKS. LUKS keys aren't escrowed.
- **Administrators:** root, and the members of `sudo`, `wheel` and `admin`
  in `/etc/passwd` and `/etc/group`. Directory accounts aren't listed.
- **Secure Boot:** the firmware's `SecureBoot` EFI variable. Unknown on a
  computer that boots from BIOS.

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
this connection, which is TLS, and are never written to the Agent's logs.

## Storing

`device_security` keeps each device's latest posture: the states the
Security page filters and counts by as columns (`antivirus`,
`definitions_updated_at`, `firewall`, `encryption`, `secure_boot`), the
rest as JSON without the keys, and the SHA-256 hash of the whole posture
with its keys. A report whose hash matches the stored one costs a single
read and writes nothing. `received_at` is therefore when the posture last
changed, not when it was last checked.

`device_recovery_keys` keeps each recovery key reported, sealed with the
instance key (AES-256-GCM) and bound to its device and key ID, so a sealed
key copied to another row won't open. When a volume stops reporting a key,
the key stays and gets a `removed_at` time, because a backup or old image of
the volume may still need it. A key reported again is in use again. A
posture whose encryption couldn't be read removes nothing. Deleting a
device deletes its posture and keys.

## The website

- **Device page, Security tab:** the firewall and its profiles, Secure Boot,
  the local administrators, each antivirus product with its definitions'
  version and age, and each volume's encryption. The recovery keys come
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
| `POST /v1/agents/{id}/recovery-keys/{key_id}/reveal` | `{key_id, volume, key}`. Needs `recovery_keys.reveal` and `devices.view` in the device's company, and records `recovery_key.reveal` in the audit log with the key's ID and volume. 404 `recovery_key_not_found` for a key the device never reported. |
| `GET /v1/security?q=&company=&tag=&antivirus=&firewall=&encryption=&definitions_older_than_days=&limit=&offset=` | `{devices, matching, counts}`: a page of the enrolled devices matching every filter given, by name, each with its states and their details (`antivirus_products`, `unencrypted_volumes`, `firewall_off`), plus how many match. `counts` holds `devices`, `reported`, `antivirus_unprotected`, `firewall_off` and `unencrypted` for the devices in the `q`, `company` and `tag` scope. `antivirus` takes `protected`, `unprotected` or `unknown`; `firewall` takes `on`, `off` or `unknown`; `encryption` takes `encrypted`, `unencrypted` or `unknown`; `definitions_older_than_days` takes 1 to 365. The default is 100 devices a page, at most 500; `limit=0` returns only the counts. |

Every route except reveal needs `devices.view`. That includes asking for a
check, which only makes the Agent check again and isn't audited.

## Tests

`cargo test -p meshrmm-server --test security` covers postures reported
over a real control connection, unchanged reports that write nothing,
recovery keys sealed at rest, kept after removal and revealed with the
permission (including roles limited to some companies), the audit
record, the Security page's filters and counts, the four alert conditions,
and deleting a device. `cargo test -p meshrmm-server --lib
alerts::evaluate` judges each condition's details.

`cargo test -p meshrmm-agent security` checks the parsers and the
reporting schedule, then checks the real computer. On Windows that reads
Security Center, Defender, Windows Firewall, BitLocker (including recovery
passwords), the Administrators group and Secure Boot. The website's tests
are in `dashboard/tests/security.test.mjs`.
