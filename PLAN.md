# casita — Phase 1 plan (read-only hub alongside Home Assistant)

## Context

Goal: a small single-binary Rust home automation hub that eventually replaces
Home Assistant. Phase 1 is a **read-only mirror** running in parallel with HA:
discover devices, mirror state, store history, expose an API. The repo is empty
(only a one-line README), so everything is new.

Setup as confirmed:
- Shelly: **Gen3 / Gen4 mains devices only** (no Gen1, no battery devices).
- Zigbee: Sonoff USB dongle on the Pi, 2 Sonoff humidity sensors, currently on **ZHA**.
- Host: Raspberry Pi (arm64), Docker, HA Container.
- No MQTT broker yet → the compose Mosquitto becomes the real broker.

Consequences:
- **Zigbee prerequisite (your action, not code):** the dongle can only belong to
  one stack. Before step 3 is useful live you remove the ZHA integration, start
  Zigbee2MQTT from the compose file and re-pair the two sensors. HA can keep
  seeing them through its MQTT integration. README will describe this, including
  the adapter setting that differs between ZBDongle-P (`zstack`) and ZBDongle-E (`ember`).
- **Deferred as agreed:** Gen1-over-MQTT and the inbound WebSocket endpoint for
  sleeping devices. The Shelly adapter keeps transport and status parsing
  separate so both slot in later.
- Digest auth is built and tested against the fake device (unknown whether your
  devices have a password set; it costs little and avoids a lockout later).

## Docs checked

- crates.io (today): tokio 1.54, axum 0.8.9, sqlx 0.9.1, toml 1.2, mdns-sd 0.23,
  tokio-tungstenite 0.30, rumqttc 0.25.1 (pin `~0.25`), tower-http 0.7, sha2 0.11.
- Zigbee2MQTT 2.14 docs (from its GitHub docs repo): `bridge/state`
  (`{"state":"online"|"offline"}`, retained), `bridge/devices` (retained,
  republished on join/leave, carries `definition.exposes`), `bridge/event`,
  `<friendly_name>` JSON state, `<friendly_name>/availability`
  (`{"state":…}`, retained, only when availability is enabled in Z2M).
- Shelly: **`shelly-api-docs.shelly.cloud` is blocked by this session's network
  allowlist.** I used Home Assistant's `aioshelly` source as a reference instead
  (ws `/rpc`, frames with `src`/`dst`, 401 challenge in `error.message`,
  SHA-256 digest with `HA2 = sha256("dummy_method:dummy_uri")`, `nc`, stale-nonce
  retry). If you add that host to the environment's allowed hosts I will verify
  against the official docs before writing step 4; otherwise I proceed from
  aioshelly and we confirm against your real devices.

## Workspace

```
Cargo.toml (workspace, shared deps + lints: clippy warnings denied)
crates/hub-core    entities, state store, event bus, config, command gate, history
crates/hub-mqtt    MqttClient trait + rumqttc impl, watchdog, backoff
crates/hub-z2m     Zigbee2MQTT adapter
crates/hub-shelly  mDNS discovery, WS JSON-RPC client, status mapping
crates/hub-api     axum HTTP + WebSocket
crates/hub-bin     main: config, tracing, wiring, graceful shutdown
```
`hub-mqtt` is one crate more than your list: the MQTT wrapper is needed by
hub-z2m now and Gen1 Shelly later, and keeping rumqttc out of hub-core keeps
core dependency-free. Say so if you'd rather fold it into hub-core.

## Key design

- **Entities:** `EntityId` = `<adapter>.<device>.<key>` (e.g.
  `z2m.0x00124b00….humidity`, `shelly.shelly1pmg4-abc123.switch_0`), stable
  across renames. `EntityKind` enum {Switch, Light, Sensor, Cover, BinarySensor}
  with typed `EntityState` per kind, plus `available: bool`, `last_changed`,
  `last_seen`, device metadata (name, model, adapter).
- **State store:** `RwLock<HashMap>` registry; every accepted change goes out on
  a `tokio::sync::broadcast` bus (`StateChanged`, `EntityAdded/Removed`,
  `AvailabilityChanged`). Unchanged values are dropped (no event, no history row).
  `watch` channel for shutdown and per-adapter health.
- **read_only:** commands are a `Command` type in hub-core that can only be
  dispatched through a `CommandGate`. With `read_only = true` the gate returns
  `Err(ReadOnly)` and never mints the `WriteToken` that the transport layers
  require: `MqttClient::publish` and any non-`Get*` Shelly RPC method take a
  `&WriteToken`. Phase 1 contains no command code at all, and adapters are only
  handed the subscribe-only half of the MQTT trait. Tests assert the gate refuses.
- **MQTT:** our `MqttSubscriber`/`MqttPublisher` traits; rumqttc impl runs the
  event loop in a task, exponential backoff with jitter (1s→60s), resubscribes
  on every ConnAck, and a watchdog that forces a reconnect if no packet
  (incl. PingResp) arrives within 2× keepalive. Connection state on a `watch`.
- **Z2M adapter:** subscribes `<base>/bridge/state`, `bridge/devices`,
  `bridge/event`, `<base>/+` and `+/availability` (friendly names with `/`
  handled via `#` + prefix match). Entities derived from `definition.exposes`.
  Availability = broker connected ∧ bridge online ∧ device availability
  (if published). Compose Z2M config enables availability.
- **Shelly adapter:** mdns-sd browse `_shelly._tcp` (+ optional static
  `[[shelly.device]]` list in config for when mDNS fails); one supervised task
  per device: connect `ws://<ip>/rpc`, `Shelly.GetDeviceInfo`, `Shelly.GetStatus`
  (this first request also registers our `src` for notifications), then apply
  `NotifyStatus` deltas / `NotifyFullStatus` / `NotifyEvent`. WS ping + read
  timeout as liveness; reconnect with backoff; entities go unavailable on
  disconnect and get a fresh full status on reconnect. Maps `switch:N`,
  `light:N`, `cover:N`, `input:N`, plus power/energy/temperature as sensors.
- **History:** sqlx + SQLite (WAL), table `state_history(entity_id, ts, state
  JSON, available)`, written by a bus subscriber in batches; hourly retention
  purge (`history.retention_days`). Last known states are reloaded at startup
  (marked unavailable until the adapter confirms).
- **API:** `GET /entities`, `GET /entities/{id}`, `GET /entities/{id}/history?from&to&limit`,
  `GET /ws` (snapshot, then change events; lagging clients get a resync
  snapshot), `GET /health`. No write endpoints exist.
- **Config:** one `casita.toml` (`read_only`, `[mqtt]`, `[z2m]`, `[shelly]`,
  `[history]`, `[api]`), secrets only from env (`CASITA_MQTT_PASSWORD`,
  `CASITA_SHELLY_PASSWORD`). Unknown keys rejected.
- **Docker:** multi-stage Dockerfile (arm64 + amd64), small runtime image.
  Compose: hub (`network_mode: host`, needed for mDNS), Mosquitto with
  password file, Zigbee2MQTT with the dongle mapped by `/dev/serial/by-id/…`.

## Dependencies (your approval requested)

Runtime: tokio, serde, serde_json, toml, tracing, tracing-subscriber, thiserror,
anyhow (bin only), futures-util, time, rumqttc ~0.25, tokio-tungstenite, mdns-sd,
sha2 + getrandom (digest auth), sqlx (sqlite, runtime-tokio), axum (ws),
tower-http (trace only).
Dev only: reqwest is **not** needed (tests drive axum via `tower::ServiceExt`
and tokio-tungstenite). Mock broker: a ~200-line in-test MQTT 3.1.1 broker
built on `rumqttc::mqttbytes`, so no extra crate, and it can simulate restarts
and silent stalls for the watchdog tests.

## Steps (one small commit series each; fmt + clippy -D warnings + tests before each is called done)

0. `PLAN.md` (this plan), `DECISIONS.md`, README skeleton.
1. Workspace scaffold, config loading + validation, tracing, graceful shutdown (SIGINT/SIGTERM).
2. hub-core: entities, state store, event bus, command gate + read_only tests.
3. hub-mqtt (trait, rumqttc impl, watchdog, backoff, mock broker tests), then
   hub-z2m with fixture tests and broker-restart integration test.
4. hub-shelly: frame/auth/status parsing with fixtures; fake Shelly WS server
   tests (auth challenge, stale nonce, notify deltas, reboot → recovery); mDNS discovery.
5. History store + retention + startup restore.
6. hub-api endpoints + WS stream.
7. Dockerfile, compose, Mosquitto/Z2M configs, README setup incl. ZHA→Z2M migration.

Pushed to `claude/beautiful-johnson-7d75xm` with a PR after step 1, updated per step.

## Fixtures

I have no access to your network, so initial fixtures come from the Z2M docs and
aioshelly's test data, labelled as such. Step 3/4 add a `--record <dir>` flag
that dumps raw inbound MQTT/WS frames; once you run it on the Pi and commit the
output, I replace the synthetic fixtures with your real payloads (Sonoff
sensors, your Shelly models).

## Verification

- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- Integration tests: mock broker (Z2M discovery, state mirror, broker restart,
  stalled connection) and fake Shelly server (auth, notifications, reboot).
- End to end in this container: run `hub-bin` against the mock broker + fake
  Shelly, then `curl /entities`, `/entities/{id}/history` and read the `/ws` stream.
- `docker build` of the image; `docker compose config` validation.
- Not verifiable here: real devices, mDNS on your LAN, the Pi itself. README
  gets a short checklist for you to run on the Pi.
