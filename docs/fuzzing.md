# Fuzzing

The fuzz targets in `fuzz/` feed the code that reads what other computers
send MeshRMM with inputs that libFuzzer makes up. It keeps the inputs that
reach code no earlier input reached and changes those further, so over time
it finds its way into the corners of a parser that hand-written tests miss.
A target fails when the code panics, overflows, reads or writes out of
bounds (AddressSanitizer checks every access), leaks, hangs on one input, or
breaks something the target asserts about what it returned.

## The targets

| Target | What it reads | What must hold |
|---|---|---|
| `session_message` | A remote session's control messages (`SessionMessage::decode` in `agent/protocol/src/control.rs`): the Agent reads them from viewers, and viewers from devices. | A message that decodes encodes again to bytes that decode to the same message. |
| `video` | Video packets, and `FrameReassembler` putting frames together from them (`agent/protocol/src/video.rs`), with packets late, repeated or from another stream, and time passing. | No frame is larger than it allows or released out of order, nothing is overdue after `expire`, and a keyframe whose fragments arrive in any order comes out whole, once. |
| `clipboard` | Copies from the other end (`agent/protocol/src/clipboard.rs`), in one message or in chunks that `ClipboardReceiver` puts back together. | What it hands on is a copy a session could carry, and it goes through the session again unchanged. |
| `file_path` | The names of files the other end sends (`valid_path` in `crates/file-transfer/src/lib.rs`). | A name it accepts stays inside the folder the file is received into. |
| `turn_stream` | TURN over TLS on the HTTPS port (`crates/turn-stream`), which anyone who reaches the website can send before any credential is checked. | How the stream is split doesn't change the messages taken from it, and each is a whole STUN message or ChannelData no longer than the TURN server reads. |
| `authenticode` | The Authenticode signature of a Windows build (`crates/authenticode`), which a Windows Agent and viewer check in every update they download before they know it's the release's, and the Agent's installer in itself: a server's signature with bytes changed, cut or added, a signed file edited anywhere with the edited file's digest written into its signature, or certificate tables and files of the fuzzer's own. | What the check accepts covers the file as it is, names the server the key signed for, and is the signed build except where Authenticode lets a file differ (its checksum, certificate table and that table's entry); reading it a piece at a time finds the same, and writing an enrollment into its slot keeps it valid. |
| `authenticode_timestamp` | The RFC 3161 timestamp token a time-stamping service answers the server with (`timestamp::token` in `crates/authenticode`), which the server asks for over plain HTTP by default and keeps in every build it signs: a stand-in authority's answers (a P-256 key a test root issued, a P-384 key an intermediate issued, a P-256 key at the end of four intermediates) and DigiCert's and Microsoft's real answers (RSA keys their roots vouch for), with bytes changed, cut or added, or answers of the fuzzer's own, checked at a clock up to a day and a half from the time stamped: at that time, anywhere within a day and a half, or within nine hours of either day's limit. | What the check accepts answers the request it was asked (the signature and nonce), holds the time and TSTInfo the authority signed, names the same authority and trusted root, and is dated within a day of the clock; an answer as it came is accepted exactly when it is. |
| `turn_server` | The TURN server (`vendor/turn`, set up as `server/src/turn.rs` sets it up): requests from several clients, some holding an allocation already, signed as a live session's peer or not; datagrams from peers to its relays; and time passing. | It records no nonce, holds at most one allocation for each client, and sends only whole STUN messages and ChannelData. |

The comment at the top of each target says more about how it builds its
inputs and why it checks what it does.

## Running them

cargo-fuzz runs on Linux and macOS. Install it once:

```sh
cargo install cargo-fuzz --locked
```

Then run the targets with `scripts/fuzz.sh`. It installs the nightly Rust
that the sanitizers need, pinned in the script, copies the main workspace's
`Cargo.lock` into `fuzz/`, and passes its arguments to `cargo fuzz`:

```sh
scripts/fuzz.sh list                                    # the targets
scripts/fuzz.sh run turn_server                         # until it fails or you stop it
scripts/fuzz.sh run turn_server -- -max_total_time=600  # for ten minutes
scripts/fuzz.sh run turn_server --jobs 4                # on four cores
```

The first build compiles every dependency with the sanitizers, which takes
about six minutes on four cores; later ones rebuild only what changed. Each
target keeps the inputs that reached new code in `fuzz/corpus/<target>/`,
and the next run starts from them. The inputs a target failed on go to
`fuzz/artifacts/<target>/`. Neither folder is committed.

## When a target fails

cargo fuzz prints the input that failed, as the target saw it, and how to
reproduce it and make it smaller:

```sh
scripts/fuzz.sh run turn_server fuzz/artifacts/turn_server/crash-<hash>    # reproduce
scripts/fuzz.sh tmin turn_server fuzz/artifacts/turn_server/crash-<hash>   # shrink
scripts/fuzz.sh fmt turn_server fuzz/artifacts/turn_server/minimized-from-<hash>
```

Fix the bug, and add a unit test with the small input beside the code it was
in, so that it stays fixed without the fuzzer.

## In CI

Pull requests that change what the targets build check that the targets
still build and pass Clippy and rustfmt: the `fuzz` job in
`.github/workflows/ci.yml`. They don't fuzz.

`.github/workflows/fuzz.yml` fuzzes every day: each target for ten minutes on
every core, starting from the corpus the last run left, which the Actions
cache keeps. A target that fails fails the run, and the inputs it failed on
are the run's `fuzz-artifacts`: download them, and reproduce each with
`scripts/fuzz.sh run <target> <input>`. To fuzz now, or for longer, run the
workflow from the Actions tab and choose the minutes.

## How it is put together

- `fuzz/` is a Cargo workspace of its own, so that the main workspace, which
  builds on Windows and macOS too, never builds libFuzzer. `scripts/fuzz.sh`
  builds it with the main workspace's `Cargo.lock`, so it fuzzes the
  dependency versions that ship; `fuzz/Cargo.lock` is not committed.
- A target calls the code it fuzzes, not a copy. What a crate keeps private
  and a target needs, the crate's `fuzzing` feature makes public
  (`meshrmm-file-transfer` has one); nothing that ships turns it on.
- The fuzz build compiles everything it depends on with the sanitizers, and
  the server is too big for that: building it so runs a machine with 8 GB of
  memory out of it. So TURN over TLS's framing is a crate of its own,
  `crates/turn-stream`, and `turn_server` sets up the TURN server as the
  server does rather than calling the server.
- The nightly is pinned in `scripts/fuzz.sh` so that every run builds alike.
  To move to a newer one, change `NIGHTLY` there; CI's build cache follows it.

## Adding a target

`scripts/fuzz.sh add <name>` makes `fuzz/fuzz_targets/<name>.rs` and lists it
in `fuzz/Cargo.toml`. A target that needs structured input derives
`arbitrary::Arbitrary` for it, as `video` and `turn_server` do, which reaches
far more than raw bytes would. Assert what must hold of the result, not only
that nothing panics. Add the target to the table above; CI fuzzes every
target that `scripts/fuzz.sh list` names.
