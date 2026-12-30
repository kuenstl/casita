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
14. **rumqttc `~0.25.1` without TLS features.** The broker is on the same
    host or LAN; leaving TLS out removes rustls from the binary. Add the
    feature back if the broker ever moves off-box.
15. **MQTT traits are synchronous and split in two.** `MqttSubscriber` is all
    an adapter gets; `MqttPublisher::publish` needs a `WriteToken`. Sync
    methods avoid an async-trait dependency.
16. **Clean MQTT sessions, QoS 0 subscriptions.** After every reconnect the
    client resubscribes and the broker replays retained messages, which is the
    resync mechanism. Subscriptions receive `Connected`/`Disconnected` so
    adapters can mark things unavailable.
17. **Own liveness watchdog on top of rumqttc's keepalive.** If no packet
    arrives for 1.5x keepalive the socket is dropped and reconnected. Reconnect
    uses 1 s to 60 s exponential backoff with jitter, reset only after a
    connection has lasted 10 s, so a flapping broker is not hammered.
18. **Test broker built on rumqttc's packet codec.** About 250 lines behind a
    `test-util` feature instead of a broker dependency; it can be stopped,
    restarted on the same port and made to go silent.
19. **Zigbee2MQTT entities come from `definition.exposes`.** Readable,
    non-config properties become entities; writable numbers/enums are treated
    as device settings and skipped. Climate, lock and fan are not mirrored yet.
20. **Zigbee availability = broker up, bridge online, device not reported
    offline, and a value is known.** Without Zigbee2MQTT's availability
    feature a device counts as reachable while the bridge is. Values are kept
    while unavailable.
21. **`--record <dir>` captures raw inbound messages** as JSON lines so real
    payloads can replace the hand-written fixtures.
22. **Shelly protocol reference: the official Gen2+ API docs**, with
    aioshelly (the library Home Assistant uses) as a second opinion where the
    docs are silent. The adapter was first written from aioshelly alone
    because the docs host was unreachable, then checked against the docs.
    Tests use aioshelly's real device payloads (Gen2, Gen3, Gen4).
23. **The Shelly client can only send three methods**, all `Shelly.Get*`,
    listed in one enum. Tests assert the fake device never sees anything else.
24. **One task per Shelly device, reconnecting forever.** WebSocket ping
    every 15 s; 40 s without any inbound frame means the device is gone.
    Entities become unavailable on disconnect and get a full status on
    reconnect, so missed notifications cannot leave stale state behind.
25. **Status is kept as the device's JSON and deltas are merged into it.**
    Entities are derived from it, and only for values the device actually
    reports (a 1 Mini has no power sensor; a button-mode input has no state).
26. **`config_changed` triggers a re-sync on the same connection**, so
    renaming a channel in the Shelly app shows up without a blip.
27. **mDNS names key the device tasks; a new announcement updates the
    address.** A device that is both configured and discovered is connected
    once: sessions claim the device id after `GetDeviceInfo`.
28. **Digest auth uses no RNG crate.** The client nonce only needs to be
    unique, so it comes from the standard library's randomly seeded hasher.
29. **Deferred: Gen1 over MQTT and the inbound WebSocket for sleeping
    devices.** None are in the house today. Status mapping is independent of
    the transport, so an inbound endpoint can reuse it.
30. **History lives in its own crate (`hub-history`).** Keeps sqlx out of
    core and the adapters. Queries are built at runtime; no compile-time
    database is needed to build the project.
31. **Two tables.** `history` has one row per change of state or
    availability, keyed by `(entity_id, ts)`. `entities` holds the latest
    info and state per entity, so the hub can show last known values after a
    restart even when retention has emptied the history.
32. **Restored entities are unavailable until their adapter confirms them.**
    The dashboard can show a last value without claiming it is current.
33. **History is written in batches at most 1 s late**, WAL with
    `synchronous = NORMAL`. A power cut can lose the last second, never the
    file. Retention is purged at start and hourly. The writer stops after the
    adapters, so the shutdown itself is recorded.
34. **API is GET-only by construction.** There is no route that takes a
    body. `/ws` sends a snapshot, then whole entities as they change; a client
    that falls behind gets a new snapshot instead of a gap. Client messages
    are ignored.
35. **No tower-http.** Request tracing was not worth a dependency yet.
36. **A simulator example instead of mocks in the binary.**
    `cargo run -p hub-bin --example simulator` runs the test broker and a fake
    Shelly so the whole hub can be tried without hardware.
37. (No longer: 169.) **Runtime image is distroless (glibc only), running as non-root.** The
    binary links SQLite statically, so nothing else is needed. Because there
    is no shell or curl in the image, the binary has a `--healthcheck` mode
    for Docker's health check.
38. (No longer: 169.) **casita uses host networking in compose; Mosquitto and Zigbee2MQTT do
    not.** mDNS discovery needs the host's network. The broker is published
    on port 1883 so casita and Home Assistant reach it on localhost.
39. (Now `install.sh`: 169.) **Broker requires passwords from day one.** `deploy/setup.sh` generates
    them into `.env` and Mosquitto's password file; neither is in git.
    Zigbee2MQTT gets its credentials through `ZIGBEE2MQTT_CONFIG_*`
    variables, so its config file holds no secret.
40. **Zigbee2MQTT's config is seeded from an example, not mounted from git.**
    It writes its network key and device list back into that file.
41. **Digest auth follows the documented format per firmware generation.**
    A challenge without `nc` means firmware 2.0.0+: the nonce is an opaque
    string, `nc` is sent as eight hex digits (`"00000001"`, counted up per
    request, and hashed in that form) and `cnonce` is a number. A challenge
    with `nc` means older firmware: the numeric nonce and the count are sent
    back as plain numbers, the form aioshelly uses in the field. The docs
    describe a `"00000001"` string there too but their own legacy example
    omits `nc`, so the proven form was kept. Not yet tried on a real device.
42. **A `stale` challenge is answered again, a refused password is not.**
    Nonces expire after an hour or 30,000 uses; the device then says
    `stale` and the session continues with the new nonce. After a refused
    or missing password, or a 429, the device is retried only every 10
    minutes: firmware 2.0.0+ counts failed logins and slows down all
    clients, Home Assistant included, once there are too many.
43. **A status value that disappears makes its entity unavailable.** Devices
    announce a vanished key with `null` in `NotifyStatus`; keeping the last
    reading as if it were current would be wrong.
44. **CI uses only GitHub's own actions.** The runner's preinstalled rustup
    installs the toolchain; no third-party action has access to the repo.
45. **Commands go through one router.** `CommandRouter` checks the entity
    (known, available, accepts the action), then asks the gate, then hands
    command and `WriteToken` to the adapter. Read-only fails at the gate,
    before any adapter code runs. In addition a read-only hub never gives
    the adapters a command channel at all.
46. **No optimistic state.** A command's success means "the device accepted
    it". The store changes only when the device reports the new state, so
    the hub can never show something that did not happen.
47. **Shelly write calls cannot be built without a token.** `rpc::Call` has
    private fields; reads come from the `Method` enum, writes only from
    `Call::write(&WriteToken, ...)`. The fixed list is `Switch.Set`,
    `Switch.Toggle`, `Cover.Open/Close/Stop/GoToPosition`.
48. **Zigbee commands follow the expose's `access` bit**, and "accepted"
    means handed to the broker (QoS 1), because Zigbee2MQTT gives no
    per-command answer on the set topic. Untested on real actuators: the
    house has only sensors so far.
49. **Commands need a bearer token, reads do not** (`CASITA_API_TOKEN`, at
    least 16 characters, compared in constant time). A hub with
    `read_only = false` and no token refuses to start.
50. **Every command attempt is audited**: log line plus a row in the
    `commands` table, including refusals and dry runs. One exception: a
    request rejected for its token never reaches the router and is not
    recorded.
51. **Automations are plain tables in `casita.toml`**, parsed by
    `hub-automation`; `hub-core` only carries them through. Mistakes stop
    the start and name the rule. Entities not seen yet only warn. An action
    is checked against the entity's kind, not its current command list,
    because entities restored from history have no command list until
    their adapter is back.
52. **State triggers fire on the edge.** At startup a threshold that is
    already passed counts as a fresh edge (a humid bathroom should get its
    fan), while a plain state such as "on" does not: the hub did not see it
    happen, and repeating its actions on every restart would surprise.
    `for` starts over after the entity was unavailable. Optional
    `hysteresis` keeps a value wobbling around the limit from firing again.
53. **Time triggers use the wall clock in a named zone (`jiff`).** The
    engine wakes at least every 30 s to notice clock changes; an occurrence
    found more than 5 minutes late is skipped. Skipped local times run an
    hour later, repeated ones once.
54. **Dry run while read-only.** The engine does everything except send,
    and records `dry_run` in the audit log, so rules can be checked next to
    Home Assistant.
55. **Loop guard: more than 20 firings a minute disables a rule** until
    restart. A feedback loop between two rules would otherwise wear out a
    relay.
56. (They are now: 173.) **Shelly lights and light brightness are not commandable yet**; they
    were not asked for in Phase 2. The action type has room for them.
57. **The dashboard is plain HTML, CSS and JavaScript inside the binary**
    (`include_bytes!`), no build step, no framework, no external file. It
    is served with a content security policy that allows only its own
    origin and no inline code, and builds the page with DOM calls and
    `textContent`, so a device name can never become markup.
58. **The dashboard shows reported state only.** A tap sends the command
    and the tile says "Waiting for the device" until the device's report
    arrives over the WebSocket (same rule as decision 46).
59. **Rooms are layout only**, defined in `casita.toml`, resolved on the
    hub (`GET /rooms`). Naming an entity wins over naming its device.
    Hidden entities are a `[dashboard]` setting. Entities stay addressable
    by id everywhere else.
60. **The API token lives in the browser's local storage.** Simple, and the
    strict content security policy is the protection against it being
    read by injected script. Reading stays open as before.
61. **Web Push is implemented in `hub-notify` on RustCrypto primitives**
    (`p256`, `hkdf`, `aes-gcm`, `sha2`) instead of the `web-push` crate:
    about 300 lines, checked against the example in RFC 8291 and by a fake
    push service that verifies the VAPID token and decrypts the message.
62. **The VAPID private key comes from `CASITA_VAPID_PRIVATE_KEY`**, like
    every other secret (user decision). It must never change; without it
    push is off and notifications only show in the dashboard.
63. **`reqwest` with rustls for the HTTPS requests to the push services.**
    It is the largest dependency of the project. Its `rustls` feature
    brings `aws-lc-rs` (C code, longer first build) and uses the system's
    root certificates, which the distroless base image contains.
64. **The hub sends push requests only to known push service hosts**, over
    HTTPS, without following redirects. Checked when a subscription is
    stored and again before every send. Otherwise the token would let
    someone make the hub send requests to any address in the home network.
    At most 50 subscriptions are kept.
65. **Push endpoints are never logged**, only the push service's host: the
    endpoint URL is what allows sending to a device.
66. **Notifications are independent of `read_only`.** They touch no device.
    Subscribing and the test button need the API token, so a read-only hub
    needs `CASITA_API_TOKEN` for push; it stays read-only.
67. **One task stores and sends notifications.** Stored first, then sent
    without blocking the next one. Sends still in flight at shutdown are
    dropped; the notification is in the database either way.
68. (Now in CI: 175.) **Dashboard checks in a browser are run by hand** (Playwright against
    the simulator), not in CI, to keep CI free of Node.
69. **Matter is parked.** The Shelly devices here already speak a local
    WebSocket API with more detail than Matter gives, and nothing else in
    the house needs Matter. The plan stays in PLAN.md.
70. **Somfy RTS goes through an ESPSomfy-RTS bridge**, not a radio on the
    Pi: no RTS code, rolling codes or radio driver in the hub. First over
    MQTT, since then directly (110).
71. **MQTT publishes choose their delivery.** Zigbee2MQTT commands stay at
    least once. At most once was added for Somfy commands, which no longer
    go over MQTT (110).
72. **`stop` on a resting Somfy shade is answered with success and sends
    nothing.** The bridge's stop is the remote's "My" button, which would
    send the shade to its favourite position. The cost: if the bridge
    missed that a shade is moving, the hub's stop does nothing.
73. **A Somfy shade is shown only when name, type, flip setting and
    position are all known.** A position without the flip setting could be
    recorded upside down and fire automations. The bridge's list and events
    always carry all of them; a report that lacks one is dropped.
74. **Somfy entity ids use the configured id and the bridge's shade id**
    (`somfy.<id>.shade_<number>`): stable across renames. All shades of one
    bridge share the device part, so rooms list shades one by one.
75. **Toggle-only Somfy types and groups are not shown.** A cover needs up
    and down; a group has no position of its own.
76. **Somfy availability is the WebSocket connection to the bridge**, kept
    honest with pings. There is nothing else to go by: RTS motors do not
    answer.
77. **Device-offline alerts are a built-in, not an automation trigger.**
    One setting covers every device, including ones added later; a rule
    per device would be forgotten for the next device.
78. **Offline is judged per device, by reading the store on a timer.** A
    device is offline while none of its entities is available, since when
    its entities last changed. No event handling, nothing to fall behind
    on, and the only state is which devices were reported.
79. **Devices that cross the limit together share one notification.** The
    usual cause is one thing (broker, Wi-Fi, power), and a phone should
    buzz once for it.
80. **The offline wait counts from the hub's start at the earliest, and
    devices never heard from are not reported.** Otherwise every restart
    and every freshly listed device would raise an alert.
81. **Readings of a device that has a control are shown as quieter tiles
    next to it.** A plug's power and voltage belong to the plug; equal
    tiles for everything made the controls hard to find. Tiles show the
    device name small and what is measured below it.
82. **Pressable things have an edge with 3:1 contrast** (`--edge`), and an
    unreachable switch keeps full-contrast text behind a dashed edge
    instead of being faded.
83. **A cover's slider sends one command, after a short pause.** Arrow
    keys change it step by step, and every command would start the motor
    (for Somfy a radio command each).
84. **Problems stay on screen until dismissed; confirmations leave by
    themselves.** A failed command must not vanish while someone is still
    reading it.
85. **An unreachable switch is `aria-disabled`, not `disabled`**, so the
    keyboard can still land on it and learn why it does nothing.
86. **Static files carry an ETag and are still not compressed.** The ETag
    costs a few lines; compression would need a new dependency for 45 KB
    that the service worker already keeps on the device.
87. **The dashboard is German, in the files themselves.** One household,
    one language: no translation layer and no language switch. Dates and
    numbers use the German locale. The hub still names things in English
    (`power`, `Humidity`, the room `Other`), so the dashboard translates a
    short list of those words for display; ids, the API and the config
    stay as they are. The hub's own notifications (device-offline alerts, the test
    notification) are German too, written straight into the code; error
    details from devices and config errors in the log stay English.
88. **Icons are drawn in the dashboard's own files.** About twenty small
    outline drawings (SVG paths in `app.js`, three in `index.html`), no
    icon font and no icon library: nothing to download or keep up to
    date. A tile's icon says what kind of thing it is (plug, lamp, blind,
    temperature, …); it is decoration next to the name, hidden from
    screen readers, and never the only label.
89. **Danger has one colour, and the hub is not the alarm.** A yes/no
    sensor for smoke, gas, carbon monoxide or a water leak reads "Alarm"
    on a red tile and is named in a banner at the top of the home view.
    That is a display: the detector's own siren is what wakes people, and
    a push notification depends on the Pi, the network and the phone.
90. **Rain comes from GeoSphere Austria's nowcast, as two plain sensors.**
    User's choice over Open-Meteo. It is a forecast for a square kilometre
    in 15-minute steps, so the hub offers "now" (as mm/h) and "the next
    hour" (mm) and leaves the limits to the automation. Wind was left out
    on request.
91. **A weather answer older than 30 minutes makes the sensors
    unavailable.** An awning must not stay out because the internet is
    down and the last answer said "dry"; unavailable triggers nothing and
    shows up in the device-offline alert instead.
92. **`reqwest` is shared, not added.** The weather adapter uses the HTTP
    client that Web Push already brought in; times in the answer are read
    by a few lines of our own code instead of a date library.
93. **Internet radios are driven over FSAPI, from unofficial notes.**
    Frontier Silicon publishes no description of the interface the UNDOK
    app uses; the community's notes are the only source. The adapter uses
    six nodes of it and reads the small XML answers by hand rather than
    adding an XML library. Until it has met a real radio it is checked
    against a pretend one only.
94. **`play` is a command of its own, not a louder `turn_on`.** The tile
    switches the radio on as it was left; only an automation (or the API)
    says "preset 1 at full volume". Tying volume to `turn_on` would make
    an evening tap on the tile as loud as the smoke alarm.
95. **`play` is done when the radio is on and has the volume.** A radio
    waking from standby refuses station selection for a few seconds, and
    commands time out after five. So the hub answers once power and volume
    are set and selects the station right after, logging a warning if the
    radio still refuses.
96. **The radio PIN comes from `CASITA_RADIO_PIN`, default 1234.** It is a
    credential, so it is not in the config file; it is sent unencrypted
    in every request, as the app does, and is kept out of error messages.
97. **A notification can carry one JPEG, kept in SQLite.** The newest 50
    pictures are kept and go with the history's retention. Anything that is
    not a JPEG or is over 4 MiB is dropped and the text still goes.
98. **`/pictures/<id>` needs no token.** A phone showing a push
    notification fetches the picture without any way to send one. The id
    is 128 random bits, handed out only inside the (encrypted) push
    message and, to requests with the token, in the notification list. The
    list itself stays open like every other read; without the token it
    leaves the ids out.
99. **Cameras are followed over Dahua's HTTP event stream, from another
    project's source.** Dahua's description was not reachable; the Home
    Assistant Dahua integration is the reference. The hub listens for
    "a human" events and fetches a still picture; it never writes to the
    camera, so the adapter needs no command gate and runs read-only.
100. **MD5 is written out in the camera crate instead of adding a
    dependency.** Cameras ask for HTTP digest login with MD5. It is 60
    lines checked against the RFC's test values, used for that login only.
    SHA-256 digest, which newer firmware may ask for, uses the `sha2`
    crate already present.
101. **A refused camera password is retried every 10 minutes only.**
    Cameras lock an account after a few failed logins, which would also
    lock the owner out of the app.
102. **The person notification is in German and fixed**, like the offline
    alerts: "Person erkannt" and the camera's name, at most one a minute
    per camera. An automation on `camera.<id>.person` can do anything else.
103. **The camera password comes from `CASITA_CAMERA_PASSWORD`**, one for
    all cameras; the user name may differ per camera in the file.
104. **Cameras without a web interface are followed over the app protocol
    (DHIP on port 37777).** Chosen by the user after finding port 80
    closed on the P5D-5F-PV. Dahua does not document it; two open
    projects are the reference. Both framings are spoken (see 109).
105. **Pictures for app-protocol cameras come from the video stream, by
    running `ffmpeg`.** Neither reference shows a way to fetch a still
    over DHIP, and decoding H.264/H.265 in Rust would mean a large
    dependency. The user agreed to `ffmpeg` as an external program: the
    hub starts it once per detected person for one frame and stops it
    after 12 seconds at the latest. Without `ffmpeg` the text still goes.
107. (No longer: 169.) **The Docker image takes a static `ffmpeg` from
    `mwader/static-ffmpeg`.** The runtime image is distroless, so
    there is no package manager to install one with. This is a third
    party's build, pinned by digest (162); it makes the image larger.
108. (No longer: 166.) **The RTSP password is in `ffmpeg`'s command line.** `ffmpeg` takes
    the login only as part of the address. Inside the container nobody
    else can list processes; on a shared machine it could be read while
    the picture is taken. `ffmpeg`'s messages are stripped of it before
    they are logged.
106. **`--check-camera` exists because this cannot be tested from
    here.** It logs in, asks for the model (a read) and prints events for
    a minute, so the first contact with a real camera gives something to
    look at instead of a silent tile.
109. **The app protocol is spoken in both framings, DVRIP first.** The
    real P5D-5F-PV ignores DHIP (no answer at all) and answers the older
    binary login. Asking for the realm over DVRIP sends nothing secret, so
    when that goes unanswered or the camera hangs up, DHIP is tried on a
    fresh connection; a refused password is never retried in the other
    framing. DVRIP first, because the one camera known answers it, and a
    DHIP camera loses at most 3 seconds per connection. No setting: the
    hub finds out by itself, and `--check-camera` says which it used.
110. **The Somfy bridge is reached over its own HTTP and WebSocket
    interface, not MQTT.** One service less to depend on, and the shades
    work without a broker. Built from the firmware source (v2.4.7).
111. **The list of Somfy shades is read after connecting and again every
    minute.** Events carry the movements, but the firmware does not push
    saved settings, and an unnoticed "flip position" would send a shade
    the wrong way. The list also shows which shades were deleted.
112. **The answer to a Somfy command is only checked for errors.** The
    firmware reports the "flip commands" setting as `flipPosition` there.
113. **Remote addresses and rolling codes are cut out of Somfy
    recordings.** They are enough to build a remote for the motor, and
    recordings are meant to be shared as test fixtures.
114. **The hub answers only to names that cannot be a website's.** Reads need
    no token, so a web page could otherwise point its own domain at the hub
    and read it (DNS rebinding). Addresses, single-label names, private
    suffixes and `.ts.net` always pass; others go into `api.allowed_hosts`.
    `.fritz.box` is not built in because `.box` is a public domain ending.
    `/ws` also checks `Origin`, which browsers do not do for WebSockets.
115. **Push endpoints are checked with the `url` crate**, the parser reqwest
    itself uses. The earlier check of the text could be passed with
    `https://192.168.1.1?.push.apple.com`. No new code in the binary.
116. **The Shelly password is only used with devices from the config file.**
    Over WebSocket, Shelly's digest covers neither the method nor the
    address, so a pretend device could pass a real one's challenge to the
    hub and use the answer there. mDNS announcements are not proof of
    anything. Devices without a password are still found by themselves.
117. **Answers from devices have a size limit**, and at most 64 WebSocket
    clients are served, so that one broken device or client cannot take the
    hub's memory.
118. **Zigbee2MQTT's frontend needs a token and may not load JavaScript; MQTT
    accounts are limited by an ACL.** Both could otherwise do what
    `read_only` and the API token are there to prevent. The settings are
    environment variables in `compose.yaml`, so they also reach
    installations whose `configuration.yaml` already exists.
119. **The camera's video is tried by hand before anything is built on
    it.** Port 554 of the real camera has failed once. `--check-camera`
    runs both main streams together, as a live view with recordings would,
    and says how long a stream stays away after a break.
120. (No longer: 166.) **The check reads the video through `ffmpeg`'s `framecrc` output.** One
    line of text per frame gives codec, size, rate and key frames without
    decoding, and the Docker image has no `ffprobe`. A login the camera
    refuses is not tried again, on either port, because cameras lock
    accounts.
121. (Now for `retina`: 166.) **The hub puts TLS between `ffmpeg` and the camera itself.** The
    P5D-5F-PV takes video connections only over TLS but ignores requests for
    `rtsps://`, the only kind `ffmpeg` sends over TLS. A relay on 127.0.0.1,
    one per run of `ffmpeg`, avoids a patched `ffmpeg` and changing the
    camera's settings. It uses `tokio-rustls`, which reqwest already brings.
    When the camera does not speak TLS, the relay goes on in plain RTSP.
122. (But its key is remembered: 176.) **The camera's certificate is not checked.** It is signed by the camera
    itself. Someone in the home network could pose as the camera, as with
    plain RTSP; the password is sent only as a digest (161).
123. **Each lens's video runs all the time**, in pieces of half a second that
    `ffmpeg` copies without decoding. The picture for a notification then
    shows the moment of the event and does not wait for a connection. Live
    view and recordings will use the same pieces. `lenses` says how many
    there are, rather than trying: a lens that does not exist looks like
    one that is broken.
124. (Now it writes them: 167.) **The hub reads the MP4 pieces itself**, only as far as needed: where a
    piece ends, whether it starts with a key frame, how many frames it has.
    A crate for that would be larger than the 50 lines.
125. **Video connects only while the event connection is logged in.** That
    one tries a wrong password every 10 minutes; `ffmpeg` for each lens on
    top of it could lock the account.
126. **Live video goes to the browser as MP4 pieces over a WebSocket.** They
    are the ones already in memory, the browser's own player shows them, and
    no program or library is added. WebRTC would be half a second faster but
    needs a stack of its own.
127. **Browsers without H.265 get the camera's small H.264 stream** instead of
    one the hub converts: the Pi could not convert two of 2880x1620. It
    runs only while watched, and 10 seconds longer.
128. **The token for live video comes in the first message.** Browsers cannot
    set headers on a WebSocket, and addresses end up in logs. The hub does
    not connect to the camera for anyone before that.
129. (No longer needed: 167.) **`hev1` is relabelled `hvc1`** in the MP4's head, because Safari plays
    only that. `ffmpeg` could do it, but not without knowing beforehand
    that the camera sends H.265.
130. **The dashboard is light and quiet, without cards.** User's wish. One
    card per value made a plug with six readings seven equal boxes. Now a
    device is one entry with its readings under it, and rooms are kept
    apart by space and a thin line. Rooms painted in bright colours came
    too close to the household's other app; rooms in dark colours were
    rejected as too dark and too colourful.
131. **Colour is information.** Green is on, red is danger (decision 89),
    and nothing else has a colour. The switch and the word "Ein" say "on"
    without it.
132. **The icons are gone** (replaces decision 88). Next to "Temperatur
    21,5 °C" a thermometer says nothing. The one drawing left carries a
    value: a window with its blind as far down as the cover reports.
133. **Readings that never arrived share one line** ("Nicht verfügbar:
    Batterie, Temperatur"), and the header mentions the connection only
    while it is missing. The settings still show it always.
134. **The typeface Commissioner is part of the binary** (37 kB, SIL Open Font
    License, next to it in `web/`). It is narrow enough for German words
    and looks the same on every device; still nothing is loaded from
    elsewhere. Letters outside the Latin subset use the system's font.
135. **On a read-only hub the controls are read-only too**, instead of a
    notice above the rooms and an error after each tap. Settings still
    names the mode, and Automations still says that rules only log.
136. **The dashboard is arranged by what people come for**, not by the hub's
    parts: home, cameras, messages, more. Messages were at the bottom of
    the settings, although a tapped push message leads to them. The
    automations and the command log are looked at rarely and are, like the
    settings, one step further under "Mehr". `#automations` and `#settings`
    still work as addresses. The hub's state, with the mode of decision
    135, is on "Mehr" itself.
137. **A bar of rooms jumps, it does not filter.** User's choice: the home
    view stays one page with everything on it. The bar is left out on wide
    screens, where the rooms stand side by side. Going back home returns to
    where it was left; tapping the tab of the open view leads to its top.
138. **An alarm is named in every view** (extends decision 89), in the bar at
    the top that stays while scrolling. Its room is red in the bar of rooms.
139. **The tabs have icons again**, four in `index.html`, always with their
    word (an exception to decision 132). There they tell the tabs apart at a
    glance and let all of them be equally wide.
140. **"New" is counted per browser**, from the time of the newest message it
    has shown, kept in its local storage. The hub knows devices, not
    readers. The count is asked for every 15 seconds while the page is
    visible.
141. **The installed app opens from the device, not from the hub** (the
    worker asked the hub first until now). Away from home the hub does not
    refuse, it stays silent, and the app was a blank page for as long as
    the browser waited. Values are still never kept: without the hub the
    app says that it is unreachable instead of showing old ones.
142. **The hub writes a fingerprint of all dashboard files into `sw.js`.**
    Browsers look for a new version by comparing that one file. A number
    raised by hand would, once forgotten, now leave every device on the old
    dashboard.
143. **A new version is taken over while nobody is looking**: in the
    background, or after a minute without a touch, and never with a
    half-typed token. No "please reload" message; a tablet on the wall
    renews itself.
144. **The home network may look, control needs Tailscale and the token.**
    User's wish. Over plain HTTP the token can be read along, so the hub
    refuses it there and the dashboard does not send it. `control_from =
    "anywhere"` brings the old behaviour back.
145. **"Through Tailscale" means: from this machine, for a tailnet address.**
    `tailscale serve` connects from the loopback address, which nobody on
    the network can use, and replaces `X-Forwarded-For` with the real sender
    (read in its source, v1.106.8). Funnel and most other proxies are told
    apart by the same header. Requests straight to the Pi's 100.x address do
    not count: the sender's address alone does not prove which way it came.
146. **`/health` stays a 200 while something is `degraded`.** Docker and the
    dashboard ask it whether the hub answers, and a restart brings no
    broker back. What is wrong is in the body.
147. **A single device never makes the hub `degraded`.** Otherwise a plug
    put away for the winter would hide every real problem behind it.
148. **Every start is a row in the database, with a sign of life each
    minute.** A process that is killed, or a Pi without power, cannot
    report its own end; the next start can tell from the missing
    goodbye. Without this, restarts by Docker went unnoticed.
149. **A panic in a device's own task ends the hub.** Until now that device
    kept its last state on the dashboard and never came back. The same goes
    for the task that writes the history. A restart takes a second. The
    price: a device whose messages always cause the panic would restart the
    hub again and again, visibly, until it is taken out of the config.
150. **No metrics format and no metrics crate.** `/status` is JSON like the
    rest. Nothing in the house collects Prometheus metrics; the numbers are
    in one place should that change.
151. **Error texts in `/status` name no secrets**, because reading needs no
    token. The weather service's address carries the home's coordinates and
    is cut out, from the log too.
152. **All lenses are recorded, whichever saw the person.** The other one may
    show where they came from, and it costs half a megabit per second. They
    share one id and are one entry in the list.
153. **Recordings are files whose names say everything**, without a table in
    the database. Such a table would have to be kept in step with the disk;
    this way files can be copied or deleted by hand. The hub deletes only
    files named the way it names them.
154. **What is recorded comes from the video kept in memory**, fetched once a
    second. So it begins before the person appeared, needs no second
    connection to the camera, and a slow disk does not hold up live video.
155. (Now the hub itself: 167.) **`ffmpeg` copies each finished recording once more**, without decoding.
    The pieces carry the time since the camera connected, so a player would
    show hours of nothing first. If that fails, the pieces are kept as they
    are.
156. **Recordings are served through `tower-http`'s file service.** Players
    fetch video in parts and iPhones insist on it. reqwest brings the crate
    anyway; its file part adds three small ones.
157. **A browser that cannot play H.265 offers the download**, instead of the
    hub recording the small picture as well. That one runs only while it is
    watched and would lack the seconds before the person.
158. **A group of covers is a list in the config, moved by the dashboard.** It
    sends each cover the command its own tile would send, so checks, the
    audit log and error messages stay the same and the API needs no second
    way to reach a device. Groups are separate from rooms because a floor
    spans several rooms, and a cover may be in more than one group.
159. **A listed Shelly owns its id.** An announcement can carry any id, so an
    impostor could take the place of a real device and get its commands. A
    listed device now takes its id from an announced one, also while that is
    connected, and keeps it while it is away. The price: one whose address
    changes is no longer found by its announcement. Ids are compared as they
    stand in entity ids; before, another spelling passed for another device.
    Devices that are not listed can still be impersonated.
160. **At most 128 announced Shellys are followed.** Announcing costs nothing
    and each one costs the hub a task. When there are more, one that has
    never answered makes room; those that have answered stay. Announced
    names are not shown in `/status` until a device answers.
161. (Now for `retina`: 166.) **The relay refuses readable logins.** `ffmpeg` sends the password as it
    is to any camera that asks for HTTP "Basic", and has no option against
    it. The relay looks at what `ffmpeg` sends, not at what the camera asks:
    `ffmpeg` is on our side and writes it one way only.
162. (Pinning no longer: 169.) **`ffmpeg` is pinned by digest and gets no secrets.** It reads what comes
    from the network. Its environment is empty but for `PATH`. That keeps
    the secrets out of its hands, not out of reach of somebody who has taken
    it over: it runs as the same user as the hub.
163. (Now systemd does it: 170.) **The casita container runs without privileges and on a read-only file
    system**; only `/data` and `/tmp` can be written. Mosquitto and
    Zigbee2MQTT are left as their images want them.
164. **A Shelly can be named in the config file** instead of on the device,
    because a read-only hub must not write to it. If the device has just one
    switch or cover, the device's own name for that is dropped too, so the
    dashboard says "Schlafzimmer Rollladen" once.
165. **A radio's source is a choice of two**, internet radio and Spotify.
    User's wish; the radio has seven, and the others are named but not
    offered. Source and volume are sensors that take a command, not new kinds
    of entity: volume keeps its history that way. The radio is asked which
    number means which source, because that differs between models.
166. **Video comes over RTSP through the `retina` crate, no longer through
    `ffmpeg`.** User's wish. `ffmpeg` is a large C program that read what
    comes from the network, ran all the time once per lens, and had the
    camera's password in its command line. Now it is only given one frame at
    a time to make a picture of. `retina` is written for security cameras
    and is maintained; it brings about 30 small crates. It speaks no TLS and
    would answer "Basic" logins, so the relay stays, with its guard. The
    relay also limits how much a camera may send, since the frames are now
    put together in the hub's own memory.
167. **The hub writes MP4 itself**: the pieces for live view and recordings,
    and the finished recording with its table of contents. That is about 300
    lines. The crates for it either cannot write pieces or do far more. A
    finished recording is checked by reading it with `ffmpeg` by hand, and
    in the tests by counting its frames.
168. **A picture still needs `ffmpeg`.** It has to be decoded, and there is no
    mature H.265 decoder in Rust.
169. **No Docker, also for Zigbee.** User's wish. casita is one program and
    never needed it; Mosquitto and `ffmpeg` are packages of the system and
    get their security updates from there, without anybody raising a version
    here. Zigbee2MQTT is built from its repository at a fixed version, as its
    own guide describes. Debian's Node.js is too old for it, so the script
    fetches one from nodejs.org with a checksum rather than adding another
    package source. One script installs and updates; it was tried in a
    container with systemd.
170. **Both services are confined by systemd** instead of by a container: own
    account, no capabilities, the file system read-only but for their own
    directory, and Zigbee2MQTT sees no device but serial ones. The programs
    belong to root, so neither service can change what it runs.
171. **The broker listens only on the machine itself.** Everything that uses
    it runs there, and MQTT passwords are readable on the network. In Docker
    the port was open to the home network.
172. **A new push key is written commented out.** The hub refuses to start with
    a key and without a contact address, and only the user knows that.
173. **Lights are dimmed, thermostats set, locks locked, fans switched.** A
    thermostat's target is a reading that takes a command, as a radio's
    volume is (165); a fan is a switch. Only a lock is a new kind of entity:
    as a yes/no sensor nobody would know which of the two is "on".
174. **No automation can unlock a door.** States come from the network, and
    whoever poses as a device could otherwise trigger the rule. Locking is
    allowed. The dashboard asks before it unlocks.
175. **The dashboard is tested in a real browser in CI** (`web-tests`), against
    the hub and the simulator. That brings Node into CI, but nowhere else:
    Playwright is the only package, and the browser is the runner's own.
176. **A camera's key is believed the first time and then remembered**, as SSH
    does. Whoever takes over its address later gets neither the login nor
    the chance to show other pictures. The key, not the certificate: a
    renewed certificate would otherwise look like an attack. A camera that
    encrypted once is not spoken to without. The keys are in a text file, so
    that one can be removed by hand after a camera was replaced. The event
    protocol has nothing of the kind.
177. **Backups are made by a script of root's, not by the hub.** They hold what
    the hub may not read: the passwords and the Zigbee network. The hub only
    learns from one line in a file how it went, and says so. The database is
    copied with SQLite's `VACUUM INTO`, which gives a whole one while the hub
    writes on.
178. **A backup on the same card is refused if another place was named.** An
    empty mount point looks like any folder, and the mistake would only be
    noticed on the day the card breaks.
179. **Releases are built by GitHub, for a tag, in Debian 12.** Building on a Pi
    takes long. A release is a folder with the program and `deploy/`, so
    `install.sh` works the same as in the repository. Nothing on the Pi
    updates itself.
180. **CI installs casita on its own machine**, makes a backup, and once a week
    also builds Zigbee2MQTT, restores the backup and asks for known
    vulnerabilities: those can break without a change here. GitHub mails when
    they do.
