# Daemon-to-daemon connections

This page covers how two Flow engines find each other, prove who they are, and exchange messages. It is not the
UI-to-engine interface; that is [`../contracts/`](../contracts/README.md), and a UI never sees anything described
here. For where this fits in the engine, see [`overview.md`](overview.md).

## Layers

```
 link.rs              Hello, Enter/Leave/Input, Arrangement, Heartbeat, Goodbye   (protocol version 3)
 security/            Noise_XX session bound to each side's Ed25519 identity, trust-store check
 channel/             Channel trait: TcpChannel (WebSocket over TCP); BluetoothChannel (feature-gated, unused)
 discovery/           UDP announces on 47824, plus remembered addresses for reconnecting
```

Every layer above `channel/` is written against the `flow_core::channel::Channel` trait and never names a concrete
transport:

```rust
#[async_trait]
pub trait Channel: Send {
    fn kind(&self) -> ChannelKind;
    async fn send(&mut self, msg: ChannelMessage) -> Result<(), ChannelError>;
    async fn recv(&mut self) -> Result<ChannelMessage, ChannelError>;
    async fn close(&mut self) -> Result<(), ChannelError>;
}
```

## Transport

`TcpChannel` (`daemon/src/channel/tcp.rs`) carries `ChannelMessage`s as WebSocket messages over TCP, using
`tokio-tungstenite` with messages capped at 256 KiB. The peer listener binds `0.0.0.0:47825` (`PEER_PORT`, override
with `FLOW_PEER_PORT`); a second instance on the same machine that finds the port taken falls back to an ephemeral
port and announces that one.

`channel::negotiate::connect_best_available` is the only code that knows which transports exist. It picks TCP
whenever the address list has one. `channel::retry::retry_while` repeats a first connect for as long as the failure is
worth waiting out, for example while the other computer is still starting or macOS is still showing its Local Network
prompt.

`ChannelError::NoRoute` reports "no route to host", which on macOS usually means Local Network access was denied and
elsewhere a firewall or a different subnet.

### Bluetooth

`channel/bluetooth.rs` (RFCOMM) and `discovery/bluetooth.rs` exist behind the `bluetooth` Cargo feature. They build
on Linux only (`bluer`, BlueZ) and nothing in the engine calls them, so Flow connects over TCP only. To check they
still compile and pass their unit tests:

```sh
cargo test -p flow-daemon --features bluetooth
cargo clippy -p flow-daemon --features bluetooth --all-targets -- -D warnings
```

Their round-trip tests are `#[ignore]`d because they need a real adapter and `bluetoothd`.

## Discovery

`discovery/tcp.rs` runs one UDP socket on port `47824` (`FLOW_DISCOVERY_PORT`). Every 5 seconds it sends an announce
to the subnet broadcast address of each IPv4 interface, plus `255.255.255.255`, and it answers announces it hears with
a unicast reply. An announce is JSON:

| Field | Meaning |
|---|---|
| `name`, `os` | Shown in the pairing list. |
| `channel_port` | The TCP port this computer's peer listener actually bound. |
| `instance_id` | The sender's identity, used only to ignore its own echoed broadcasts. Never used for trust. |
| `proto` | Announce format, `2` since Flow 3. Older peers omit it. |
| `role` | The sender's role, so the UI can explain a same-role pairing before it is attempted. |
| `reply` | `true` on an answer; answers are never answered. |

`FLOW_DISCOVERY_TARGETS` (comma-separated `host:port`) replaces broadcast with fixed targets, which is how the tests
and the harness keep engines in one process from seeing each other or the LAN.

Discovery is a hint, not a requirement:

- Paired computers store each other's last address. The engine's reconnect supervisor (`service/reconnect.rs`)
  redials those addresses with backoff, so paired computers reconnect on networks that drop broadcast.
- `pair_with_address` pairs with a typed `host` or `host:port` without any discovery.

When discovery finds nothing, check in this order: the startup log line that lists the announce destinations (a VPN
or virtual adapter may be taking the broadcast), the host firewall (UDP `47824` and TCP `47825`), and whether both
computers are on the same subnet and Wi-Fi network without client isolation.

## Identity, encryption and trust

Each engine has an Ed25519 identity keypair stored in its database (`daemon/src/identity/`). The device id of a peer
is derived from its public key.

Every connection, inbound or outbound, starts with `security::Security::initiate` or `accept`:

1. `NoiseChannel` (`channel/noise.rs`) runs a `Noise_XX` handshake with a fresh X25519 key per connection, using the
   `snow` crate.
2. Each side then signs the Noise handshake hash with its Ed25519 key and sends `{public_key, signature}` over the
   encrypted session. That binds the session to a proven identity. Everything after this, including every
   `ChannelMessage`, travels encrypted inside `ChannelMessage::Noise` frames.
3. The responder (`DaemonService::accept_incoming_peer_channel`) looks the proven key up in the device table:
   - a paired key gets a link;
   - an unknown key is treated as a pairing attempt and waits for the local user to accept or reject it.

The Noise-to-Ed25519 binding is this project's own construction and has not had an independent security review.

### Pairing

The pairing handshake (`channel/handshake.rs`) sends `PairingRequest` and `PairingDecision` inside
`ChannelMessage::Pairing`, over the already-encrypted session. Both computers show the same verification code,
derived from both proven public keys (`pairing_fingerprint::pairing_code`), so a user can tell whether a third
machine is in the middle. On the receiving side:

- No UI connected: the request is rejected.
- No answer within 30 seconds: rejected.
- Only one request is shown at a time; others are rejected while one is pending.
- If the initiator cancels, the request is withdrawn from the receiving UI.

Accepting stores the peer's public key, which makes it trusted for every later connection. There is no rate limit
beyond one pending request at a time, so a hostile host on the LAN can keep the prompt occupied.

### Development mode without security

`FLOW_DEV=1 FLOW_SECURITY=insecure` swaps the Noise session for a plaintext identity exchange
(`security/plaintext.rs`) and accepts every pairing request without a prompt, so two headless daemons can be paired
and watched end to end with no UI. Each side's identity key is only claimed, not proven, and nothing is encrypted. Release builds of the desktop app ignore both variables.

## Link messages

After the session is established, `link.rs` exchanges `ChannelMessage` values (`core/src/channel/mod.rs`). They use
serde's default externally tagged JSON, for example `{"Leave":{"seq":12}}` or `"Heartbeat"`.

| Message | Direction | Purpose |
|---|---|---|
| `Hello { protocol_version, role, os, screen, device_name }` | both | First frame. Another `protocol_version` is refused with `protocol_mismatch`, a same-role pair with `role_conflict`. |
| `Enter { seq, x, y, held_modifiers }` | controller → controlled | Start receiving input; warp the cursor to `(x, y)`. |
| `Leave { seq }` | controller → controlled | Stop; release every held key and button. |
| `Input { seq, event }` | controller → controlled | One keyboard or mouse event. Valid only between `Enter` and `Leave`. |
| `Arrangement { controller, controlled }` | controller → controlled | Both screens' rectangles in the controller's layout. Sent on link-up and on every change. |
| `ScreenInfo { width, height }` | controlled → controller | The screen size changed. |
| `ReleaseRequest` | controlled → controller | The controlled user wants their machine back. |
| `Heartbeat` | both | Every 2 s. A link with 7 s of silence is closed. |
| `Goodbye { reason }` | both | Orderly close (`role_conflict`, `protocol_mismatch`, `shutdown`, …). |
| `Pairing(..)` | both | Pairing handshake. |
| `Noise(bytes)` | both | Noise handshake frames and encrypted payloads. Only the security layer reads these. |

`seq` is one counter per connection, shared by `Enter`, `Leave` and `Input`. The controlled side drops anything at or
below the last value it accepted, which protects against replay within a session.

## Tests

| Test | What it proves |
|---|---|
| `daemon/tests/noise_channel.rs` | A relay sniffing the TCP bytes never sees a plaintext marker sent through `NoiseChannel`, and does see it over a plain `TcpChannel` (the control). |
| `daemon/tests/pairing_over_channel.rs` | Accept and reject over real loopback sockets. |
| `daemon/tests/link_roles.rs` | Hello, role conflicts, heartbeat silence releasing held keys. |
| `daemon/tests/two_engines.rs` | Two complete engines discover, pair and switch over loopback. |
| `daemon/tests/real_network_expectations.rs` | One-way broadcast, no broadcast after pairing, restarts in either order, pairing by address, Retry. |
