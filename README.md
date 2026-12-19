# casita

A small, single-binary home automation hub in Rust. It mirrors Shelly
(Gen2 and later) and Zigbee2MQTT devices into one state store, keeps a history
in SQLite and exposes an HTTP + WebSocket API.

**Status: Phase 1 in progress.** See [PLAN.md](PLAN.md) for the steps and
[DECISIONS.md](DECISIONS.md) for why things are the way they are. So far the
binary loads its config, sets up logging and shuts down cleanly; adapters,
history and the API follow.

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

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
