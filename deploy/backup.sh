#!/bin/sh
# Makes a backup: settings, passwords, history and the Zigbee network.
# Installed as /usr/local/sbin/casita-backup and run every night by
# casita-backup.timer. Recordings are not in it.
#
# How it went is left in /var/lib/casita-backup/status, for the dashboard.
set -eu
umask 077

BACKUP_DIR=
BACKUP_KEEP=14
# shellcheck disable=SC1091 # only there once installed
[ ! -f /etc/casita/backup.env ] || . /etc/casita/backup.env

DATA=/var/lib/casita
OWN=/var/lib/casita-backup

status() {
    echo "$1" > "$OWN/status.new"
    chmod 644 "$OWN/status.new"
    mv "$OWN/status.new" "$OWN/status"
}
problem='Unerwarteter Fehler, siehe: journalctl -u casita-backup'
finished() {
    code=$?
    rm -rf "$OWN/work"
    [ -z "$BACKUP_DIR" ] || rm -f "$BACKUP_DIR"/casita-*.tar.gz.new
    [ "$code" = 0 ] || status "failed $(date +%s) $problem"
    exit "$code"
}
fail() { problem=$1; echo "error: $1" >&2; exit 1; }

install -d -m 755 "$OWN"
trap finished EXIT
trap 'exit 1' HUP INT TERM

if [ -n "$BACKUP_DIR" ]; then
    [ -d "$BACKUP_DIR" ] || fail "Den Ordner $BACKUP_DIR gibt es nicht."
    # An empty mount point is a folder on the very disk that may break.
    [ "$(stat -c %d "$BACKUP_DIR")" != "$(stat -c %d "$DATA")" ] ||
        fail "$BACKUP_DIR liegt auf derselben Karte wie der Hub. Ist das andere Laufwerk eingesteckt?"
else
    BACKUP_DIR=/var/backups/casita
    install -d -m 700 "$BACKUP_DIR"
    echo "note: the backup is on the hub's own disk; set BACKUP_DIR in /etc/casita/backup.env"
fi

rm -rf "$OWN/work"
install -d -m 700 "$OWN/work"
# The hub's own account copies the database, as it must own the files that
# SQLite puts next to it.
install -d -m 700 -o casita -g casita "$OWN/work/db"
chmod 711 "$OWN/work"
if [ -f "$DATA/casita.db" ]; then
    runuser -u casita -- casita --copy-database "$DATA/casita.db" "$OWN/work/db/casita.db" ||
        fail 'Die Datenbank ließ sich nicht kopieren.'
fi

name=casita-$(date +%F).tar.gz
set -- etc/casita
for file in etc/mosquitto/casita.acl etc/mosquitto/casita.passwd etc/mosquitto/conf.d/casita.conf \
    var/lib/casita/camera-keys var/lib/zigbee2mqtt; do
    [ ! -e "/$file" ] || set -- "$@" "$file"
done
# As if the copy lay where the database does.
tar -czf "$BACKUP_DIR/$name.new" --exclude='var/lib/zigbee2mqtt/log' \
    --transform='s|^var/lib/casita-backup/work/db/|var/lib/casita/|' \
    -C / "$@" "${OWN#/}/work/db/casita.db" ||
    fail "$BACKUP_DIR lässt sich nicht beschreiben. Ist dort noch Platz?"
tar -tzf "$BACKUP_DIR/$name.new" > /dev/null || fail 'Die Sicherung ist nicht lesbar.'
sync "$BACKUP_DIR/$name.new"
mv "$BACKUP_DIR/$name.new" "$BACKUP_DIR/$name"

# The names sort by date.
find "$BACKUP_DIR" -maxdepth 1 -name 'casita-????-??-??.tar.gz' | sort -r |
    tail -n "+$((BACKUP_KEEP + 1))" | while read -r old; do rm -f "$old"; done

status "ok $(date +%s)"
echo "wrote $BACKUP_DIR/$name ($(du -h "$BACKUP_DIR/$name" | cut -f1))"
