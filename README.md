# casita

A small, single-binary home automation hub in Rust. It mirrors Shelly
(Gen2 and later) and Zigbee2MQTT devices into one state store, keeps a history
in SQLite and exposes an HTTP + WebSocket API.

**Status: Phase 1 in progress.** See [PLAN.md](PLAN.md) for the steps and
[DECISIONS.md](DECISIONS.md) for why things are the way they are. Working so
far: Zigbee2MQTT and Shelly mirroring, SQLite history and the HTTP/WebSocket
API. Still to come: the Docker setup.

## Build and run

```sh
cargo build --release
cp casita.example.toml casita.toml   # then edit
./target/release/casita --config casita.toml
```

The config path can also come from `CASITA_CONFIG`; the default is
`./casita.toml`. Stop with Ctrl-C or SIGTERM.

## Configuration

Everything is in one TOML file; [casita.example.toml](casita.example.toml)
lists every option. Unknown keys are rejected so typos fail at startup.

Secrets are read from the environment, never from the file:

| Variable | Used for |
| --- | --- |
| `CASITA_MQTT_PASSWORD` | Password for `mqtt.username` |
| `CASITA_SHELLY_PASSWORD` | Password of the Shelly devices (user is always `admin`) |

`read_only = true` (the default, also when the key is missing) makes it
impossible to send a command to any device.

## Zigbee2MQTT

The hub subscribes to `<base_topic>/#` and never publishes. Devices are
discovered from `bridge/devices`; a device's readable properties become
entities such as `z2m.0x00124b002f8a11d2.humidity`.

Turn on Zigbee2MQTT's availability feature (`availability: {enabled: true}`
in its `configuration.yaml`) so the hub learns when a single device drops off.
Without it, devices count as reachable whenever the bridge is online.

## Shelly

Gen2, Gen3 and Gen4 devices are found via mDNS (`_shelly._tcp`) and followed
over their WebSocket RPC endpoint (`ws://<ip>/rpc`). Nothing has to be
configured on the devices. Entities look like
`shelly.shelly1minig4-aabbccddeeff.switch_0`.

- mDNS needs the hub on the same network segment as the devices; in Docker
  that means host networking. If discovery cannot work, list devices under
  `[[shelly.device]]` instead (both can be combined).
- If the devices have a password, set `CASITA_SHELLY_PASSWORD`.
- The hub only ever calls `Shelly.GetDeviceInfo`, `Shelly.GetConfig` and
  `Shelly.GetStatus`.

Not supported yet: Gen1 devices and battery devices that sleep.

## API

Read-only; every route is a `GET`. Default address `0.0.0.0:8080`.

| Route | Returns |
| --- | --- |
| `/health` | status, version, `read_only`, entity counts |
| `/entities` | all entities, sorted by id |
| `/entities/{id}` | one entity |
| `/entities/{id}/history?from=&to=&limit=` | state changes, oldest first |
| `/ws` | WebSocket: a snapshot, then every change |

An entity:

```json
{
  "id": "z2m.0x00124b002f8a11d2.humidity",
  "kind": "sensor",
  "name": "bathroom Humidity",
  "device": {"name": "bathroom", "manufacturer": "SONOFF", "model": "SNZB-02D"},
  "class": "humidity",
  "unit": "%",
  "state": {"kind": "sensor", "value": 56.3},
  "available": true,
  "last_changed": 1797667982415,
  "last_seen": 1797667990120
}
```

Timestamps are Unix milliseconds. `from` and `to` are inclusive; `limit`
defaults to 1000 (max 10000) and keeps the newest points.

WebSocket messages:

```json
{"type": "snapshot", "entities": [ ... ]}
{"type": "changed", "change": "state", "entity": { ... }}
{"type": "removed", "id": "z2m.0x00124b002f8a11d2.humidity"}
```

`change` is one of `added`, `info`, `state`, `availability`.

The API has no authentication. Keep it on your LAN or behind Tailscale.

## History

State and availability changes go to a SQLite file (`history.path`) in WAL
mode. Rows older than `history.retention_days` are deleted hourly. After a
restart, entities come back with their last known value, marked unavailable
until their device is heard from again.

## Try it without devices

```sh
cargo run -p hub-bin --example simulator   # prints a config, keep it running
cargo run -p hub-bin -- --config sim.toml  # with the printed config saved as sim.toml
curl localhost:8080/entities
```

The simulator is an MQTT broker with a pretend Zigbee2MQTT bridge plus one
fake Shelly Plus 1PM; values change every two seconds.

## Recording real payloads

```sh
casita --config casita.toml --record ./recorded
```

appends every raw inbound device message to `./recorded/<adapter>.jsonl`.
These captures are what the test fixtures should be built from.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
