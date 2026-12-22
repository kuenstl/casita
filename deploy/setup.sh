#!/bin/sh
# One-time setup: generates MQTT passwords, writes .env and Mosquitto's
# password file, and seeds the Zigbee2MQTT config. Safe to run again; it
# never overwrites existing files, and adds to .env only what is missing.
set -eu
cd "$(dirname "$0")/.."

random() { head -c 18 /dev/urandom | base64 | tr -d '/+=' | head -c 24; }
# A P-256 private key as 32 bytes in base64url: bytes 8 to 39 of the DER
# form openssl writes.
vapid_key() {
    openssl ecparam -name prime256v1 -genkey -noout -outform DER \
        | tail -c +8 | head -c 32 | base64 | tr '+/' '-_' | tr -d '=\n'
}

if [ ! -f .env ]; then
    umask 077
    cat > .env <<ENV
# Written by deploy/setup.sh. Not in git.
TZ=Europe/Vienna
# Your Zigbee dongle: ls /dev/serial/by-id/
ZIGBEE_DEVICE=/dev/serial/by-id/CHANGE-ME
CASITA_MQTT_PASSWORD=$(random)
Z2M_MQTT_PASSWORD=$(random)
# For Home Assistant's MQTT integration (user: homeassistant).
HA_MQTT_PASSWORD=$(random)
# For an ESPSomfy-RTS bridge (user: somfy), if you have Somfy RTS shades.
SOMFY_MQTT_PASSWORD=$(random)
# Only if your Shelly devices have a password set.
CASITA_SHELLY_PASSWORD=
CASITA_RADIO_PIN=
# Only with a [[camera]] in deploy/casita.toml.
CASITA_CAMERA_PASSWORD=
# Bearer token for the dashboard and API: needed to send commands (required
# once read_only = false in deploy/casita.toml) and to turn on notifications.
CASITA_API_TOKEN=$(random)
# Identifies this hub to the browser push services (Web Push). Keep it:
# with a new key every phone has to turn notifications on again.
CASITA_VAPID_PRIVATE_KEY=$(vapid_key)
ENV
    echo "wrote .env (set ZIGBEE_DEVICE in it)"
fi
# Not in .env files written by earlier versions of this script.
if ! grep -q '^Z2M_FRONTEND_TOKEN=.' .env; then
    # The empty line: an edited file may not end with a line break.
    cat >> .env <<ENV

# Login for the Zigbee2MQTT frontend on port 8081.
Z2M_FRONTEND_TOKEN=$(random)
ENV
    echo "added Z2M_FRONTEND_TOKEN to .env (the login for port 8081)"
fi
. ./.env

if [ ! -f deploy/mosquitto/passwd ]; then
    docker run --rm -v "$PWD/deploy/mosquitto:/mosquitto/config" eclipse-mosquitto:2 sh -c "
        mosquitto_passwd -b -c /mosquitto/config/passwd casita '$CASITA_MQTT_PASSWORD' &&
        mosquitto_passwd -b /mosquitto/config/passwd zigbee2mqtt '$Z2M_MQTT_PASSWORD' &&
        mosquitto_passwd -b /mosquitto/config/passwd homeassistant '$HA_MQTT_PASSWORD' &&
        mosquitto_passwd -b /mosquitto/config/passwd somfy '$SOMFY_MQTT_PASSWORD' &&
        chown mosquitto:mosquitto /mosquitto/config/passwd && chmod 600 /mosquitto/config/passwd"
    echo "wrote deploy/mosquitto/passwd (users: casita, zigbee2mqtt, homeassistant, somfy)"
fi

if [ ! -f deploy/zigbee2mqtt/data/configuration.yaml ]; then
    mkdir -p deploy/zigbee2mqtt/data
    cp deploy/zigbee2mqtt/configuration.example.yaml deploy/zigbee2mqtt/data/configuration.yaml
    echo "wrote deploy/zigbee2mqtt/data/configuration.yaml (check serial.adapter)"
fi
