#!/bin/sh
# Installs or updates casita on Debian, Raspberry Pi OS or Ubuntu:
#
#   sudo ./deploy/install.sh
#   sudo ./deploy/install.sh --zigbee /dev/serial/by-id/...   # with Zigbee
#   sudo ./deploy/install.sh --restore casita-2026-12-31.tar.gz
#
# In a download from the releases page the program is included; in a copy of
# the repository, run `cargo build --release --locked` first.
#
# Safe to run again: programs and services are renewed; configuration,
# passwords and data are only created where they are missing. What an earlier
# installation with Docker left in this folder is taken over (see README.md).
set -eu
umask 022
cd "$(dirname "$0")/.."

# Zigbee2MQTT, and the Node.js that runs it if the system has none or one
# that is too old. The checksums are from https://nodejs.org/dist/.
Z2M_VERSION=2.14.4
NODE_VERSION=v24.24.0
NODE_SHA256_arm64=1d72b6c0f94bed300f455af7a57c373b1b899cf6768c51176b336a200db5de31
NODE_SHA256_x64=e18f625c59096773a08eabc889e41a9b44a265478ca3ad36441b66f8216dde17

ETC=/etc/casita
DATA=/var/lib/casita
Z2M=/opt/zigbee2mqtt
Z2M_DATA=/var/lib/zigbee2mqtt

say() { echo "== $*"; }
fail() { echo "error: $*" >&2; exit 1; }

dongle=
[ ! -f "$ETC/zigbee2mqtt.env" ] ||
    dongle=$(sed -n 's/^ZIGBEE2MQTT_CONFIG_SERIAL_PORT=//p' "$ETC/zigbee2mqtt.env")
backup=
while [ $# -gt 0 ]; do
    case $1 in
        --restore) [ $# -ge 2 ] || fail "--restore needs a backup, casita-....tar.gz"
            backup=$2; shift 2 ;;
        --zigbee) [ $# -ge 2 ] || fail "--zigbee needs the dongle: ls /dev/serial/by-id/"
            dongle=$2; shift 2 ;;
        *) fail "unknown argument $1" ;;
    esac
done

[ "$(id -u)" = 0 ] || fail "run it with sudo"
[ -d /run/systemd/system ] || fail "this system does not use systemd"
program=casita
[ -f "$program" ] || program=target/release/casita
[ -f "$program" ] || fail "build it first, without sudo: cargo build --release --locked"
"./$program" --version > /dev/null ||
    fail "$program does not run on this system ($(uname -m)); it needs 64 bit and Debian 12 or newer"
if [ -n "$backup" ]; then
    # It holds passwords and is unpacked by root: only a backup of ours.
    tar -tzf "$backup" 2> /dev/null | grep -qx 'etc/casita/casita.toml' ||
        fail "$backup is no backup of casita"
    ! tar -tzf "$backup" | grep -qvE '^(etc/(casita|mosquitto)|var/lib/(casita|zigbee2mqtt))/' ||
        fail "$backup holds more than a backup of casita does"
    [ ! -e "$ETC/casita.env" ] && [ ! -e "$DATA/casita.db" ] ||
        fail "casita is already installed here; a backup is only restored to a system without it"
    # A dongle named now replaces the one in the backup.
    [ -n "$dongle" ] || dongle=$(tar -xzOf "$backup" etc/casita/zigbee2mqtt.env 2> /dev/null |
        sed -n 's/^ZIGBEE2MQTT_CONFIG_SERIAL_PORT=//p')
fi
[ -z "$dongle" ] || [ -e "$dongle" ] || fail "there is no $dongle; see: ls /dev/serial/by-id/"
for name in casita mosquitto zigbee2mqtt; do
    if command -v docker > /dev/null &&
        docker ps --format '{{.Names}}' 2> /dev/null | grep -q "^casita-$name-1\$"; then
        fail "the Docker container casita-$name-1 still runs; see \"Coming from Docker\" in README.md"
    fi
done

random() { head -c 18 /dev/urandom | base64 | tr -d '/+=\n'; }
# A value from the .env file of an installation with Docker, or else $2.
kept() {
    value=
    [ ! -f .env ] || value=$(sed -n "s/^$1=//p" .env | tail -n 1)
    echo "${value:-$2}"
}
# Creates a file that only root may read, with what comes on stdin.
secret() { (umask 077 && cat > "$1.new" && mv "$1.new" "$1"); }
account() {
    getent passwd "$1" > /dev/null ||
        useradd --system --user-group --home-dir "$2" --shell /usr/sbin/nologin "$1"
}

say "packages"
packages=ffmpeg
[ -z "$dongle" ] || packages="$packages mosquitto git make g++ libsystemd-dev curl xz-utils ca-certificates"
missing=
for package in $packages; do
    dpkg -s "$package" 2> /dev/null | grep -q '^Status: .* installed$' || missing="$missing $package"
done
if [ -n "$missing" ]; then
    apt-get update -q
    # shellcheck disable=SC2086 # several words
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends $missing
fi

say "casita"
account casita "$DATA"
if [ -n "$backup" ]; then
    # Owners go by name, so the accounts come first.
    [ -z "$dongle" ] || account zigbee2mqtt "$Z2M_DATA"
    tar -xzf "$backup" -C / --same-owner --no-overwrite-dir
    chown -R casita:casita "$DATA"
    [ ! -d "$Z2M_DATA" ] || chown -R zigbee2mqtt:zigbee2mqtt "$Z2M_DATA"
    echo "restored $backup"
fi
install -d -m 755 "$ETC"
install -d -m 700 -o casita -g casita "$DATA"
install -m 755 "$program" /usr/local/bin/casita.new
mv /usr/local/bin/casita.new /usr/local/bin/casita
if [ ! -f "$ETC/casita.toml" ]; then
    # Without Zigbee nothing needs the MQTT broker.
    if [ -n "$dongle" ]; then cat deploy/casita.toml
    else sed '/^# --- Zigbee/,/^# --- end/d' deploy/casita.toml
    fi | sed "s|\"/data/|\"$DATA/|" > "$ETC/casita.toml"
    echo "wrote $ETC/casita.toml"
elif [ -n "$dongle" ] && ! grep -q '^\[\(mqtt\|z2m\)\]' "$ETC/casita.toml"; then
    # Installed without Zigbee before.
    { echo; sed -n '/^# --- Zigbee/,/^# --- end/p' deploy/casita.toml; } >> "$ETC/casita.toml"
    echo "added [mqtt] and [z2m] to $ETC/casita.toml"
fi
if [ ! -f "$ETC/casita.env" ]; then
    # The hub does not start with a key and without a contact.
    off='#'
    ! grep -q '^contact *=' "$ETC/casita.toml" || off=
    secret "$ETC/casita.env" << ENV
# Written by deploy/install.sh. After a change: sudo systemctl restart casita
CASITA_MQTT_PASSWORD=$(kept CASITA_MQTT_PASSWORD "$(random)")
# Only if your Shelly devices have a password set.
CASITA_SHELLY_PASSWORD=$(kept CASITA_SHELLY_PASSWORD "")
CASITA_RADIO_PIN=$(kept CASITA_RADIO_PIN "")
# Only with a [[camera]] in casita.toml.
CASITA_CAMERA_PASSWORD=$(kept CASITA_CAMERA_PASSWORD "")
# Bearer token for the dashboard and API: needed to send commands (required
# once read_only = false in casita.toml) and to turn on notifications.
CASITA_API_TOKEN=$(kept CASITA_API_TOKEN "$(random)")
# Identifies this hub to the browser push services (Web Push). Keep it:
# with a new key every phone has to turn notifications on again. Remove the #
# in front, if there is one, once casita.toml has a [notifications] contact.
${off}CASITA_VAPID_PRIVATE_KEY=$(kept CASITA_VAPID_PRIVATE_KEY "$(casita --generate-vapid-key)")
ENV
    echo "wrote $ETC/casita.env"
fi
if [ -d casita-data ] && [ ! -e "$DATA/casita.db" ]; then
    cp -R casita-data/. "$DATA/"
    chown -R casita:casita "$DATA"
    echo "took over the history and recordings in casita-data"
fi
install -m 644 deploy/casita.service deploy/casita-backup.service deploy/casita-backup.timer \
    /etc/systemd/system/
install -m 755 deploy/backup.sh /usr/local/sbin/casita-backup
if [ ! -f "$ETC/backup.env" ]; then
    secret "$ETC/backup.env" << 'ENV'
# Every night a backup is made: settings, passwords, history and the Zigbee
# network. Put it on something other than the card the hub runs from, such
# as a USB stick or a share of your NAS that is mounted here. While this is
# empty, it goes to /var/backups/casita and is lost together with the card.
BACKUP_DIR=
# So many are kept.
BACKUP_KEEP=14
ENV
    echo "wrote $ETC/backup.env (say there where backups go)"
fi

if [ -n "$dongle" ]; then
    say "Mosquitto"
    others=$(grep -ls '^listener' /etc/mosquitto/mosquitto.conf /etc/mosquitto/conf.d/*.conf |
        grep -v '/casita\.conf$' || true)
    [ -z "$others" ] || fail "Mosquitto is already set up for something else ($others)"
    if [ ! -f "$ETC/zigbee2mqtt.env" ]; then
        secret "$ETC/zigbee2mqtt.env" << ENV
# Written by deploy/install.sh. These settings win over configuration.yaml.
# After a change: sudo systemctl restart zigbee2mqtt
ZIGBEE2MQTT_CONFIG_SERIAL_PORT=$dongle
ZIGBEE2MQTT_CONFIG_MQTT_SERVER=mqtt://127.0.0.1:1883
ZIGBEE2MQTT_CONFIG_MQTT_USER=zigbee2mqtt
ZIGBEE2MQTT_CONFIG_MQTT_PASSWORD=$(kept Z2M_MQTT_PASSWORD "$(random)")
ZIGBEE2MQTT_CONFIG_FRONTEND_PORT=8081
# Login for the frontend on port 8081.
ZIGBEE2MQTT_CONFIG_FRONTEND_AUTH_TOKEN=$(kept Z2M_FRONTEND_TOKEN "$(random)")
# Otherwise whoever reaches the frontend or the broker can upload JavaScript
# for Zigbee2MQTT to run.
ZIGBEE2MQTT_CONFIG_ADVANCED_ENABLE_EXTERNAL_JS=false
ENV
        echo "wrote $ETC/zigbee2mqtt.env"
    fi
    sed -i "s|^\(ZIGBEE2MQTT_CONFIG_SERIAL_PORT=\).*|\1$dongle|" "$ETC/zigbee2mqtt.env"
    if [ ! -f "$ETC/homeassistant.env" ]; then
        secret "$ETC/homeassistant.env" << ENV
# For Home Assistant's MQTT integration: broker 127.0.0.1, port 1883, user
# homeassistant.
HA_MQTT_PASSWORD=$(kept HA_MQTT_PASSWORD "$(random)")
ENV
        echo "wrote $ETC/homeassistant.env"
    fi
    if [ ! -f /etc/mosquitto/casita.passwd ]; then
        value() { sed -n "s/^$2=//p" "$ETC/$1.env"; }
        secret /etc/mosquitto/casita.passwd << PASSWORDS
casita:$(value casita CASITA_MQTT_PASSWORD)
zigbee2mqtt:$(value zigbee2mqtt ZIGBEE2MQTT_CONFIG_MQTT_PASSWORD)
homeassistant:$(value homeassistant HA_MQTT_PASSWORD)
PASSWORDS
        # Replaces the passwords by hashes.
        mosquitto_passwd -U /etc/mosquitto/casita.passwd
        chown root:mosquitto /etc/mosquitto/casita.passwd
        chmod 640 /etc/mosquitto/casita.passwd
    fi
    for file in acl:casita.acl casita.conf:conf.d/casita.conf; do
        if [ ! -f "/etc/mosquitto/${file#*:}" ]; then
            install -m 640 -g mosquitto "deploy/mosquitto/${file%%:*}" "/etc/mosquitto/${file#*:}"
        fi
    done
    systemctl enable -q mosquitto
    systemctl restart mosquitto

    say "Zigbee2MQTT $Z2M_VERSION (takes some minutes the first time)"
    account zigbee2mqtt "$Z2M_DATA"
    usermod -a -G dialout zigbee2mqtt
    install -d -m 700 -o zigbee2mqtt -g zigbee2mqtt "$Z2M_DATA"
    if [ ! -f "$Z2M_DATA/configuration.yaml" ]; then
        # With the network key and the paired devices, if there are any.
        if [ -f deploy/zigbee2mqtt/data/configuration.yaml ]; then
            cp -R deploy/zigbee2mqtt/data/. "$Z2M_DATA/"
            echo "took over the Zigbee network in deploy/zigbee2mqtt/data"
        else
            cp deploy/zigbee2mqtt/configuration.example.yaml "$Z2M_DATA/configuration.yaml"
            echo "wrote $Z2M_DATA/configuration.yaml (check serial.adapter)"
        fi
        chown -R zigbee2mqtt:zigbee2mqtt "$Z2M_DATA"
    fi

    node=$(command -v node || true)
    major=$([ -z "$node" ] || "$node" --version | sed 's/^v\([0-9]*\).*/\1/')
    case $major in
        22 | 24) node=$(readlink -f "$node") ;;
        *)
            case $(uname -m) in
                aarch64) arch=arm64 sum=$NODE_SHA256_arm64 ;;
                x86_64) arch=x64 sum=$NODE_SHA256_x64 ;;
                *) fail "install Node.js 22 or 24 first; there is none for $(uname -m) here" ;;
            esac
            home=/opt/node-$NODE_VERSION
            if [ ! -x "$home/bin/node" ]; then
                archive=$(mktemp)
                curl -fsSL -o "$archive" \
                    "https://nodejs.org/dist/$NODE_VERSION/node-$NODE_VERSION-linux-$arch.tar.xz"
                echo "$sum  $archive" | sha256sum -c - > /dev/null || fail "Node.js has the wrong checksum"
                rm -rf "$home.new" && mkdir "$home.new"
                tar -xJf "$archive" -C "$home.new" --strip-components=1 --no-same-owner
                rm -f "$archive" && mv "$home.new" "$home"
            fi
            node=$home/bin/node
            ;;
    esac
    if [ "$(cat "$Z2M/.casita-version" 2> /dev/null)" != "$Z2M_VERSION $node" ]; then
        # Built next to the running one, by its own account and not by root.
        rm -rf "$Z2M.new"
        install -d -o zigbee2mqtt -g zigbee2mqtt "$Z2M.new"
        # shellcheck disable=SC2016 # for the inner shell
        runuser -u zigbee2mqtt -- env -u XDG_CONFIG_HOME -u XDG_CACHE_HOME -u XDG_DATA_HOME \
            -u XDG_STATE_HOME HOME="$Z2M.new/.home" PATH="$(dirname "$node"):$PATH" \
            COREPACK_ENABLE_DOWNLOAD_PROMPT=0 CI=1 sh -euc '
                # This account may not enter the folder the script was started in.
                cd "$1"
                mkdir "$HOME"
                git clone -q --depth 1 -c advice.detachedHead=false --branch "$2" \
                    https://github.com/Koenkk/zigbee2mqtt.git app
                cd app
                corepack pnpm install --frozen-lockfile
                corepack pnpm run build
            ' sh "$Z2M.new" "$Z2M_VERSION"
        rm -rf "$Z2M.new/.home"
        echo "$Z2M_VERSION $node" > "$Z2M.new/.casita-version"
        chown -R root:root "$Z2M.new"
        systemctl stop zigbee2mqtt 2> /dev/null || true
        rm -rf "$Z2M" && mv "$Z2M.new" "$Z2M"
    fi
    sed "s|@NODE@|$node|" deploy/zigbee2mqtt.service > /etc/systemd/system/zigbee2mqtt.service
fi

say "start"
systemctl daemon-reload
if [ -n "$dongle" ]; then
    systemctl enable -q zigbee2mqtt
    # Its first start fails while the dongle or serial.adapter is wrong.
    systemctl restart zigbee2mqtt ||
        echo "Zigbee2MQTT does not start: sudo journalctl -u zigbee2mqtt -n 30"
fi
systemctl enable -q casita
systemctl enable -q --now casita-backup.timer
systemctl restart casita || true
for _ in 1 2 3 4 5 6 7 8 9 10; do
    # shellcheck disable=SC1091 # written above
    if (set -a && . "$ETC/casita.env" && casita --healthcheck --config "$ETC/casita.toml") 2> /dev/null; then
        echo "casita answers: http://$(hostname):8080"
        echo "Settings: $ETC/casita.toml. Log: journalctl -u casita -f"
        exit 0
    fi
    sleep 1
done
fail "casita does not answer: sudo journalctl -u casita -n 30"
