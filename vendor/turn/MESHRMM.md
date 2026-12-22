# MeshRMM TURN patches

Source: crates.io `turn` 0.11.0, the version required by `webrtc` 0.14.0.
Upstream crate SHA-256:
`5ed995882f66ab94238de77c62e5e778389698ab700afa4696f4754da8f457cb`.
The upstream Rust sources, normalized/original Cargo manifests, README, and
MIT/Apache licenses are retained. The examples and benchmark are not, and their
targets are removed from the normalized manifest.

The first two changes from upstream are in `src/server/request.rs`, and each has
a unit test in `src/server/request/request_test.rs`.

## Stateless nonces

- The server's nonces are stateless: the issue time followed by its
  HMAC-SHA256 under a key generated once per process. `respond_with_nonce` no
  longer records the nonces it issues, and `authenticate_request` accepts one
  that verifies and is younger than `NONCE_LIFETIME` (one hour).
- Upstream recorded every issued nonce in `Server::nonces` and removed one only
  when a request presented it again. Every unauthenticated Allocate, Refresh,
  CreatePermission or ChannelBind request adds a nonce, so a flood of them
  (with spoofed sources, over UDP) grew the server's memory without bound.
  `turn` 0.17.2 still does this.
- The `nonces` map stays for API compatibility and upstream's tests, which
  insert nonces into it directly. Those are still accepted.

The test is `test_stateless_nonces`.

## Channel numbers

- `handle_channel_bind_request` refuses a channel number that
  `ChannelNumber::valid` rejects, anything outside 0x4000 through 0x7FFF, with
  400 (Bad Request) and binds nothing. RFC 5766 section 11.2 says to refuse it.
- Upstream bound any number. Data from the peer on such a channel then reached
  the client framed with a number ChannelData can't carry, so the client could
  read it as neither ChannelData nor STUN. Only the client that bound the
  channel got it, and the TURN client in this crate only binds valid numbers.
  MeshRMM's `turn_server` fuzz target (`fuzz/fuzz_targets/turn_server.rs`)
  found it. `turn` 0.17.4 refuses these numbers itself.

The test is `test_channel_bind_refuses_numbers_channel_data_cannot_carry`.

## Ended sessions in the log

- `Server::read_loop` in `src/server/mod.rs` logs a datagram that finds no
  allocation or no such user at debug level. Other failures stay errors.
- Upstream logs both as errors. MeshRMM deletes a session's allocations and
  refuses its credentials the moment the session ends, while its peers still
  send, so every relayed session left errors in the server's log that meant
  nothing.

The test is `datagrams_after_a_session_ended_are_not_logged_as_errors` in
`server/tests/integration/remote_sessions.rs`.

## Testing and upgrading

Only the server half changes. The Agent and viewer use this crate's TURN client
through `webrtc`, which is unaffected.

The crate is outside the workspace, so run its tests directly:
`cd vendor/turn && CARGO_TARGET_DIR=/tmp/turn-target cargo test --lib`.
`server/tests/remote_sessions.rs` exercises the patched authentication end to
end through the MeshRMM server.

When upgrading WebRTC/TURN, check whether upstream still keeps issued nonces,
still binds any channel number and still logs those datagrams as errors. Reapply the patches it still needs, and
remove the vendor override once it needs none.
