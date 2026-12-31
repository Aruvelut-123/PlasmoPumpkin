# PlasmoPumpkin

A [Plasmo Voice](https://github.com/plasmoapp/plasmo-voice)-compatible voice server for
[Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), written in Rust and shipped as a
`wasm32-wasip3` WebAssembly component. Players who have the Plasmo Voice mod connect over
UDP and hear each other by proximity, using the normal in-game voice settings screen.

This build targets Pumpkin `0.3.1+26.4.1-26.70` (Java 26.4, protocol 778).
The Rust SDK from that release provides the Wasm API `pumpkin:plugin@0.2.0`.

## Workspace

| Crate | Target | What it is |
| --- | --- | --- |
| [`plasmo-voice-core`](crates/plasmo-voice-core) | any (host) | the Plasmo Voice wire format: UDP + TCP codecs, packet registry, data models |
| [`plasmo-voice-plugin`](crates/plasmo-voice-plugin) | `wasm32-wasip3` | the voice server: control plane, UDP audio relay, keep-alive, persistence, translated `LanguagePacket` replies |

## Verification

Two simulated clients advertising Plasmo Voice 2.1.17 completed the handshake,
key exchange, UDP relay and mute checks on the pinned server. A real modded client
is still needed to check audible playback and the voice settings screen.

## Quick start

```powershell
rustup target add wasm32-wasip3
cargo build --locked --target wasm32-wasip3 -p plasmo-voice-plugin --release
```

Stop the server and copy `target/wasm32-wasip3/release/plasmo_voice_plugin.wasm` to
`plugins/plasmo-voice.wasm`. Keep `plugins/data/plasmo-voice/` when upgrading to reuse
the configuration, keys, port and mutes. Pre-approve the plugin in `pumpkin.toml`.

```toml
[plugins.overrides."plasmo-voice"]
loopback_only = false
allowed_permissions = [
    "network.udp",
    "network.udp.connect",
    "network.udp.outgoingdatagram",
    "fs.read.data",
    "fs.write.data",
]
```

Start Pumpkin and forward the **voice UDP port** printed at startup for remote clients.
Restart Pumpkin when replacing the component. The host keeps registered commands in
memory until restart.

## How it works

* **Audio encryption** — the server generates a 16-byte AES key on first load and
  persists it in `state.toml`. During registration the server wraps the key for each
  client with RSA/PKCS1v15 and sends it in `ConfigPacket.encryption`. It relays
  encrypted Opus frames verbatim. The server never touches the
  audio cipher. The protocol leaves `encryption` nullable and the client
  (`ModServerConnection.handle`) natively runs plaintext when it is — so a client that
  sends no usable public key gets a `ConfigPacket` without one and speaks in the clear,
  where upstream instead aborts the config packet entirely for that client.
* **Proximity voice** — players hear each other by distance, with the activation and
  source line from the in-game voice settings screen. When a player changes the
  distance, everyone who hears them is sent a `DistanceVisualize` circle update —
  after the first set, exactly like upstream `onActivationDistanceChange`.
* **Server-side mutes** — `/vmute`, `/vunmute` and `/vmutelist` enforce silence in
  voice chat (the relay drops the muted player's frames and their mute state is
  broadcast to every voice client), persist to `mutes.toml`, and announce to the
  muted player with upstream's own wording — `"You've been muted …"`, and
  `"You've been unmuted"` when a temporary mute expires (`voice.notify.unmuted`).
* **Hosted configuration** — on first run the plugin writes a commented
  `config.toml` template (with the state file, in the plugin data folder); the UDP
  port, keep-alive timeout, advertised IP, the per-tick datagram budget, the audio
  sample rate and MTU size, the proximity distances (`8,16,32`), the default
  distance, the extra broadcast radius and the unmute notification are read from it
  at load. Every key is optional — delete one to keep the default.
* **Localized replies** — `LanguagePacket` is answered in the client's own locale.

## Logs

A loaded server prints, at startup:

```text
[INFO] the Plasmo Voice server is listening on UDP port 51572 (tick handler 0, channel handlers [1, 2, 3, 4, 5], 3 commands)
[INFO] the voice tick pump is running: the UDP socket on port Some(51572) is being drained
```

A client joining adds lines like these. Redact session secrets before sharing logs.

```text
[INFO] starting the voice handshake with <player>
[INFO] a voice client identified itself: <uuid> on <mod version> (mc <mc version>), told to use UDP <ip>:<port> with secret <uuid>
[INFO] a voice client opened its UDP connection from <address> (player <uuid>)
[INFO] the client asked for the server's translations; replying with 1 entries
```

* No startup line at all → the plugin is not loaded; check the permissions above.
* The startup lines but no handshake → Pumpkin is not delivering the join event.
* A handshake but no "opened its UDP connection" → the client's datagrams never arrive:
  address, UDP port, firewall. That is exactly the client's *"Cannot connect to the UDP
  server. It's likely that the UDP port is closed."*

## Translations

`LanguagePacket` is answered in the client's own locale from
[`crates/plasmo-voice-plugin/languages/`](crates/plasmo-voice-plugin/languages) — 18 locales,
with `en_us` filling what a translation does not carry. It is not cosmetic: without it the
voice settings screen prints the raw `pv.activation.proximity` key in place of the source
line's name.

## Scope

The plugin targets a
**zero-addon upstream server** — stock `plasmo-voice` registers nothing more:

* Only the **proximity** activation and source line exist (`ProximityServerActivation`
  is the only activation upstream registers by default). Only **player** voice sources
  are relayed — no addon/entity/static variants, same as upstream's own server.
* `config.toml` covers the server-runner knobs (`port`, `keep_alive_timeout_ms`,
  `advertised_ip`, `max_datagrams_per_tick`, `sample_rate`, `mtu_size`, `distances`,
  `default_distance`, `max_extra_audio_broadcast_distance`, `notify_unmuted`,
  `notify_muted`, `default_language`, `forced_language`, `client_mod_min_version`) and
  is **global** — upstream's `VoiceServerConfig` has no per-world section either.
* No server-side jitter buffer, reordering or packet-loss concealment — frames are
  relayed as they arrive, and the client's own jitter buffer smooths the stream (the
  same split upstream relies on).
* **Vanish is honored**: a periodic `canSee` sweep (once a second) mirrors the host's
  hide/show state into the relay, and a vanished pair goes silent in **both** directions.
* **Mute permissions** default to operators. The commands `/vmute`, `/vunmute` and
  `/vmutelist` check `plasmo-voice:pv.mute`, `plasmo-voice:pv.unmute` and
  `plasmo-voice:pv.mutelist`, respectively. The first two commands accept names,
  UUIDs and `@`-selectors for online players. Mutes persist across restarts in
  `mutes.toml` and temporary mutes lift automatically.
* **Positions are live**: the relay re-reads every voice player's position from the
  host on a per-tick schedule (the move event is only a sub-tick hint), so distance
  filtering never depends on events arriving.
* **Permissions are live**: `ConfigPacket` still carries upstream's default
  `pv.allow_freecam: true`, but the server re-reads the host's real permission
  every second and re-sends `ConfigPlayerInfo` as soon as it differs — a
  mid-session change reaches the client the way upstream's event would.
  (`DistanceVisualize` **is** sent on proximity distance changes.)

What a **full upstream deployment** can do that this plugin cannot:

* **Addon-host.** Extra activations ("global" channels and the like), extra source
  lines and entity/static sources are registered by Java addons through the server
  API. Pumpkin exposes no such plugin API, so this plugin cannot host them; the
  client would need those brands to exist on the wire, and they do not here.

## Development

Contributor rules, the protocol and plugin-ABI invariants, the upstream reference notes and
the longer list of gaps live in [`AGENTS.md`](AGENTS.md). The commands CI runs are the
canonical ones:

| Task | Command |
| --- | --- |
| Whole workspace tests | `cargo test --workspace` |
| Format check | `cargo fmt --all -- --check` |
| Host lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Component lint | `cargo clippy --locked --target wasm32-wasip2 --target wasm32-wasip3 -p plasmo-voice-plugin --all-targets -- -D warnings` |
| Component build | `cargo build --locked --target wasm32-wasip2 --target wasm32-wasip3 -p plasmo-voice-plugin --release` |

WASIp2 is an additional compile check. Install only the WASIp3 build on this release.
CI checks the exported callbacks and WASI imports with `wasm-tools component wit`.

## Credits

This server speaks the protocol of **[Plasmo Voice](https://github.com/plasmoapp/plasmo-voice)**
by [plasmoapp](https://github.com/plasmoapp), and could not exist without it. Packet ids,
field layouts and wire semantics were reimplemented from `su.plo.voice.proto`, and the locale
files under
[`crates/plasmo-voice-plugin/languages/`](crates/plasmo-voice-plugin/languages) are upstream's
own translations, taken from
[plasmoapp/plasmo-voice-crowdin](https://github.com/plasmoapp/plasmo-voice-crowdin). Thank you.

## License

**LGPL-3.0** — see [LICENSE](LICENSE). The licence Plasmo Voice itself uses, and therefore
the one this project uses too.
