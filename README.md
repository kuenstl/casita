# casita

A small, single-binary home automation hub in Rust. It mirrors Shelly
(Gen2 and later) and Zigbee2MQTT devices into one state store, keeps a history
in SQLite and exposes an HTTP + WebSocket API.

**Status: Phase 2 (commands and automations) implemented, not yet tried on
real devices.** The hub discovers Zigbee2MQTT and Shelly devices, mirrors
their state, keeps history, serves an API, can switch Shelly relays, move
Shelly covers and command Zigbee devices, and runs automations from the
config file. With `read_only = true` (the default) it sends nothing at all.
See [PLAN.md](PLAN.md) for the plan and [DECISIONS.md](DECISIONS.md) for why
things are the way they are.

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
| `CASITA_API_TOKEN` | Bearer token for commands sent through the API; required when `read_only = false`, at least 16 characters |

`read_only = true` (the default, also when the key is missing) makes it
impossible to send a command to any device.

## Docker

`compose.yaml` runs casita, Mosquitto and Zigbee2MQTT on one host, for
example the Raspberry Pi that also runs Home Assistant.

```sh
./deploy/setup.sh            # generates passwords, .env and config files
ls /dev/serial/by-id/        # find the Zigbee dongle, put it in .env as ZIGBEE_DEVICE
$EDITOR deploy/zigbee2mqtt/data/configuration.yaml   # serial.adapter: zstack (ZBDongle-P) or ember (ZBDongle-E)
docker compose up -d --build
curl localhost:8080/health
```

| Service | Where | Notes |
| --- | --- | --- |
| casita | `http://<host>:8080` | host networking, for mDNS |
| Zigbee2MQTT frontend | `http://<host>:8081` | pair devices here |
| Mosquitto | `<host>:1883` | users `casita`, `zigbee2mqtt`, `homeassistant` |

Building the image on a Pi takes a while the first time. casita's database
is in the `casita-data` volume; its config is `deploy/casita.toml`.

### Moving Zigbee from ZHA to Zigbee2MQTT

A Zigbee dongle can only be used by one program. To run casita next to Home
Assistant, the dongle has to move from ZHA to Zigbee2MQTT, and Home Assistant
then reads the same devices over MQTT:

1. In Home Assistant, remove the ZHA integration (this frees the dongle).
2. Run the steps above. Zigbee2MQTT creates a new Zigbee network.
3. Open the Zigbee2MQTT frontend, enable "Permit join" and pair each device
   again (for the Sonoff sensors: hold the button for about 5 seconds until
   the LED blinks).
4. In Home Assistant, add the MQTT integration with broker `127.0.0.1`,
   port 1883, user `homeassistant` and `HA_MQTT_PASSWORD` from `.env`. The
   devices appear on their own. Entity ids will differ from the ZHA ones, so
   dashboards and automations that used them need updating.

## Zigbee2MQTT

The hub subscribes to `<base_topic>/#`. It publishes only commands, to
`<base_topic>/<device>/set`, and only when `read_only = false`. Devices are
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
- If the devices have a password, set `CASITA_SHELLY_PASSWORD`. A device
  that refuses the password is retried only every 10 minutes, because newer
  firmware throttles all clients after repeated failed logins. Restart the
  hub after fixing the password.
- While read-only the hub only ever calls `Shelly.GetDeviceInfo`,
  `Shelly.GetConfig` and `Shelly.GetStatus`. Commands add `Switch.Set`,
  `Switch.Toggle`, `Cover.Open`, `Cover.Close`, `Cover.Stop` and
  `Cover.GoToPosition`; nothing else can be sent.
- A cover takes `set_position` once the device reports it as calibrated
  (`pos_control`); calibrating while the hub runs is picked up without a
  restart. Positions are percent open, as the device reports them
  (`current_pos`: 0 closed, 100 open).
- Shelly lights are mirrored but cannot be commanded yet.

Not supported yet: Gen1 devices and battery devices that sleep.

## API

Default address `0.0.0.0:8080`.

| Route | Returns |
| --- | --- |
| `GET /health` | status, version, `read_only`, entity and automation counts |
| `GET /entities` | all entities, sorted by id |
| `GET /entities/{id}` | one entity |
| `GET /entities/{id}/history?from=&to=&limit=` | state changes, oldest first |
| `GET /commands?limit=` | audit log of command attempts, newest first |
| `GET /automations` | each automation, how often and when it last fired |
| `GET /ws` | WebSocket: a snapshot, then every change |
| `POST /entities/{id}/command` | sends a command; needs the bearer token |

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

Reading needs no authentication. Keep the API on your LAN or behind
Tailscale.

## Commands

An entity that can be controlled lists what it accepts in `commands`:

| Entity | Commands |
| --- | --- |
| Shelly switch | `turn_on`, `turn_off`, `toggle` |
| Shelly cover | `open`, `close`, `stop`, and `set_position` once calibrated |
| Zigbee switch or light | `turn_on`, `turn_off`, `toggle` |
| Zigbee cover | `open`, `close`, `stop`, `set_position`, as far as the device allows |

```sh
curl -X POST http://pi:8080/entities/shelly.shelly1pmg4-aabbccddeeff.switch_0/command \
  -H "Authorization: Bearer $CASITA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action": "turn_on"}'
# a cover: -d '{"action": "set_position", "position": 40}'   (0 closed, 100 open)
```

| Status | `code` | Meaning |
| --- | --- | --- |
| 200 | | the device accepted the command |
| 401 | | missing or wrong token |
| 403 | `read_only` | the hub is read-only |
| 404 | `unknown_entity` | no such entity |
| 409 | `unavailable` | the device is not reachable right now |
| 422 | `unsupported`, `invalid` | the entity has no such command, or the body is wrong |
| 502 | `rejected` | the device refused (its message is in `error`) |
| 503 | `no_adapter` | the adapter for this entity is not running |
| 504 | `timeout` | no answer within 5 seconds |

"Accepted" is not "done": the entity's state changes only when the device
reports its new state, exactly as when someone uses the wall switch. For
Zigbee, accepted means the message was handed to the broker.

Every attempt, whether sent, refused or a dry run, is logged and kept in the
`commands` table (`GET /commands`) for as long as the history.

## Automations

Rules live in `casita.toml` and are read at startup. A mistake in a rule
stops the hub from starting and names the rule.

```toml
timezone = "Europe/Vienna"   # default: the system's time zone

[[automation]]
name = "Bathroom fan on"
trigger = { entity = "z2m.0x00124b00aabbccdd.humidity", above = 70, hysteresis = 5, for = "5m" }
action = [{ entity = "shelly.shelly1pmg4-aabbccddeeff.switch_0", do = "turn_on" }]

[[automation]]
name = "Bathroom fan off"
trigger = { entity = "z2m.0x00124b00aabbccdd.humidity", below = 60, hysteresis = 5 }
action = [{ entity = "shelly.shelly1pmg4-aabbccddeeff.switch_0", do = "turn_off" }]

[[automation]]
name = "Blinds down in the evening"
trigger = { at = "21:30", days = ["mon", "tue", "wed", "thu", "fri"] }
condition = [
  { entity = "shelly.shelly2pmg4-aabbccddeeff.cover_0", state = "open" },
]
action = [
  { entity = "shelly.shelly2pmg4-aabbccddeeff.cover_0", do = "set_position", position = 20 },
  { entity = "shelly.shelly1pmg4-aabbccddeeff.switch_0", do = "turn_off", delay = "30s" },
]
```

**Trigger**, exactly one per rule:

- State: `entity` plus at least one of `to` (`"on"`, `"off"`, a cover state
  `"open"`, `"closed"`, `"opening"`, `"closing"`, `"stopped"`, or a sensor's
  text), `above`, `below`. Optional `from` (only when coming from that
  state), `for` (must hold that long: `"30s"`, `"5m"`, `"2h"`) and
  `hysteresis`.
  It fires when the test *starts* to hold, not on every report.
  - `hysteresis = 5` with `above = 70`: once above 70, the value counts as
    above until it falls to 65 or lower, so a reading wobbling around the
    limit fires once instead of again and again. With `below` it works the
    other way round.
  - At startup, a threshold (`above` / `below`, without `from`) that is
    already passed counts: if it is humid when the hub starts, the fan rule
    fires (after its `for`). A plain state such as `to = "on"` that is
    already there at startup does not fire; the hub did not see it happen.
  - If the entity becomes unavailable during `for`, the wait starts over
    when it is back.
- Time: `at = "HH:MM"` local time, optional `days`. A time missed because
  the hub was down or asleep is not made up for. On the night the clocks go
  forward a skipped time runs an hour later; on the night they go back a
  repeated time runs once.

**Condition** (optional list, all must hold when the trigger fires):
`{ entity, state / above / below }` or a time window
`{ after, before, days }`, which may span midnight.

**Action**: `entity`, `do` (a command from the table above), `position` for
`set_position`, optional `delay` before this step. Steps run in order; a
failed step is logged and the rest still run. Pending delays do not survive
a restart.

Safety:

- **Dry run.** While `read_only = true`, automations are evaluated and
  logged (`dry run: would send ...`, also in `GET /commands`), but nothing
  is sent. Use this to check rules next to Home Assistant.
- **Loop guard.** A rule that fires more than 20 times in a minute is
  switched off until restart and says so in the log and in
  `GET /automations`.
- For an on/off pair, give each rule a `hysteresis` or use two different
  limits (on above 70, off below 60), so they do not chase each other.

## Going live

1. Run with `read_only = true` and watch the dry-run lines for a few days.
2. Remove the same automations from Home Assistant; a rule should live in
   one hub only.
3. Set `CASITA_API_TOKEN` (the Docker setup script generates one) and
   `read_only = false`, then restart. The hub refuses to start writable
   without a token.
4. Try one command with `curl` and check `GET /commands`.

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
fake Shelly Plus 1PM. Humidity rises and falls, and the printed config has
two automations that switch the Shelly with it. The simulator prints every
command it receives (`COMMAND ...`); with `read_only = true` there are none.
To see real commands, set `read_only = false` and start the hub with
`CASITA_API_TOKEN=some-long-token-here`.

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

The same three checks run in GitHub Actions on every pull request and on
`main` (`.github/workflows/ci.yml`).
