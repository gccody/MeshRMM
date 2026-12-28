# MeshRMM SCTP packet size patch

Source: crates.io `webrtc-sctp` 0.13.0, the version required by `webrtc`
0.14.0. Upstream crate SHA-256:
`f985465467d8910c1f8ac4382cd64f83b1f6a1a75021a82b221546f6fb3b856f`.
The upstream Rust sources, normalized/original Cargo manifests, README, and
MIT/Apache licenses are retained. The examples are not, and their targets are
removed from the normalized manifest.

The changes from upstream:

- `INITIAL_MTU` is 1136 bytes instead of 1228, and `webrtc` has no setting for
  it. The association never changes it, so it is the size of every full
  packet. With DTLS (37 bytes), UDP and IPv4 (28), upstream's packets are 1293
  bytes, more than a link with an MTU of 1280 carries: Tailscale's, many other
  VPNs' and the least IPv6 allows. Each was sent as two IP fragments, which
  doubles the packets, loses a whole one when either half is lost, and fails
  where a firewall drops fragments. 1136 bytes fit with the longest wrapping, a
  TURN Send indication with an IPv6 peer (59) over IPv6 (48).
- Bundling counts what a DATA chunk takes in the packet: its header and its
  padding too. Upstream checks a chunk's data alone against the room left, so
  a packet of several chunks could pass the MTU by 19 bytes. Fast
  retransmission left out the padding.

The test is `test_packets_fit_a_link_with_an_mtu_of_1280` in
`src/association/association_internal/association_internal_test.rs`.

The crate is outside the workspace, so run its tests directly:
`cd vendor/sctp && CARGO_TARGET_DIR=/tmp/sctp-target cargo test --lib -- --skip fuzz_artifact_test`.
The skipped tests read files the published crate leaves out.

Each peer sizes only the packets it sends, so browsers and peers with another
size are unaffected.

When upgrading WebRTC/SCTP, check whether upstream has a packet-size setting
or finds the path's MTU, and still leaves headers out of its bundling. Remove
the vendor override once it needs neither change.
