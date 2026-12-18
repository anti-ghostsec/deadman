#!/bin/sh
# Run as root on each machine (VPS and home): sh install.sh
set -eu
here=$(cd "$(dirname "$0")" && pwd)
id deadman >/dev/null 2>&1 || useradd --system --home /var/lib/deadman --shell /usr/sbin/nologin deadman
install -m 0755 "$here/deadman" /usr/local/bin/deadman
install -d -m 0750 -o root -g deadman /etc/deadman /etc/deadman/messages
[ -f /etc/deadman/config.toml ] || install -m 0640 -o root -g deadman "$here/config.example.toml" /etc/deadman/config.toml
for f in dm-all.txt matrix-room.txt email.txt; do
  [ -f /etc/deadman/messages/$f ] || install -m 0640 -o root -g deadman "$here/messages/$f" /etc/deadman/messages/$f
done
install -m 0644 "$here/deadman.service" "$here/deadman.timer" /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now deadman.timer
echo "Installed. Edit /etc/deadman/config.toml and the files in /etc/deadman/messages,"
echo "put the access tokens and the SMTP password in /etc/deadman/ (paths as in config.toml),"
echo "then: sudo -u deadman deadman check"
