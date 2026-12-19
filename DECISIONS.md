# Decisions

Short notes on design choices, newest last.

1. **Workspace layout.** `hub-core` (config, entities, state, bus),
   `hub-mqtt` (MQTT wrapper), `hub-z2m`, `hub-shelly`, `hub-api`, `hub-bin`.
   `hub-mqtt` is separate so rumqttc stays out of core and can be shared by
   the Zigbee2MQTT adapter now and Gen1 Shelly later. Crates are added when
   their step starts, not up front.
2. **`read_only` defaults to true.** A missing or misspelled key can never
   make the hub able to control devices; misspellings fail anyway because
   unknown config keys are rejected.
3. **Secrets only from environment variables.** The config structs skip the
   password fields during parsing, so a password in the TOML file is an error
   rather than silently accepted. Secrets are wrapped in a type whose debug
   output is redacted.
4. **One Shelly password for all devices.** Shelly's RPC user is always
   `admin`; a per-device password can be added later if needed.
5. **No CLI or env-filter crates.** Three flags are parsed by hand, and the
   log level is a single config value. Saves clap and regex in the binary.
6. **Shutdown is a `watch<bool>`.** Every task gets a cloneable `Shutdown`;
   dropping the trigger also counts as shutdown, so tasks cannot outlive main.
7. **Exit codes.** 2 for usage or config errors, 1 for runtime failure, 0 for
   a clean stop, so a container restart policy can tell them apart.
8. **Entity ids are `<adapter>.<device>.<key>` from hardware ids.** Names
   can change freely without orphaning history.
9. **State is a typed enum per kind; units and class live in entity info.**
   Brightness and cover position are always percent; adapters convert.
10. **Timestamps are Unix milliseconds (`i64`).** Trivial for SQLite and for
    JavaScript, and it avoids a date/time dependency until schedules need one.
11. **One event shape: the whole entity after the change, plus why.** WebSocket
    clients and the history writer need no merge logic. Reports that change
    nothing only refresh `last_seen` and produce no event and no history row.
12. **Events are sent under the store's write lock.** Subscribers see changes
    in the order they were applied, and snapshot + subscribe has no gap.
13. **`read_only` is enforced by a type.** Write paths need a `WriteToken`
    that only `CommandGate::authorize` can create, and it refuses when
    read-only. Phase 1 contains no code that asks for one.
