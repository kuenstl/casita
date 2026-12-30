# Zigbee2MQTT fixtures

These payloads are **hand-written from the Zigbee2MQTT 2.x documentation**
(`bridge/devices` format, exposes format, and the device pages for the Sonoff
SNZB-02D and SNZB-02P). They are not captures from a real network yet.

`more_devices.json` holds a thermostat, a lock and a fan, written after what
zigbee-herdsman-converters exposes for them (`src/lib/exposes.ts`, read
2026-12-30). None of them is in the house, so none has been tried.

To replace them with real ones, run the hub with `--record <dir>` for a while
and copy the payloads from `<dir>/z2m.jsonl`.
