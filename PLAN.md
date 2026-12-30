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
- Shelly: `shelly-api-docs.shelly.cloud` was blocked while step 4 was written,
  so the adapter was first built from Home Assistant's `aioshelly` source. The
  host was allowed afterwards and the adapter was checked against the official
  Gen2+ docs (RPC protocol, RPC channels, notifications, authentication and
  the Shelly, Switch, Light, Cover and Input components); see DECISIONS.md 22
  and 41-43 for what changed.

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

## Steps and status

All Phase 1 steps are implemented; each passed fmt, clippy (warnings denied)
and tests before it was committed.

- [x] 0. `PLAN.md`, `DECISIONS.md`, README.
- [x] 1. Workspace scaffold, config loading + validation, tracing, graceful shutdown.
- [x] 2. hub-core: entities, state store, event bus, command gate.
- [x] 3. hub-mqtt (client, watchdog, backoff, mock broker) and hub-z2m.
- [x] 4. hub-shelly: RPC frames, digest auth, status mapping, sessions, mDNS, fake device.
- [x] 5. hub-history: SQLite history, retention, restore at startup.
- [x] 6. hub-api: HTTP routes and WebSocket stream.
- [x] 7. Dockerfile, compose, Mosquitto/Zigbee2MQTT configs, setup script.

Changes from the plan as first written:

- History got its own crate, `hub-history`, to keep sqlx out of core.
- Dropped as unnecessary: `time`, `getrandom`, `tower-http`. Added: `bytes`
  (test broker only) and `tower` (API tests only).
- The Shelly adapter was written from aioshelly, then checked against the
  official docs once they were reachable. Its fixtures are aioshelly's real
  Gen2/Gen3/Gen4 payloads.
- Added a GitHub Actions workflow (fmt, clippy, tests).
- Zigbee2MQTT fixtures are still hand-written from the docs.
- Added a simulator example and a `--healthcheck` mode.

Not verified, because it needs your network: real Shelly devices, mDNS on
the LAN, the Zigbee dongle, and running on the Pi itself.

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

---

# Phase 2 plan: commands and automations

Status: **implemented** (approved 2026-12-19, `jiff` included). Checked with
unit and integration tests and an end-to-end run against the simulator in
both modes; not yet tried on real devices.

Deviations from the plan as written below:

- An automation action is checked against the entity's *kind* at startup,
  not its command list (restored entities have none until their adapter is
  back).
- API status codes gained 503 `no_adapter`.
- A request with a missing or wrong token is not written to the audit log.
- Added after review: `hysteresis` on threshold triggers, and a threshold
  already passed at startup fires (the plan said it would not).

## Scope as agreed

- Commands for: Shelly switches (1PM Gen4 sockets), Shelly covers (2PM in
  cover mode, blinds) and Zigbee devices through Zigbee2MQTT.
- Automation triggers: state change and time of day. No sun events, no
  button events yet (the trigger type is an enum, so they can be added).
- Automations live in `casita.toml` as `[[automation]]`, applied on restart.
- Write endpoints need a bearer token from `CASITA_API_TOKEN`; reads stay open.

You wrote "2PM Gen5". The adapter does not care about the generation (any
Gen2+ device speaks the same RPC), so this needs no special handling; I only
need a `--record` capture or `Shelly.GetStatus` output of that device to add
it as a fixture.

Shelly lights (`Light.Set`) are left out: you did not select them. The action
type has room for them.

## Design

**Commands (hub-core).** `Command { entity, action }` with
`Action = TurnOn | TurnOff | Toggle | Open | Close | Stop | SetPosition(0..=100)`.
A `CommandRouter` is the only way to send one:

1. look up the entity; reject unknown, unavailable, or wrong kind
   (`open` on a switch);
2. `CommandGate::authorize()`; with `read_only = true` this fails here and
   no adapter code runs;
3. hand command + `WriteToken` to the owning adapter over a channel and wait
   for its answer with a timeout (5 s).

State is never set optimistically. The store changes only when the device
reports its new state, exactly as in Phase 1. A command's result says
"accepted by the device", not "state changed".

**Shelly.** The RPC `Method` enum gains `Switch.Set`, `Switch.Toggle`,
`Cover.Open`, `Cover.Close`, `Cover.Stop`, `Cover.GoToPosition`. These
variants can only be constructed with a `&WriteToken`; the three `Get*`
methods stay token-free. The session task takes commands from a channel
between notifications. `GoToPosition` is refused locally when the cover
reports it is not calibrated (`pos_control = false`). Parameters are checked
against the official docs before coding.

**Zigbee2MQTT.** Publish to `<base>/<friendly_name>/set` through the existing
`MqttPublisher` (which already requires the token). Only exposes whose
`access` has the "set" bit become commandable; payloads use the expose's own
`value_on` / `value_off` / property name. Your two humidity sensors expose
nothing settable, so this path is tested against the mock broker only until
you own a Zigbee actuator. I will say so in the README.

**API.** `POST /entities/{id}/command` with `{"action":"turn_on"}` or
`{"action":"set_position","position":40}`. Requires
`Authorization: Bearer <CASITA_API_TOKEN>` (constant-time compare).
Answers: 200 accepted, 401 no/wrong token, 403 hub is read-only,
404 unknown entity, 409 unavailable, 422 action does not fit the entity,
502 device refused, 504 no answer. Entities gain a `commands` list so a
client knows what each accepts. With `read_only = false` and no token set
the hub refuses to start.

**Automations (new crate `hub-automation`).**

```toml
[[automation]]
name = "Bathroom fan on"
trigger = { entity = "z2m.0x00124b00aabbccdd.humidity", above = 70, for = "5m" }
action = [{ entity = "shelly.shelly1pmg4-aabbcc.switch_0", do = "turn_on" }]

[[automation]]
name = "Blinds down at night"
trigger = { at = "21:30", days = ["mon", "tue", "wed", "thu", "fri"] }
condition = [{ entity = "shelly.shelly2pm-ddeeff.cover_0", state = "open" }]
action = [{ entity = "shelly.shelly2pm-ddeeff.cover_0", do = "close" }]
```

- State trigger: `to` / `from` for on/off and cover states, `above` / `below`
  for numbers, optional `for` (must hold that long; restarts when it stops
  holding). Fires on the edge, not on every report. A state that is already
  true at startup does not fire. An entity becoming unavailable cancels a
  pending `for`.
- Time trigger: `at = "HH:MM"` local time, optional `days`. Missed times
  (hub was down) are not replayed.
- Conditions: all must hold; entity state/threshold, or a time window
  (`after` / `before`).
- Actions: commands in order, each optionally with `delay = "30s"`. A failed
  action is logged and the rest still run.
- Guard: an automation that fires more than 20 times in a minute is disabled
  until restart, with an error log (protects relays from a feedback loop).
- **Dry run:** with `read_only = true` automations are evaluated and log
  "would run …" but send nothing. This lets you check rules next to Home
  Assistant before going live.
- Config errors (bad syntax, unknown action, action that cannot fit the
  entity kind) stop the hub at startup. Unknown entity ids only warn, since
  devices can appear later.
- `GET /automations` lists each rule with last fired time and whether it is
  disabled.

**Audit.** Every command attempt (API or automation, sent, refused or dry
run) is logged and written to a new `commands` table with source, entity,
action and result; `GET /commands?limit=` reads it. Same retention as history.

**Going live.** `read_only` stays the single switch. README gets a short
checklist: dry-run first, then set `read_only = false` and
`CASITA_API_TOKEN`. Two hubs commanding the same device do not conflict at
protocol level, but automations for the same thing should exist in only one
of casita and Home Assistant.

## New dependency (your approval requested)

- **`jiff`** for local time with daylight saving (time-of-day triggers and
  windows). It reads the system time zone database; I will check that the
  distroless image ships one and otherwise enable jiff's bundled copy. New
  config: `timezone = "Europe/Vienna"` (default: system zone).
  Alternative: `chrono` + `chrono-tz` (two crates, larger). Without any such
  crate only UTC times would be possible, which breaks twice a year.

Nothing else is added. Durations like `"5m"` are parsed by hand.

## Steps (each: fmt, clippy -D warnings, tests, small commits)

1. hub-core: `Command`, `Action`, `CommandRouter`, per-entity `commands`; tests
   incl. read-only refusal before any adapter is reached.
2. hub-shelly: mutating methods behind the token, command channel, fake
   device answers `Switch.*` / `Cover.*`; tests for success, device error,
   timeout, uncalibrated cover, and that read-only sends nothing.
3. hub-z2m: settable exposes, `/set` publishing; mock-broker tests.
4. hub-api: token auth, `POST …/command`, status codes.
5. Audit table and `GET /commands`.
6. hub-automation: config parsing + validation, state triggers with `for`,
   conditions, actions, loop guard, dry run; tested with a fake clock.
7. Time triggers and windows with `jiff`; DST tests.
8. Wiring in hub-bin, `GET /automations`, simulator support, README,
   DECISIONS, end-to-end run against the simulator in both modes.

## Not verifiable here

Real relays and blinds. The first live test should be you switching one
socket through the API with me reading the logs you send back.

---

# Phase 3 plan: dashboard (PWA) and notifications

Status: **implemented.** Checked with unit and integration tests and in
Chromium against the simulator. Not checked: delivery through the real push
services, installing on a phone, `tailscale serve`, the Pi.

Deviations from the plan below:

- The VAPID key comes from `CASITA_VAPID_PRIVATE_KEY` (user decision), not
  from the database.
- Hidden entities are a `[dashboard]` setting, not a room setting.
- A read-only hub needs `CASITA_API_TOKEN` to turn on push (the plan said
  this only implicitly).
- `reqwest`'s `rustls` feature builds `aws-lc-rs`, which makes the first
  build slower than expected. `ring` would be lighter but needs `rustls`
  as a direct dependency; not done without asking.
- Failed sends are retried three times (5 s, 30 s, 2 min).

## Scope as agreed

- Dashboard as a PWA in plain HTML, CSS and JavaScript, no build step,
  embedded in the casita binary (still one file to deploy).
- Devices grouped by rooms from `casita.toml`.
- History charts for sensors, an automations page with the command log.
- Notifications by Web Push from the installed PWA.
- A `notify` action for automations.

Not in this phase: device-offline alerts (not selected), editing automations
or rooms in the browser (config stays in the file), user accounts.

## What you need on your side

Web Push only works under conditions the hub cannot provide by itself:

1. **HTTPS.** Browsers allow service workers and push only on HTTPS. The
   simplest way with your setup is `tailscale serve`, which gives the Pi a
   `https://<pi>.<tailnet>.ts.net` address with a real certificate. The hub
   keeps serving plain HTTP on port 8080; README will have the command.
   On the LAN over plain `http://pi:8080` the dashboard works, but without
   install and without push.
2. **Outbound internet from the Pi** to the browser vendors' push servers
   (`fcm.googleapis.com` for Chrome/Android, `web.push.apple.com` for
   iPhone, `updates.push.services.mozilla.com` for Firefox). Every Web Push
   goes through them; the content is end-to-end encrypted, they see only
   that a message of some size was sent. If the internet is down, pushes do
   not arrive. This is the one part of casita that is not local.
3. **iPhone:** iOS 16.4 or later, and the dashboard added to the home screen
   first; Safari gives no push to a normal tab.

## Design

**Serving the app (hub-api).** `GET /` and a handful of static files
(`app.js`, `style.css`, `sw.js`, `manifest.webmanifest`, icons) compiled in
with `include_str!` / `include_bytes!`. Strict `Content-Security-Policy`
(own origin only, no inline script). No CDN, no external font: it must work
with the internet down.

**Dashboard.** One page, three views:

- *Home:* a section per room; cards per entity. Switch: toggle. Cover:
  open / stop / close and a position slider when positioning is available.
  Sensor: value and unit; tap for a history chart (24 h / 7 d, plain SVG,
  from the existing history endpoint). Unavailable entities are greyed out.
- *Automations:* rules with enabled / dry-run state, last fired, and the
  recent command log (`GET /commands`).
- *Settings:* API token, notifications on/off for this device, test
  notification, connection state.

Live updates over the existing `/ws` stream, with reconnect. State shown is
always the device's reported state (no optimistic toggles; a pending command
shows a spinner until the report arrives or the command fails).
Light and dark theme following the system. Works on a phone first.

**Auth.** Reading stays open, as today. Anything that writes (commands,
push subscription, test notification) needs the bearer token. The dashboard
asks for it once in Settings and keeps it in the browser's local storage.
Without a token the dashboard is a read-only view.

**Rooms.**

```toml
[[room]]
name = "Bathroom"
members = ["z2m.0x00124b00aabbccdd", "shelly.shelly1pmg4-aabbcc.switch_0"]
```

A member is a device (`<adapter>.<device>`, all its entities) or a single
entity id. Order in the file is the order on screen. Everything unassigned
goes to "Other". New read endpoint `GET /rooms`. Optional
`[dashboard] hidden = ["*.linkquality"]` keeps noisy entities off the
dashboard (a device, an entity, or `*.<key>` for one key on all devices).

**Web Push (new crate `hub-notify`).**

- The VAPID key pair comes from `CASITA_VAPID_PRIVATE_KEY`. `GET /push/key` hands the public key to the dashboard,
  `POST /push/subscriptions` / `DELETE` store and remove a browser's
  subscription (table `push_subscriptions`).
- Sending: payload encrypted per RFC 8291 (`aes128gcm`), authorised per
  RFC 8292 (VAPID), then an HTTPS POST to the subscription's endpoint.
  I implement these two RFCs on top of audited primitives and test them
  against the RFCs' own test vectors, plus a fake push service in the tests
  that decrypts what the hub sent.
- Endpoints are accepted only if they are HTTPS and on a known push service
  host (Google, Apple, Mozilla, Microsoft), so a stolen token cannot make
  the hub send requests to arbitrary addresses.
- A subscription the push service reports as gone (404 / 410) is deleted.
  Other failures are retried a few times with backoff, then logged.
- Every notification is also written to a `notifications` table and shown
  in the dashboard (`GET /notifications`), so nothing is lost when push
  is not set up or the phone is offline.

**Notify action.**

```toml
[[automation]]
name = "Humidity warning"
trigger = { entity = "z2m.0x00124b00aabbccdd.humidity", above = 75, for = "10m" }
action = [{ notify = "Bathroom humidity is {value} %", title = "casita" }]
```

`{value}` is the trigger entity's current value, `{name}` its name.
Notifications are sent even while `read_only = true`: they do not touch any
device, and it is the easiest way to see that a rule works. They count for
the loop guard like any other action.

## Decisions

1. **VAPID private key from the environment.** `CASITA_VAPID_PRIVATE_KEY`
   (32 bytes, base64url), generated once by `deploy/setup.sh`, in line with
   "secrets from env vars". It must stay the same forever: a new key
   silently breaks every existing subscription. Without it, push is off and
   notifications only show in the dashboard.
2. **Contact address.** Push services require a contact (`mailto:` or URL)
   in every request; Apple rejects obviously fake ones. Setting
   `[notifications] contact = "mailto:you@example.com"`, required when the
   VAPID key is set. It is sent to Google/Apple/Mozilla with each push.
3. **Hidden entities** are a dashboard setting, not a room setting:
   `[dashboard] hidden = ["*.linkquality", ...]`.

## New dependencies

Web Push needs elliptic-curve crypto and an HTTPS client; neither is in the
tree today.

| Crate | For |
| --- | --- |
| `p256` | ECDH for payload encryption, ECDSA for VAPID |
| `hkdf` | key derivation (RFC 8291) |
| `aes-gcm` | payload encryption |
| `getrandom` | secure random numbers for keys and salts |
| `reqwest` (rustls, no default features) | HTTPS POST to the push services |

`reqwest` is the heavy one: it brings a TLS stack (`rustls`, certificate
roots). It reuses `hyper` and `tokio`, which are already there through axum.
Alternatives: `ureq` (smaller, but blocking, so it would run on a helper
thread), or the ready-made `web-push` crate (less code of mine, but more and
older dependencies and less control). Base64 is done by hand (30 lines).
`sha2` is already a dependency. Exact versions are checked on crates.io when
I add them; the binary will grow by roughly 2 to 3 MB.

Frontend: no dependencies at all.

## Steps (each: fmt, clippy -D warnings, tests, small commits)

1. Rooms: config, validation, `GET /rooms`.
2. Static file serving with CSP; app shell, manifest, icons, service worker
   (offline shell only).
3. Home view: rooms, cards, live updates, commands with token.
4. History charts.
5. Automations view and command log.
6. `hub-notify`: VAPID keys, RFC 8291 encryption, RFC 8292 header, tests
   against RFC vectors.
7. Subscriptions API, sender with retries and cleanup, notifications table,
   fake push service tests.
8. Dashboard: enable notifications, test button, notification list;
   service worker shows pushes and opens the dashboard on tap.
9. `notify` action in automations.
10. Simulator support, README (incl. `tailscale serve`, iPhone install),
    DECISIONS, end-to-end run.

## How it will be checked

- Rust: unit and integration tests as before, in CI.
- Dashboard: driven in a real browser (Chromium via Playwright) against the
  hub and simulator in this environment: render, live update, commands,
  charts, at phone and desktop size, light and dark; screenshots attached to
  the PR. These browser checks are run by me, not in CI (they would add
  Node to the CI; say if you want that).
- Not verifiable here: delivery through the real Google/Apple push servers,
  installation on your phone, `tailscale serve`. README gets a checklist.

# Phase 4 (Matter): parked

Not planned for now. Your Shelly devices speak Matter over the same Wi-Fi
casita already uses to talk to them directly, with more detail (power,
energy, calibration) and without an extra Node.js server. Matter becomes
worth it with a device that offers no other local interface. Nothing was
built.

# Somfy RTS shades through an ESP32 bridge: plan

**Changed since:** the hub now talks to the bridge directly, over its
WebSocket (port 8080) and HTTP interface (port 8081), and no longer over
MQTT. `[somfy]` takes `host` and `id` instead of `root_topic`. What follows
is the plan as built first; see DECISIONS.md 110 to 113 and the README.

Status: **implemented, not yet tried on a real bridge.** Differences from
the plan as written below:

- A shade is shown once its flip setting is known too, not only name and
  position: the bridge already applies "flip position" to what it
  publishes, so a position read before the setting could be upside down.
- With "flip position" set the bridge publishes and accepts percent open,
  which the hub passes through; without it the hub converts.
- More types are left out than the two named: every type that only toggles
  (firmware types 5, 9, 10, 14, 15, 16).
- A shade deleted on the bridge is removed from the hub (the bridge clears
  its retained topics).
- `somfy.root_topic` must not sit inside `z2m.base_topic`.
- Fixtures are written from the firmware source, not from a capture.

## What this is

Somfy RTS is a one-way 433.42 MHz radio protocol. casita does not get a
radio. A small bridge does the radio work and casita talks to it over the
MQTT broker that is already there:

```
casita  <-- MQTT (Mosquitto) -->  ESP32 + CC1101, ESPSomfy-RTS firmware  ~~ 433.42 MHz ~~>  motors
                                                         ^~~~~~~~~~~ your Somfy remote (heard by the bridge)
```

The bridge runs [ESPSomfy-RTS](https://github.com/rstrouse/ESPSomfy-RTS),
an existing open firmware. It is paired with each motor as one more
remote, so the handheld remote keeps working. This is not ESPHome and
needs no cloud.

## Docs checked

ESPSomfy-RTS README and wiki (hardware guide, integrations page), read
today from its GitHub repository. Relevant facts:

- Up to 32 shades and 16 groups per bridge.
- It publishes below a root topic you choose: `<root>/status`
  (`online` / `offline`, last will), and per shade
  `<root>/shades/<id>/name`, `shadeType`, `position`, `direction`
  (-1 up, 0 stopped, 1 down), `target`, `mypos` and more. Topics are
  published at start and then on change.
- It listens on `<root>/shades/<id>/direction/set` (-1, 0, 1) and
  `<root>/shades/<id>/target/set` (0 to 100). The docs ask for QoS 0 and
  no retain flag on these, otherwise commands are repeated when the bridge
  reconnects.
- Position is 0 = open, 100 = closed, unless "flip position" is set for
  the shade. casita uses 0 = closed, 100 = open (as Shelly does).
- It also hears the handheld remote and updates its position estimate.

## What you need to buy and do (not code)

1. **Hardware, about 15 to 25 EUR:** an ESP32 board with at least 4 MB
   flash (for example an ESP32 DevKit / WROOM), a CC1101 module (the wiki
   recommends the E07-M1101D with SMA antenna), 8 jumper wires, a USB power
   supply. No soldering needed. Check the motor label says RTS; io motors
   will not work.
2. Flash the firmware and join it to your Wi-Fi (wiki: "Installing the
   Firmware").
3. In the bridge's web page: add each shade, pair it with its motor (you
   press the program button on the existing remote once per shade), link
   the existing remote so its presses are tracked, and set the travel
   times so positions are right.
4. In the bridge's MQTT settings: your Pi as broker, a user for it, root
   topic `somfy`.
5. `deploy/setup.sh` gets one more Mosquitto user (`somfy`) for the
   bridge; for an existing setup the README gives the one command to add
   it.

## Limits you should know before buying

- **No feedback from the motor.** RTS is one-way. Position is the
  bridge's estimate from run time. It is right when the travel times are
  set and the bridge hears every remote press; a press it misses, or a
  shade stopped by an obstacle, leaves the estimate wrong until the next
  full open or close.
- **"Available" means the bridge is online**, not that the motor is
  reachable. casita cannot know whether a motor received a command.
- **Radio range** depends on where the bridge sits. Put it centrally.
- I cannot test against real hardware here: the adapter is built against
  the documented topics and a fake bridge. First contact with your bridge
  may need a fix, as with the Shelly devices.

## Design

**New crate `hub-somfy`** (adapter name `somfy`), built like `hub-z2m`:
it gets the subscribe side of the MQTT client and, only when the hub is
not read-only, the publish side.

- Config:

  ```toml
  [somfy]
  enabled = true
  root_topic = "somfy"   # as set in the bridge
  ```

  Requires `[mqtt]`, like `[z2m]`.
- Subscribes to `<root>/status` and `<root>/shades/+/+`.
- One cover entity per shade: `somfy.<bridge>.shade_<id>`, where
  `<bridge>` is the root topic, so a second bridge with another root topic
  would not clash. Name from `<root>/shades/<id>/name`. The entity appears
  once name and position are known. Shade types garage door (1-button) and
  dry contact are skipped with a log line; all others are covers.
- State: `direction` gives opening / closing; when stopped, position 0 is
  closed (after conversion), 100 open, anything else "stopped" with the
  position. Position is converted to casita's scale (100 minus the
  bridge's value); a shade with `flipPosition = true` is passed through
  unconverted.
- Availability: broker connected and `<root>/status` is `online`.
- Commands: open, close, stop and set position, sent as `direction/set`
  (-1, 1, 0) and `target/set`. Stop is only sent while the bridge reports
  movement: on an RTS motor at rest the same radio button moves the shade
  to its favourite position, which nobody expects from "stop". At rest,
  stop is answered with success and sends nothing.
- A command counts as accepted once it is handed to the broker; the tile
  then follows what the bridge reports, as with Zigbee.
- `read_only = true`: the adapter has no publisher, so nothing can be
  sent (same mechanism as Zigbee2MQTT).
- Groups, tilt, favourite ("my") position, sun and wind sensors: not in
  this step. Say if you use any of them.

**One change in `hub-mqtt`:** `publish` always uses QoS 1 today. The
bridge wants QoS 0 for commands, so the publisher trait gets a delivery
parameter (at most once / at least once). Zigbee2MQTT keeps QoS 1.

**Dashboard, automations, rooms:** no change needed; shades are ordinary
cover entities (`{ entity = "somfy.somfy.shade_1", do = "close" }`).

**Simulator:** gets a pretend bridge with two shades so the dashboard can
be tried without hardware.

## New dependencies

None.

## Steps (each: fmt, clippy -D warnings, tests, small commits)

1. `hub-mqtt`: delivery parameter on publish; mock broker records it.
2. `hub-somfy`: topic parsing and state mapping, unit tests with topic
   fixtures written from the docs (labelled as such).
3. Adapter with discovery, availability and commands; integration tests
   against the mock broker (bridge offline, broker restart, read-only,
   stop at rest, flipped shade).
4. Config, wiring in `hub-bin`, Mosquitto user in `deploy/`, simulator.
5. README (hardware list, bridge setup, limits), DECISIONS.

## How it will be checked

- Unit and integration tests in CI, as before.
- Dashboard run in Chromium against the simulator.
- Not verifiable here: the real bridge and motors. After your first run
  I would ask for a `--record` capture of the bridge's topics to replace
  the fixtures written from the docs.

---

# Rain from the internet and a Hama internet radio

Asked for on 2026-12-20: bring the Somfy awning in when it rains, with rain
data from the internet (GeoSphere Austria, rain only), and switch a Hama
DIR3110M internet radio on loud when a smoke detector fires (automation
action plus a dashboard tile).

## Rain

Status: **implemented**, checked against the real service from the
development machine; not yet run on the Pi.

- New crate `hub-weather`, adapter `weather`. No new dependency: `reqwest`
  (already used for Web Push) moves to the workspace.
- Source: `https://dataset.api.hub.geosphere.at/v1/timeseries/forecast/nowcast-v1-15min-1km`,
  parameter `rr`, one point. Docs checked on 2026-12-20: the dataset list,
  the dataset's `/metadata` and real answers. 12 steps of 15 minutes, a new
  run every 15 minutes, limit 240 requests an hour (the hub makes 12).
- Two sensors: `weather.geosphere.rain` (current quarter hour as mm/h) and
  `weather.geosphere.rain_next_hour` (mm). Automations use them like any
  other sensor.
- Unavailable after 30 minutes without an answer; values are never guessed.
- Fixtures are two recorded real answers (a dry and a rainy city centre).

## Radio

Status: **implemented**, checked against a pretend radio only; not yet
tried on the DIR3110M.

- The DIR3110M is controlled by the UNDOK app, that is the Frontier
  Silicon "FSAPI": plain HTTP on the radio, a PIN (default 1234), small XML
  answers. Unofficial documentation only
  (<https://github.com/flammy/fsapi/blob/master/FSAPI.md>, read 2026-12-20).
- New crate `hub-radio`, adapter `radio`, no new dependency: one switch per
  radio (power), asked every 10 seconds; a new command `play` with
  optional `preset` and `volume` for automations and the API.
- Every write takes the command gate's token, so `read_only` holds; a
  read-only hub only asks the radio whether it is on.
- Left out: choosing the source (internet radio, DAB, ...), showing the
  station, a volume control in the dashboard.
- To check on the real radio: that it answers in standby, that `play`
  from standby gets the volume and the station through while it wakes up,
  and how many volume steps it reports.

## Camera

Status: **implemented**, checked against a pretend camera only; not yet
tried on the Dahua P5D-5F-PV, whose local interface is unconfirmed.

- Goal: a notification with a picture when the camera sees a person,
  instead of the DMSS app's.
- Source: Dahua's HTTP interface as the Home Assistant Dahua integration
  uses it (<https://github.com/rroller/dahua>, read 2026-12-20); Dahua's
  own documentation was not reachable. Event stream
  `/cgi-bin/eventManager.cgi?action=attach&codes=[All]&heartbeat=5`,
  picture `/cgi-bin/snapshot.cgi?channel=N`, HTTP digest login.
- New crate `hub-camera`, adapter `camera`, no new dependency. Two binary
  sensors per camera (`person`, `motion`); a person raises "Person
  erkannt" with a still picture, at most once a minute per camera.
- Notifications can carry a JPEG: stored in SQLite (newest 50), served at
  `/pictures/<id>`, shown in the dashboard list and, on Android, inside
  the push notification.
- Only `GET` requests go to the camera, so it runs in read-only mode.
- Left out: live video, recordings, the camera's siren and light, other
  event kinds (vehicles, animals, parcels), more than one password.
- To check at home: that the camera has a local web page at all, which
  event code it sends for a person (`--record`), which channel number the
  right lens has, and that the picture shows in the notification on the
  phone.

### Cameras that only speak the app protocol

Status: **implemented**. Login, event subscription and keep-alive tried
on the real P5D-5F-PV (firmware 2.860, 2026-12-20), the picture too
and a person event (2026-12-23, both lenses' pictures). The whole way from
a person to the notification on the phone not yet.

- Found at home: the P5D-5F-PV has no web interface (80 closed, no ONVIF);
  only 37777 (app protocol) and 554 (video) are open, and DMSS has no
  switch for it.
- `protocol = "app"` speaks the app protocol on 37777 in either framing:
  DVRIP (binary login `a0 01` / `a0 05`, then JSON behind `f6` headers),
  tried first, or DHIP. The P5D-5F-PV ignores DHIP entirely and answers
  DVRIP. DHIP: login in two rounds (MD5 of
  user, realm, password and the camera's random number), then
  `eventManager.attach`, `global.keepAlive` every 5 seconds, events as
  `client.notifyEventStream`. Sources: `vto.py` of the Home Assistant
  Dahua integration and DahuaConsole, read 2026-12-20.
- `casita --check-camera [user@]host` logs in and prints the events for a
  minute, to try on the real camera before configuring anything.
- The check also watches the video: both main streams at once for a minute,
  then the sub streams. It decides whether the next step can be built.
- Seen on the real camera: model `DH-P5D-5F-PV`, plain
  `eventManager.attach` with `codes: ["All"]` accepted, keep-alive
  answered; its product definition lists `SmartMotionHuman`,
  `SmartMotionVehicle`, `SmartMotionAnimal` and `VideoMotion`. Its JSON
  headers carry `78` in the fourth byte, where DahuaConsole writes `00`.
- Tried for a still over the app protocol and given up:
  `snapManager.snapshot` answers `true` but sends nothing back;
  `snapManager.attachFileProc` answers "internal error" to every parameter
  set tried (the documented HTTP form `Flags`/`Events`/`channel`).
- For a person walking past it sends `SmartMotionHuman`, `Start` and, 37
  seconds later, `Stop`; `VideoMotion` came 5 seconds after the person.
- Port 554 wants TLS (setting `MediaEncrypt.RTSPOverTls`, on) and resets
  every plain connection. Inside TLS it answers only `rtsp://` addresses
  and ignores `rtsps://`, which is what `ffmpeg` asks for over TLS. Hence
  the relay in `relay.rs`. TLS 1.2 only, certificate signed by itself.
- Picture: one frame from the RTSP main stream
  (`/cam/realmonitor?channel=N&subtype=0`, port 554), taken by running
  `ffmpeg` once per detected person. The Docker image carries a static
  `ffmpeg` copied from `mwader/static-ffmpeg`. Checked with the real
  `ffmpeg` against a real RTSP server with a password; the image itself
  could not be built here.

### In place of DMSS: live view and recordings

Status: **step 1 done at night** (2026-12-23), the run by day is still to
come. Both main streams: H.265, 2880x1620, 15 pictures/s, 0.5 and 0.8
Mbit/s, a key frame every 2 seconds, no sound; sub streams H.264, 640x360.
Two runs were steady, for 1 and 5 minutes (longest pause 0.3 s). The run
before them, while the same
computer was compiling, had both main streams pause for 10 seconds at once
and one sub stream not start; the cause is not known, so step 2 has to
cope with such a pause.
Goal: Casita replaces the DMSS app, so that the camera can be cut off from
the internet (first in the router, later in a VLAN of its own).

Status of step 2: **implemented** (2026-12-23) and run on the real camera for
45 seconds: both lenses, a piece every half second, 11 seconds kept in 0.8
and 1.2 MB, a picture in 0.4 seconds; about 1 % of a desktop's processor per
lens. Not yet tried: on the Pi, over days, and through a real break.

Status of step 3: **implemented** (2026-12-24), tried with the real camera.
Firefox 149 on Linux plays both large pictures, Chrome 159 there has no H.265
and gets the small ones; both 1 to 2.5 seconds behind. Not yet tried: Safari
and iPhones, Android, over Tailscale, and hours of watching.

Status of step 4: **implemented** (2026-12-24), not yet tried with the real
camera. Tried with a pretend camera, the real `ffmpeg` and H.265 of the real
camera's size: both lenses, from 10 to 12 seconds before until 10 seconds
after, and a recording cut short by killing the hub was finished at the next
start. Not yet tried: on the Pi, and playing H.265 in a browser that can.

1. Check the video at home with `casita --check-camera`, by day and at
   night. Everything below depends on port 554 holding up. If it does not,
   stop here and decide anew; video over port 37777 would be the next idea.
2. One `ffmpeg` per lens copies the stream (no re-encoding) into MP4 pieces;
   the hub keeps the last 10 seconds in memory. Pictures for notifications
   are cut from there.
3. Live view: a WebSocket behind the API token and a "Kameras" tab. H.265
   as the camera sends it, or its small H.264 stream for browsers without.
4. Recordings: a clip from 10 seconds before a person appears until 10
   seconds after, at most 2 minutes per file; kept 14 days or 10 GB.
5. README: how to take the camera off the internet, and the rules for a
   smart home VLAN.

Left out: pan and tilt, light, siren, talking, playback from the camera's
SD card.
