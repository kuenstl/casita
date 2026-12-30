# casita

A small, single-binary home automation hub in Rust. It mirrors Shelly
(Gen2 and later) devices, Zigbee2MQTT devices and Somfy RTS shades (through
an ESP32 bridge) into one state store, keeps a history
in SQLite, runs automations and serves its own dashboard with push
notifications.

**Status: Phase 3 (dashboard and notifications) implemented, not yet tried
on real devices or a real phone.** The hub discovers Zigbee2MQTT and Shelly
devices, mirrors their state, keeps history, serves an API and a dashboard,
can switch Shelly relays, move Shelly covers and command Zigbee devices,
runs automations from the config file and sends notifications by Web Push.
Somfy RTS shades behind an ESPSomfy-RTS bridge are mirrored and moved the
same way; that part is built against the bridge's firmware source and a
pretend bridge only.
It can also read a rain forecast for one place (GeoSphere Austria) and
switch internet radios that the UNDOK app controls; the radio part has met
a pretend radio only. It can follow a Dahua camera and send a notification
with a picture when the camera sees a person; that part is built from
another project's source and has met a pretend camera only.
With `read_only = true` (the default) it sends nothing to any device.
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
| `CASITA_RADIO_PIN` | PIN of the internet radios, if it is not the factory 1234 |
| `CASITA_CAMERA_PASSWORD` | Password of the cameras' account; required with `[[camera]]` |
| `CASITA_API_TOKEN` | Bearer token for commands and for managing notifications; required when `read_only = false`, at least 16 characters |
| `CASITA_VAPID_PRIVATE_KEY` | Turns on push notifications. Create it once with `casita --generate-vapid-key` and keep it; see [Notifications](#notifications) |

`read_only = true` (the default, also when the key is missing) makes it
impossible to send a command to any device.

## Install

For Debian 12 or newer, Raspberry Pi OS (64 bit) and Ubuntu, for example on the
Raspberry Pi that also runs Home Assistant:

```sh
curl -fL https://github.com/kuenstl/casita/releases/latest/download/casita-linux-arm64.tar.gz | tar xz
cd casita
sudo ./deploy/install.sh
```

On a PC it is `casita-linux-amd64.tar.gz`. To build it yourself instead, with
Rust from [rustup.rs](https://rustup.rs) and a C compiler (`sudo apt install
build-essential git`), which takes a while on a Pi:

```sh
git clone https://github.com/kuenstl/casita && cd casita
cargo build --release --locked
sudo ./deploy/install.sh
```

With Zigbee, name the dongle; `ls /dev/serial/by-id/` shows it. The script
then also sets up Mosquitto and Zigbee2MQTT. This can be done later, too:

```sh
sudo ./deploy/install.sh --zigbee /dev/serial/by-id/usb-...
```

| Service | Where | Settings |
| --- | --- | --- |
| `casita` | `http://<host>:8080` | `/etc/casita/casita.toml`, passwords in `/etc/casita/casita.env` |
| `zigbee2mqtt` | `http://<host>:8081`; pair devices here | `/var/lib/zigbee2mqtt/configuration.yaml`; dongle, login and passwords in `/etc/casita/zigbee2mqtt.env` |
| `mosquitto` | `127.0.0.1:1883`, this machine only | `/etc/mosquitto/conf.d/casita.conf`; who may do what in `/etc/mosquitto/casita.acl` |

After a change: `sudo systemctl restart casita` (or `zigbee2mqtt`,
`mosquitto`). The log: `journalctl -u casita -f`. History and recordings are
in `/var/lib/casita`.

**Updating:** the same steps again (`git pull` instead of `git clone`). It
renews programs and services and leaves settings, passwords and data alone.
Mosquitto and `ffmpeg` are the system's own packages and get their updates
with `apt`. Zigbee2MQTT and, if the system has no Node.js 22 or 24, the
Node.js for it come from their projects in the versions named at the top of
the script.

Each service has its own account without rights elsewhere on the machine:
casita can write only to its own directory, Zigbee2MQTT only to its own and
the dongle. Your own changes to a service go into
`sudo systemctl edit casita`.

Zigbee2MQTT's "external extensions" and "external converters" are switched
off in `/etc/casita/zigbee2mqtt.env`: they let whoever reaches its frontend or
the broker run code on the Pi. If you use one, that line has to go.

The broker has no encryption and therefore listens only on the machine
itself. If other devices have to reach it, change `listener` in
`/etc/mosquitto/conf.d/casita.conf`; their passwords then travel readably
through the network. `/etc/mosquitto/casita.acl` keeps such a password from
opening more than that account's own topics. **An MQTT user you added
yourself can do nothing until it is listed there.** If you change
`base_topic`, change it there too.

### Backups

Every night at 03:17 a backup is made: settings, passwords, history and the
Zigbee network with its paired devices. **At first it goes to
`/var/backups/casita`, on the same card as the hub, and is lost together with
it.** So plug in a USB stick or mount a share of your NAS (in `/etc/fstab`,
with `nofail`), and name the folder in `/etc/casita/backup.env`:

```sh
BACKUP_DIR=/mnt/stick/casita
BACKUP_KEEP=14          # so many are kept
```

Then try it: `sudo systemctl start casita-backup`. It refuses a folder that is
on the hub's own card after all, because the stick is not plugged in, say. If a
night's backup fails, or there is none for three days, you get a message and
the dashboard names it under the hub's problems.

- **Keep the backups safe.** They hold all passwords, readable. Nothing is
  encrypted.
- **Recordings are not in them.** They are in `/var/lib/casita/recordings`.
- **On a new Pi**, plug in the dongle and run
  `sudo ./deploy/install.sh --restore casita-2026-12-31.tar.gz` instead of a plain
  `install.sh`. It only works where casita is not installed yet. If the
  dongle is a different one, add `--zigbee` with its name.

### Coming from Docker

Earlier versions ran in Docker. Stay in the folder you started them from:

```sh
docker stop casita-casita-1 casita-zigbee2mqtt-1 casita-mosquitto-1
docker cp casita-casita-1:/data ./casita-data
git pull
cargo build --release --locked       # or put the `casita` of a download here
sudo ./deploy/install.sh             # with --zigbee, if you use it
```

`install.sh` then takes over what it finds there: the passwords and keys in
`.env`, your `deploy/casita.toml`, history and recordings in `casita-data`, and
the Zigbee network with its paired devices in `deploy/zigbee2mqtt/data`.
If git refuses to pull because of your changes to `deploy/casita.toml`, run
`git stash` before and `git stash pop` after it.

The broker used to be open to the home network; now it is not, see above.
MQTT users you added yourself are not taken over
(`sudo mosquitto_passwd /etc/mosquitto/casita.passwd <name>`).

Once all of it works, remove what is left:

```sh
docker rm casita-casita-1 casita-zigbee2mqtt-1 casita-mosquitto-1
docker volume rm casita_casita-data casita_mosquitto-data
rm -r casita-data .env
```

### Moving Zigbee from ZHA to Zigbee2MQTT

A Zigbee dongle can only be used by one program. To run casita next to Home
Assistant, the dongle has to move from ZHA to Zigbee2MQTT, and Home Assistant
then reads the same devices over MQTT:

1. In Home Assistant, remove the ZHA integration (this frees the dongle).
2. Run `install.sh` with `--zigbee`. Zigbee2MQTT creates a new Zigbee network.
3. Open the Zigbee2MQTT frontend, enable "Permit join" and pair each device
   again (for the Sonoff sensors: hold the button for about 5 seconds until
   the LED blinks).
4. In Home Assistant, add the MQTT integration with broker `127.0.0.1`,
   port 1883, user `homeassistant` and the password that
   `sudo cat /etc/casita/homeassistant.env` shows. If Home Assistant runs in
   Docker, it reaches this address only with `network_mode: host`. The devices
   appear on their own. Entity ids will differ from the ZHA ones, so
   dashboards and automations that used them need updating.

## First evening on the Pi

One pass from nothing to a read-only hub running next to Home Assistant,
about an hour. Nothing here sends a command to a device. Tick each step
before the next; the bold line is what you should see.

Zigbee is offline from step 2 until the sensors are paired again in step 5,
and Home Assistant automations that use the two sensors stop until step 6.

1. **Get it**, as described under [Install](#install), but do not run
   `install.sh` yet. Look for the dongle: `ls /dev/serial/by-id/`.
   **`./casita --version` answers (`target/release/casita --version` if you
   built it), and the list shows the dongle.**

2. **Free the dongle.** In Home Assistant remove the ZHA integration.

3. **Install.** With the dongle's path from step 1:

   ```sh
   sudo ./deploy/install.sh --zigbee /dev/serial/by-id/usb-...
   ```

   The settings are made for a ZBDongle-P. For a ZBDongle-E, set
   `serial.adapter` in `/var/lib/zigbee2mqtt/configuration.yaml` to `ember`
   and run `sudo systemctl restart zigbee2mqtt`.
   **The script ends with "casita answers", and
   `systemctl status zigbee2mqtt` says "active (running)".** If not,
   `journalctl -u zigbee2mqtt` usually names the cause: the wrong dongle, the
   wrong `serial.adapter`, or ZHA still holding it.

4. **Record from the first minute.** `sudo systemctl edit casita`, and between
   the comments:

   ```ini
   [Service]
   ExecStart=
   ExecStart=/usr/local/bin/casita --record /var/lib/casita/recorded
   ```

   Then `sudo systemctl restart casita`.
   **`journalctl -u casita` says "recording raw device messages".**

5. **Pair the two sensors.** Open `http://<pi>:8081`, log in with
   the token in `/etc/casita/zigbee2mqtt.env` (`sudo cat`), enable "Permit
   join", hold each sensor's button about 5 seconds until the LED blinks, and give
   each a name. **Both show humidity and temperature in the Zigbee2MQTT
   frontend.**

6. **Give them back to Home Assistant.** Add its MQTT integration: broker
   `127.0.0.1`, port 1883, user `homeassistant`, the password from
   `sudo cat /etc/casita/homeassistant.env`. Point dashboards and automations
   at the new entity ids.

7. **Look at the hub.** Open `http://<pi>:8080`.
   **The sensors and every Shelly appear with live values, and "Mehr"
   says "Modus: Nur lesen".** Switch a Shelly at the wall: its tile
   changes within a second. A Shelly that is missing: check
   `journalctl -u casita` for its name; if mDNS does not find it, add
   it under `[[shelly.device]]` in `/etc/casita/casita.toml` and restart casita.

8. **Rooms and one rule.** Copy the ids from the dashboard into `[[room]]`
   blocks and write one automation in `/etc/casita/casita.toml`
   (see [Automations](#automations)), then `sudo systemctl restart casita`.
   **The Automations page lists the rule; when its trigger happens the log
   shows a dry-run line and nothing switches.**

9. **Collect the recordings** after some real use: switch the socket, move
   the blinds up, down and to a position, wait for a few sensor reports.

   ```sh
   sudo cp -r /var/lib/casita/recorded . && sudo chown -R "$USER" recorded
   ```

   **`recorded/z2m.jsonl` and `recorded/shelly.jsonl` exist.** They contain
   no passwords, but **they are private**: a Shelly reports the coordinates
   of your home and the name of your Wi-Fi. Do not publish them. They are
   what the test fixtures should be replaced with, once those values and the
   addresses are replaced. Afterwards run
   `sudo systemctl revert casita && sudo systemctl restart casita`.

Leave it running read-only for a few days. Then:
[Notifications](#notifications) for push on the phone, and
[Going live](#going-live) for the first real command, with one socket.

Not tried on a Pi yet: the build and `install.sh`. The script was tried on
Ubuntu 24.04 with a pretend dongle. If a step does not behave as written, the
output of `journalctl -u casita` is what to send.

## Zigbee2MQTT

The hub subscribes to `<base_topic>/#`. It publishes only commands, to
`<base_topic>/<device>/set`, and only when `read_only = false`. Devices are
discovered from `bridge/devices`; a device's readable properties become
entities such as `z2m.0x00124b002f8a11d2.humidity`.

Turn on Zigbee2MQTT's availability feature (`availability: {enabled: true}`
in its `configuration.yaml`) so the hub learns when a single device drops off.
Without it, devices count as reachable whenever the bridge is online.

- **Thermostats** show the temperature, the mode and whether they heat, and
  take a target temperature within their own limits. The mode is changed at
  the thermostat or in Zigbee2MQTT.
- **Locks** can be locked and unlocked. An automation may lock a door
  (`do = "lock"`) but not unlock it, and the dashboard asks again before it
  unlocks. **Whether a door is locked can be seen by everyone who can read
  the hub**, as with all states; hide it from the dashboard with `[dashboard]`
  if you like, but the API still shows it.
- **Fans** are switched on and off; their mode and speed are only shown.

## Shelly

Gen2, Gen3 and Gen4 devices are found via mDNS (`_shelly._tcp`) and followed
over their WebSocket RPC endpoint (`ws://<ip>/rpc`). Nothing has to be
configured on the devices. Entities look like
`shelly.shelly1minig4-aabbccddeeff.switch_0`.

- mDNS needs the hub on the same network segment as the devices. If discovery cannot work, list devices under
  `[[shelly.device]]` instead (both can be combined).
- If the devices have a password, set `CASITA_SHELLY_PASSWORD` **and list
  each of them under `[[shelly.device]]`** with a fixed address. The hub does
  not log in to a device it only found via mDNS: anyone on the network can
  announce a "Shelly" and use the hub's login on a real one.
- **List every device that matters, with or without a password.** Anyone on
  the network can also announce a device under the id of one of yours, and
  get its commands. A listed device cannot be replaced that way: its id
  belongs to the address in the config file. So if its address changes, the
  config file has to change too. The hub follows at most 128 announced
  devices.
- A `name` under `[[shelly.device]]` is shown instead of the one stored on
  the device, and of `shelly2pmg4-aabbccddeeff` where none is stored. The
  device itself is not changed, and entity ids stay the same.
- A device that refuses the password is retried only every 10 minutes,
  because newer firmware throttles all clients after repeated failed logins.
  Restart the hub after fixing the password.
- While read-only the hub only ever calls `Shelly.GetDeviceInfo`,
  `Shelly.GetConfig` and `Shelly.GetStatus`. Commands add `Switch.Set`,
  `Switch.Toggle`, `Light.Set`, `Light.Toggle`, `Cover.Open`, `Cover.Close`, `Cover.Stop` and
  `Cover.GoToPosition`; nothing else can be sent.
- A cover takes `set_position` once the device reports it as calibrated
  (`pos_control`); calibrating while the hub runs is picked up without a
  restart. Positions are percent open, as the device reports them
  (`current_pos`: 0 closed, 100 open).
- Lights (`light:0` and so on) are switched and dimmed with `Light.Set` and
  `Light.Toggle`. Colour is not supported.

Not supported yet: Gen1 devices and battery devices that sleep.

## Somfy RTS shades

RTS is Somfy's one-way 433.42 MHz radio. The hub does not speak it. An
[ESPSomfy-RTS](https://github.com/rstrouse/ESPSomfy-RTS) bridge does, and
the hub talks to the bridge directly over your network: it follows the
bridge's WebSocket and sends commands over HTTP. MQTT is not involved.
Motors labelled io (io-homecontrol) do not work with it.

What you need, about 15 to 25 EUR: an ESP32 board with at least 4 MB flash,
a CC1101 radio module (the bridge's wiki recommends the E07-M1101D with an
SMA antenna), 8 jumper wires and a USB power supply.

1. Flash the firmware and join the bridge to your Wi-Fi (its wiki:
   "Installing the Firmware").
2. On the bridge's web page add each shade, pair it with its motor, link
   the existing remote so its presses are tracked, and set the travel times.
3. Give the bridge a fixed address in your router, and in `casita.toml`:

   ```toml
   [somfy]
   enabled = true
   host = "192.168.1.80"
   ```

   The bridge's MQTT settings can stay off.

Coming from a version that read the bridge over MQTT: replace `root_topic`
with `host`; the hub does not start while the old key is there. If your root
topic was not `somfy`, set `id` to the middle part of your existing entity
ids so that they stay the same. The Mosquitto user `somfy` is no longer used.

Each shade becomes a cover such as `somfy.somfy.shade_1` (the middle part is
`id` from the config, the number is the bridge's shade id) with `open`, `close`,
`stop` and `set_position`. Put a single shade into a room with its full id.

- **Position is the bridge's estimate.** The motor reports nothing back; the
  bridge counts run time. It is right when the travel times are set and the
  bridge hears every press of the remote. A missed press, or a shade
  stopped by an obstacle, leaves it wrong until the next full open or close.
- **Available means the hub is connected to the bridge**, not that the motor
  got the command. A bridge that loses power is noticed within a minute.
- **The bridge asks nobody for a password on these ports**, also with a PIN
  set on its web page (firmware v2.4.7). Anyone on your network can move the
  shades without the hub.
- Positions are percent open (0 closed, 100 open) like every other cover,
  whatever the shade's "flip position" setting on the bridge is.
- `stop` is the remote's "My" button, which sends a resting shade to its
  favourite position. The hub therefore only passes `stop` on while the
  bridge reports the shade as moving; at rest it answers `ok` and sends
  nothing.
- Movements arrive at once. A new name or a changed "flip position" setting
  is not pushed by the bridge and takes up to a minute.
- If no shade shows up, open `http://<bridge>:8081/shades`: it must list
  them. The bridge serves only a few WebSocket connections at a time, and
  every open tab of its web page takes one.
- Not shown: groups, and shade types that only toggle (one-button garage
  doors and gates, dry contacts). Not supported: tilt, the favourite
  position, sun and wind flags.
- The hub sends a command once and does not repeat it: a second "My" press
  would move a shade that has already stopped.

## Internet radio

Radios with a Frontier Silicon chipset, the ones the UNDOK app controls
(for example Hama's DIR3110M), can be switched from the hub over the home
network.

```toml
[[radio]]
name = "Küchenradio"
id = "kueche"            # optional; the entity becomes radio.kueche.power
host = "192.168.1.60"    # give the radio a fixed address in your router
```

The PIN is the one under the radio's network settings ("NetRemote PIN");
if it is not the factory 1234, set `CASITA_RADIO_PIN`.

Each radio becomes a switch with an on/off tile, here `radio.kueche.power`.
Without `id` the id is made from the name (lower case, anything but a-z and
0-9 becomes `_`). Automations can also use `play`:

```toml
[[automation]]
name = "Rauchalarm"
trigger = { entity = "z2m.0x0015bc00aabbccdd.smoke", to = "on" }
action = [
  { notify = "Rauch erkannt!", title = "Rauchalarm" },
  { entity = "radio.kueche.power", do = "play", preset = 1, volume = 100 },
]
```

- `play` switches the radio on. `volume` is in percent of the radio's own
  scale and also takes it off mute. `preset` is the number of a saved
  station as on the radio's buttons, starting at 1. Both are optional;
  without them the radio comes on as it was last.
- **`preset` picks from the source the radio was last on.** If it was left
  on DAB, preset 1 is the first DAB station, not the first internet
  station. The hub does not change the source.
- The command counts as done once the radio is on and has taken the
  volume. The station is selected right after; if the radio refuses, that
  is a warning in the log, not in the command log.
- **The radio must stay on the network in standby**: switch on "Keep
  network connected" in its network settings, or it cannot be woken.
- Under the switch are the **source**, internet radio or Spotify, and the
  **volume** (`radio.kueche.source`, `radio.kueche.volume`). Choosing a
  source also switches the radio on. If it plays from elsewhere (DAB, a
  cable), that is shown but cannot be chosen here. The station stays on the
  radio. Spotify may stay silent until a Spotify app has picked the radio.
- The interface has no official description; this is built from the
  community's notes and checked against a pretend radio. The PIN travels
  unencrypted on the home network, as it does with the app.
- This is a loud extra for a smoke alarm, not the alarm: it needs the Pi,
  the Wi-Fi, the radio and, for an internet station, the internet.

## Cameras

The hub can follow a Dahua camera on the home network and tell you, with a
picture, when the camera sees a person. The camera does the recognising
(its "smart motion detection" for humans, or a tripwire or area rule set
off by a human); the hub listens to the camera's event stream and fetches
a still picture when it happens. Live video and recordings are only for
[cameras without a web page](#cameras-without-a-web-page).

**This has not met a real camera.** Dahua's own description of the
interface was not reachable while this was written; it follows what the
[Home Assistant Dahua integration](https://github.com/rroller/dahua) does
and is checked against a pretend camera. Before relying on it, check at
home, in this order:

1. Open `http://<camera address>/` in a browser on the home network and
   log in. A battery or cloud-only model has no such page, and then none
   of this works.
2. In the camera's settings, switch on what should count: smart motion
   detection with "Human" ticked, or an IVS rule (tripwire, intrusion) with
   "Human" as target. What DMSS reports as a person is the same setting.
3. Run the hub with `--record <dir>` and walk past the camera. Every event
   the camera sends lands in `<dir>/camera.jsonl`, which shows what the
   camera calls a person if no notification comes.

```toml
[[camera]]
name = "Haustür"
id = "door"              # optional; entities become camera.door.person and .motion
host = "192.168.1.70"    # give the camera a fixed address in your router
# user = "admin"
# notify = true          # false: sensors only, no notification
```

### Cameras without a web page

Some Dahua models, the P5D-5F-PV among them, answer only to the DMSS app:
port 80 is closed, port 37777 is open. For those the hub can speak the
app's own protocol:

```toml
[[camera]]
name = "Haustür"
host = "192.168.1.70"    # port 37777 unless you add one
protocol = "app"
lenses = 2               # how many the camera has; 1 unless you say so
```

Try it by hand first. This logs in, watches the camera's events and its
video for about a minute and a half, says what it saw and changes nothing:

```sh
CASITA_CAMERA_PASSWORD='...' casita --check-camera 192.168.1.70
# another account: --check-camera viewer@192.168.1.70
```

Walk past the camera when it says so. Close DMSS first, so that it does not
use up one of the camera's connections. The last lines are the result:

- **Events.** Lines marked "counts as a person" are what raises the
  notification; if a person shows up as a different event, the line below
  it shows what the camera calls it.
- **Video.** Both lenses' main streams run at the same time for a minute, as
  a live view with recordings would need, then the small streams for 15
  seconds each. For each you get codec, size, how often a key frame comes
  and every interruption, with the camera's own words when it refuses. The
  video is neither shown nor stored.
- Run it **once by day and once at night**: the picture changes with the
  light, and with it how much the camera has to send. To keep the output, add
  `| tee camera-night.txt`. It holds the camera's address and model, not
  the password.

- **The picture is cut from the video stream.** The app protocol hands
  out events, not stills. So the hub keeps each lens's video (port 554, the
  main stream) running and holds about the last 10 seconds
  in memory: 1 to 2 MB per lens with a P5D-5F-PV, never more than 32 MB,
  nothing on disk. When a person is detected, the `ffmpeg` program turns the
  newest frame into a picture 1280 wide. If the video is away at that moment,
  or with `lenses = 0`, the camera is asked for a frame instead, which takes
  two to three seconds. This picture is all `ffmpeg` is needed for: without
  it the notification goes out as text, and live view and recordings work.
- **Video over TLS.** The P5D-5F-PV refuses unencrypted video. The hub
  encrypts it where the camera can, and speaks plainly to cameras without
  TLS. The camera's certificate is not checked, because it is signed by the
  camera itself. **But the hub remembers its key** (in `camera-keys`, next to
  the history) and takes video only from the camera it saw first. If another
  one answers there, or one that does not encrypt any more, there is no video,
  and you get a message. After you replaced or reset a camera, remove its
  line from that file and restart. For a camera that makes itself a new key
  again and again, `check_key = false` under `[[camera]]` turns this off.
  Events come over a protocol without certificates; there, somebody posing
  as the camera can still catch the hash of the password, so choose a long
  one. The password itself goes only to a camera that asks for a digest
  of it; one that wants it readable (HTTP "Basic") gets no login, and the
  log says so.
- **Live pictures** are in the dashboard's "Kameras" tab, one to two
  seconds behind. They need the API token (Settings) and run only while the
  tab is visible. The large picture is H.265 (2880x1620); a browser that
  does not play it gets the small one (640x360), and the tab says so. The
  small one is fetched from the camera only while someone watches. iPhones
  need iOS 17.1 or later.
- **Recordings.** While a person is seen, the video of all lenses is
  recorded; see [Recordings](#recordings).
- **Dahua does not describe this protocol.** It follows two open projects
  that speak it (the Home Assistant Dahua integration and DahuaConsole).
  It comes in two framings, and the hub tries both: the older binary
  login (DVRIP) first, then the newer one (DHIP). The P5D-5F-PV
  (firmware 2.860) answers only DVRIP; with it, login, the event
  subscription, keep-alive, a person event and the picture were tried on
  the real camera. A firmware update can change all of this.
- The password is not sent; the camera gets a hash of it mixed with a
  number it chose (MD5, which is what the camera asks for). Events travel
  unencrypted on the home network.
- Everything else is as with the web interface: the two sensors, one
  notification a minute, a wrong password retried every 10 minutes, and a
  camera that is silent for 20 seconds counts as unreachable.

### Recordings

With `protocol = "app"` and at least one lens, the hub records from about 10
seconds before a person appears until 10 seconds after they were last seen.
If they stay, a new recording begins every 2 minutes, with a second or two in
both. The list is in the dashboard's "Kameras" tab, below the live pictures,
and a "Person erkannt" message has a button that opens its recording. Both
appear once the recording is finished.

```toml
[recordings]
keep_days = 14           # older ones are deleted
max_gb = 10              # beyond this, the oldest are deleted
# path = "/data/recordings"   # by default next to the history database

[[camera]]
# ...
record = false           # this camera records nothing
```

- **Space.** The P5D-5F-PV's two lenses take about 10 MB a minute. If the
  history is on the same disk (as `install.sh` sets it up), leave it some room:
  `max_gb` counts the recordings only and does not look at what is free.
- **Whether the video plays depends on the browser.** It is the camera's large
  picture as it comes, H.265 on the P5D-5F-PV. Where the browser does not play
  it, the dashboard says so, and the recording can be downloaded and watched
  with a player such as VLC.
- **The list needs the token**, like the live pictures. The video itself is
  served at `/recordings/<id>/<lens>.mp4` to whoever knows the id, as with
  the pictures below.
- **They are plain MP4 files.** You can copy or delete them by hand; the list
  shows what is there. Whoever can read the directory can watch them: they
  are not encrypted.
- When the hub is stopped or loses power while recording, the file so far
  is finished at the next start.
- A person in front of the camera is recorded without being asked. Whether
  you may point it at a street, a neighbour or a shared entrance is a matter
  of law, not of settings.

### Password and behaviour

The password comes from `CASITA_CAMERA_PASSWORD` (one for all cameras).
Better than the admin account: create a user on the camera that may only
view, and use that.

Each camera becomes two sensors, here `camera.door.person` and
`camera.door.motion`, which automations can use like any other ("light on
while a person is at the door"). When a person appears, a notification
"Person erkannt" with the camera's name and a picture is raised: it is
listed under Messages in the dashboard, and sent by Web Push if that is
set up (see [Notifications](#notifications)).

- **At most one notification a minute per camera.** Someone walking in and
  out of view is one visit.
- **The picture is taken when the event arrives**, a moment after the
  camera decided; a fast walker may already be at the edge.
- **On the phone the picture shows inside the notification on Android
  (Chrome).** The phone fetches it from the hub when the notification
  arrives, so the phone must reach the hub at that moment (at home, or
  through Tailscale). Otherwise the text arrives without the picture, and
  the picture is in the dashboard. iPhones show the text only.
- **Pictures are served at `/pictures/<id>` without the token**, because a
  phone showing a notification cannot send one. The id is 32 random
  characters and is only handed out in the push message and, to requests
  with the token, in `GET /notifications`. So the dashboard shows pictures
  only in a browser that has the token. The hub
  keeps the newest 50 pictures and deletes them with the history.
- **A wrong password is retried only every 10 minutes**, because cameras
  lock an account after a few failed logins. After fixing the password,
  restart the hub.
- The login is HTTP digest on plain HTTP, as the camera offers it: the
  password is not sent, but pictures and events travel unencrypted on the
  home network.
- The hub only reads from the camera, so this works with
  `read_only = true`.
- Without events for 20 seconds the camera counts as unreachable and the
  hub reconnects; with [device-offline alerts](#device-offline-alerts) you
  are told when it stays away.

## Rain

The hub can ask [GeoSphere Austria](https://data.hub.geosphere.at) for its
nowcast: rain in 15-minute steps for the next three hours on a 1 km grid,
recomputed every 15 minutes. It covers Austria and a margin around it. No
account or key is needed (licence: CC BY 4.0).

```toml
[weather]
enabled = true
latitude = 48.21     # two decimals are enough for a 1 km grid
longitude = 16.37
# name = "Wetter"    # what the dashboard calls it
```

Two sensors appear:

| Entity | Meaning |
| --- | --- |
| `weather.geosphere.rain` | Rain in the current quarter hour, as mm/h |
| `weather.geosphere.rain_next_hour` | Rain expected within the next hour, in mm |

To bring an awning in when rain is coming and keep it from going back and
forth in a drizzle:

```toml
[[automation]]
name = "Markise bei Regen einfahren"
trigger = { entity = "weather.geosphere.rain_next_hour", above = 0.2, hysteresis = 0.2 }
action = [{ entity = "somfy.somfy.shade_2", do = "open" }]
```

For a Somfy awning `open` is the remote's Up button, which retracts it; try
the tile's buttons once to be sure which way yours runs.

- **It is a forecast for a square kilometre, not a rain sensor on the
  terrace.** A shower can arrive before the forecast says so, or miss the
  house. For an awning, wind is the bigger risk and is not covered here.
- **The place is sent to GeoSphere** with every request (every 5 minutes),
  along with the Pi's public address like any web request.
- **It needs the internet.** Without an answer for 30 minutes both sensors
  become unavailable, and an unavailable sensor triggers nothing: the awning
  stays where it is. The device-offline alert reports it as `weather.geosphere`.
- The hub must be allowed to reach `dataset.api.hub.geosphere.at` on port 443.

## API

Default address `0.0.0.0:8080`.

| Route | Returns |
| --- | --- |
| `GET /health` | `ok` or `degraded` and why, uptime, version, `read_only`, entity and automation counts |
| `GET /status` | every connection and the database in detail, memory, the latest starts; see [Is it running well?](#is-it-running-well) |
| `GET /entities` | all entities, sorted by id |
| `GET /entities/{id}` | one entity |
| `GET /entities/{id}/history?from=&to=&limit=` | state changes, oldest first |
| `GET /commands?limit=` | audit log of command attempts, newest first |
| `GET /automations` | each automation, how often and when it last fired |
| `GET /rooms` | entities grouped into rooms, as the dashboard shows them, and `groups` of covers it moves together |
| `GET /notifications?limit=` | notifications, newest first; `picture` ids only with the token |
| `GET /pictures/{id}` | the JPEG that came with a notification; no token, the id is the secret |
| `GET /push/key` | whether Web Push is on, and the public key to subscribe with |
| `GET /cameras` | cameras with live video, and how many lenses each has |
| `GET /cameras/<id>/<lens>/live` | live video over a WebSocket (H.265 or H.264 in MP4); `?size=small` for the small picture. The first message must be `{"token": "..."}` |
| `GET /recordings?limit=<n>` | recorded video, newest first; needs the token |
| `GET /recordings/<id>/<lens>.mp4` | one of them, also in parts (`Range`) |
| `GET /ws` | WebSocket: a snapshot, then every change |
| `GET /` | the dashboard |
| `POST /entities/{id}/command` | sends a command; needs the bearer token |
| `POST /push/subscriptions` | stores a browser's push subscription; needs the token |
| `DELETE /push/subscriptions` | removes one (`{"endpoint": "..."}`); needs the token |
| `POST /push/test` | raises a test notification; needs the token |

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

Reading needs no authentication, except for camera pictures. Keep the API on
your LAN or behind Tailscale.

**The home network may look, but not touch.** The hub accepts the API token
only through `tailscale serve` (see [Notifications](#notifications)) and from
programs on its own machine. Over `http://<pi>:8080` everything that needs the
token, so commands, live video and managing notifications, is refused with
`403`, code `tailscale_only`, even with the right token: there it would travel
readable through the network. `control` in `GET /health` says which side a
client is on. Tailscale Funnel and other reverse proxies on the machine that
send `X-Forwarded-For` count as outside; one that does not send it would open
the hub to everyone it serves. If other machines on the network have to send
commands without Tailscale:

```toml
[api]
control_from = "anywhere"   # default: "tailscale"
```

So that a website open in your browser cannot read the hub, it answers only
to names that cannot belong to a website: addresses, names without a dot,
`.local`, `.lan`, `.internal`, `.home.arpa` and Tailscale's `.ts.net`. For
any other name (`403`, code `unknown_host`), for example a FRITZ!Box's or a
reverse proxy's, add it to the config:

```toml
[api]
allowed_hosts = ["pi.fritz.box"]
```

`/ws` additionally refuses browsers that come from another page, and takes at
most 64 clients.

## Commands

An entity that can be controlled lists what it accepts in `commands`:

| Entity | Commands |
| --- | --- |
| Shelly switch | `turn_on`, `turn_off`, `toggle` |
| Shelly cover | `open`, `close`, `stop`, and `set_position` once calibrated |
| Zigbee switch or fan | `turn_on`, `turn_off`, `toggle` |
| Light, Shelly or Zigbee | the same, and `set_brightness` with `brightness` in percent (1 to 100) if it can be dimmed |
| Zigbee cover | `open`, `close`, `stop`, `set_position`, as far as the device allows |
| Zigbee thermostat, its target temperature | `set_temperature` with `temperature` in °C |
| Zigbee lock | `lock`, `unlock`; `unlock` not from an automation |
| Internet radio | `turn_on`, `turn_off`, `toggle`, `play` with optional `preset` and `volume` |
| Its volume | `set_volume` with `volume` in percent |
| Its source | `set_source` with `input`: `internet_radio` or `spotify` |

```sh
# on the Pi; from elsewhere use the https address of `tailscale serve`
curl -X POST http://localhost:8080/entities/shelly.shelly1pmg4-aabbccddeeff.switch_0/command \
  -H "Authorization: Bearer $CASITA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action": "turn_on"}'
# a cover: -d '{"action": "set_position", "position": 40}'   (0 closed, 100 open)
# a radio: -d '{"action": "play", "preset": 1, "volume": 60}'
```

| Status | `code` | Meaning |
| --- | --- | --- |
| 200 | | the device accepted the command |
| 401 | | missing or wrong token |
| 403 | `read_only` | the hub is read-only |
| 403 | `tailscale_only` | the token is not accepted from here; use the Tailscale address |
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
`set_position`, `preset` and `volume` for `play`, optional `delay` before this step. Steps run in order; a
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

## Dashboard

Open `http://<hub>:8080/` in a browser. The dashboard is part of the binary:
plain HTML, CSS and JavaScript, no external files, so it also works when the
internet is down.

- **Home** shows the devices by room. Tap a switch to toggle it; what is on
  has a green background. Covers have open, stop, close and a position
  slider if the device is calibrated, and a small window shows how far down
  they are. Tap an underlined number to see its history (24 hours or 7
  days). The dashboard always shows what the device reported, never what
  was merely requested: after a tap it says "Warte auf das Gerät" until the
  report arrives. On phones and tablets a bar at the top jumps to a room; a
  green dot marks the rooms where something is on.
- **Cameras** ("Kameras") shows live pictures and, below them, what was
  recorded while a person was there; the tab is only there if a camera has
  live pictures. See the section on cameras above.
- **Messages** ("Meldungen") lists what the hub has notified about, with
  pictures and recordings. The tab counts what is new since this browser last showed them.
- **More** ("Mehr") leads to the automations with their last run, the command
  log and the settings (API token, app, notifications on this device), and shows
  the hub's state.

A smoke, gas or water alarm is named at the top of every view.

While `read_only = true` the switches, buttons and sliders show their state
but cannot be used; "Mehr" names the mode.

Without a token the dashboard only shows, and leaves out camera pictures. To
control devices, open the dashboard on its Tailscale address and enter the
value of `CASITA_API_TOKEN` once under Settings ("Mehr", then
"Einstellungen"); it is kept in that browser's local storage. On the plain home
network address the dashboard only shows, and neither asks for the token nor
sends it.

Rooms come from the config file:

```toml
[[room]]
name = "Bathroom"
members = ["z2m.0x00124b00aabbccdd", "shelly.shelly1pmg4-aabbccddeeff.switch_0"]

[dashboard]
hidden = ["*.linkquality", "*.voltage"]
```

A member is a device (`<adapter>.<device>`, with all its values) or a single
entity; naming an entity wins over naming its device. Rooms appear in file
order, everything unassigned under "Other". `hidden` takes a device, an
entity or `*.<key>` for one value on every device. Ids are shown by
`GET /entities`.

**One control for several shutters**, for example a whole floor:

```toml
[[group]]
name = "1. Stock"
members = ["shelly.shelly2pmg4-aabbccddeeff", "somfy.somfy.shade_1", "somfy.somfy.shade_2"]
```

Each group appears at the top of the dashboard with open, stop and close, and
says how many of its covers are closed. A member is a single cover or a device
(all its covers; `somfy.somfy` would be every shade of the bridge, awnings
included). A cover may be in several groups and keeps its own tile in its room.
Every cover gets its own command, so one that cannot be reached does not hold
up the others; the dashboard names it. This lists the covers the hub knows:

```sh
curl -s localhost:8080/entities | jq -r '.[] | select(.kind == "cover") | "\(.id)  \(.name)"'
```

### As an app

The dashboard can be installed on a phone or computer, with its own icon
and window. Browsers allow that only over HTTPS: with Tailscale on the Pi,
`sudo tailscale serve --bg 8080` gives it an address that works (see step 4
under [Notifications](#notifications)). Open that address, then:

- **Android, Chrome or Edge:** More, Settings, "App installieren".
- **iPhone or iPad:** in Safari "Teilen", then "Zum Home-Bildschirm".

The app opens from the device, also when the hub cannot be reached; it then
says so and connects as soon as the hub answers. It shows no old values.
After an update of the hub it renews itself while nobody is using it: in the
background, or after a minute without a touch.

## Notifications

An automation can raise a notification:

```toml
[[automation]]
name = "Humidity warning"
trigger = { entity = "z2m.0x00124b00aabbccdd.humidity", above = 80, for = "10m" }
action = [{ notify = "{name} is at {value} %", title = "Bathroom" }]
```

`{value}` and `{name}` are the trigger entity's current value and name
(not available with a time trigger). `title` defaults to "casita". `delay`
works as for other actions, and both kinds can be mixed in one rule.
Notifications are sent while `read_only = true` too: they touch no device,
which makes them a good first test of a rule.

Every notification is stored and listed under Messages in the dashboard.
To also get it on your phone, Web Push must be set up. This is the one part
of casita that is not local: messages travel through the push service of
the browser's vendor (Google, Apple, Mozilla, Microsoft). They are
end-to-end encrypted; the service sees only that the hub sent something.
Without internet they do not arrive.

1. **Key.** `casita --generate-vapid-key` prints a key; put it in
   `CASITA_VAPID_PRIVATE_KEY` (`install.sh` has written
   one to `/etc/casita/casita.env`; remove the `#` in front of it once the
   contact below is set). Never change it afterwards, or every device has to
   turn notifications on again.
2. **Contact.** Push services want a way to reach whoever runs the sender:

   ```toml
   [notifications]
   contact = "mailto:you@example.com"
   ```

   It is sent to them with every message.
3. **Token.** `CASITA_API_TOKEN` must be set (also on a read-only hub) and
   entered in the dashboard's Settings.
4. **HTTPS.** Browsers allow push only on HTTPS pages. The hub itself
   speaks plain HTTP; with Tailscale on the Pi,

   ```sh
   sudo tailscale serve --bg 8080
   ```

   gives it an address like `https://pi.your-tailnet.ts.net` with a real
   certificate (HTTPS certificates must be enabled for the tailnet).
5. **On each device** open that address, go to More, Settings and choose "Turn on
   notifications", then "Send test notification". On an iPhone or iPad
   (iOS 16.4 or later) first add the dashboard to the Home Screen and open
   it from there; Safari offers no push in a normal tab.

The hub only sends to the known push services (`fcm.googleapis.com`,
`*.push.apple.com`, `updates.push.services.mozilla.com`,
`*.notify.windows.com`); the Pi needs outbound HTTPS to them. A
subscription the service reports as gone is removed; other failures are
retried three times and then logged.

### Device-offline alerts

```toml
[alerts]
offline_after = "15m"
ignore = ["shelly.shelly1pmg4-aabbccddeeff"]   # devices or single entities
```

With `offline_after` set (10 seconds to 24 hours) the hub raises a
notification when a device has been unreachable for that long, and another
when it is back. Without it there are none.

- A device is everything sharing `<adapter>.<device>`. It is offline while
  none of its values is available; `ignore` takes a value out of that
  count, or a whole device out of the alerts.
- Devices that cross the limit together share one notification, so a
  stopped broker or a power cut is one message, not twenty.
- An outage shorter than `offline_after` says nothing.
- After a restart of the hub the wait starts again, and a device that was
  reported offline before the restart is reported once more.
- A device the hub has never received a value from is not reported.
- What "unreachable" means depends on the adapter. A Shelly is noticed
  within a minute. A battery Zigbee sensor is only marked offline by
  Zigbee2MQTT's availability feature, by default after 25 hours of silence.
  Somfy shades follow their bridge; the motors themselves cannot be seen.
- The hub cannot report its own death. If the Pi is off, nothing is sent.

## Going live

1. Run with `read_only = true` and watch the dry-run lines for a few days.
2. Remove the same automations from Home Assistant; a rule should live in
   one hub only.
3. Set `CASITA_API_TOKEN` (`install.sh` generates one in
   `/etc/casita/casita.env`) and
   `read_only = false`, then restart. The hub refuses to start writable
   without a token. Enter it in the dashboard on its HTTPS address (see
   [Notifications](#notifications)); on the plain `http://` address the hub
   does not accept it. If it was ever entered there, make a new one: it
   travelled readable through your network.
4. Try one command from the dashboard (or with `curl`) and check the
   command log.

## History

State and availability changes go to a SQLite file (`history.path`) in WAL
mode. Rows older than `history.retention_days` are deleted hourly. After a
restart, entities come back with their last known value, marked unavailable
until their device is heard from again.

## Is it running well?

The dashboard's settings show since when the hub runs, what is not working
right now, and how often it ended without being asked to. More detail:

```sh
curl localhost:8080/health   # one answer: ok or degraded
curl localhost:8080/status   # everything
```

`/health` says `degraded`, with the reason under `problems`, while the
database or a recording cannot be written or the MQTT broker, Zigbee2MQTT,
the Somfy bridge or the weather service is away. It still answers `200`: the hub
itself works, and a restart would not help. A single device that is away
does not count; [device-offline alerts](#device-offline-alerts) are for that.

`/status` lists under `parts` what the hub is connected to, including each
Shelly, radio and camera:

| Field | Meaning |
| --- | --- |
| `state`, `since` | `up`, `down` or `starting` (nothing heard yet), and since when |
| `interruptions` | how often it went from up to down since the hub started |
| `last_problem` | the last error and its time, also after it has recovered |
| `lost` | changes, log entries or notifications that could not be stored |
| `minor` | true if it does not make the hub `degraded` |

`runs` lists the latest 20 starts, which survive a restart. `outcome` is
`running`, `stopped` (on request), `failed` (with the error in `failure`) or
`lost`: killed, crashed or without power, and `last_alive` says when, to the
minute. `memory_bytes` and `open_files` should settle within a day; if they
keep growing for days, that is a bug.

## Try it without devices

```sh
cargo run -p hub-bin --example simulator   # prints a config, keep it running
cargo run -p hub-bin -- --config sim.toml  # with the printed config saved as sim.toml
curl localhost:8080/entities             # or open http://localhost:8080/
```

The simulator is an MQTT broker with a pretend Zigbee2MQTT bridge, plus a
pretend ESPSomfy-RTS bridge with two shades and one fake Shelly Plus 1PM.
Humidity rises and falls, and the printed config has rooms and two
automations that switch the Shelly with it and raise a notification. The
pretend Zigbee plug and blind and the two Somfy shades answer commands. The
simulator prints every
command it receives (`COMMAND ...`); with `read_only = true` there are none.
To see real commands, set `read_only = false` and start the hub with
`CASITA_API_TOKEN=some-long-token-here`.

## Recording real payloads

```sh
casita --config casita.toml --record ./recorded
```

appends every raw inbound device message to `./recorded/<adapter>.jsonl`.
These captures are what the test fixtures should be built from. They hold no
passwords but are private (home coordinates, Wi-Fi name, addresses, when
someone was at the door): replace such values before publishing any of it.
From the Somfy bridge the remotes' addresses and rolling codes are left out:
with them a motor could be controlled by someone else.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The same three checks run in GitHub Actions on every pull request and on
`main` (`.github/workflows/ci.yml`).
