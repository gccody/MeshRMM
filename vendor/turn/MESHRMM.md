# MeshRMM TURN patches

Source: crates.io `turn` 0.11.0, the version required by `webrtc` 0.14.0.
Upstream crate SHA-256:
`5ed995882f66ab94238de77c62e5e778389698ab700afa4696f4754da8f457cb`.
The upstream Rust sources, normalized/original Cargo manifests, README, and
MIT/Apache licenses are retained. The examples and benchmark are not, and their
targets are removed from the normalized manifest.

The changes from upstream, each with its tests:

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

The test is `test_stateless_nonces` in `src/server/request/request_test.rs`.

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

The test is `test_channel_bind_refuses_numbers_channel_data_cannot_carry` in
the same file.

## Ended sessions in the log

- `Server::read_loop` in `src/server/mod.rs` logs a datagram that finds no
  allocation or no such user at debug level. Other failures stay errors.
- Upstream logs both as errors. MeshRMM deletes a session's allocations and
  refuses its credentials the moment the session ends, while its peers still
  send, so every relayed session left errors in the server's log that meant
  nothing.

The test is `datagrams_after_a_session_ended_are_not_logged_as_errors` in
`server/tests/integration/remote_sessions.rs`.

## Limits on what a client can hold

- An allocation has permissions for at most `MAX_PEERS` (256) addresses and at
  most as many channels, and refuses more with 508 (Insufficient Capacity) or,
  for channels, 400. A `Permission` holds when it ends, and expired ones are
  dropped when room is needed.
- Upstream keeps any number, each with a Tokio task for its timer. A client
  with valid credentials could ask for a permission for every IPv4 address and
  use up the server's memory.
- A username has at most `MAX_ALLOCATIONS_PER_USERNAME` (16) allocations on a
  listener, and one more closes its oldest: upstream lets one username take
  every relay port. The oldest goes, rather than the new one being refused,
  because a peer that reconnects on a bad network leaves allocations behind
  that nothing closes until they expire.
- `Server::delete_allocations_by_client` deletes the allocations of a client
  whose connection closed, for the server's tunnels.

The tests are `test_limits_peers` in `src/allocation/allocation_test.rs` and
`test_username_keeps_its_newest_allocations` in
`src/allocation/allocation_manager/allocation_manager_test.rs`.

## Deleting allocations

- `Server` keeps its listeners' allocation managers and calls them directly.
  Upstream sends each deletion through a broadcast channel of 16, and a
  listener that falls behind skips deletions, so when many sessions ended at
  once some kept their relays.
- `handle_allocate_request` checks the username again once the allocation is
  there, and deletes it if the username was refused meanwhile: its deletion
  may have run just before.
- `Manager::close` deletes its allocations. Upstream only marks them closed,
  which leaves their sockets open for as long as the manager lives, and here
  the server keeps it.

## Testing and upgrading

Only the server half changes. The Agent and viewer use this crate's TURN client
through `webrtc`, which is unaffected.

The crate is outside the workspace, so run its tests directly:
`cd vendor/turn && CARGO_TARGET_DIR=/tmp/turn-target cargo test --lib`.
`server/tests/remote_sessions.rs` exercises the patched authentication end to
end through the MeshRMM server.

When upgrading WebRTC/TURN, check whether upstream still keeps issued nonces,
still binds any channel number, still logs those datagrams as errors, still
keeps any number of permissions and allocations, and still broadcasts deletions. Reapply the patches it still needs, and
remove the vendor override once it needs none.
