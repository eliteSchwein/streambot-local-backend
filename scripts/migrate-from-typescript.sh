#!/bin/bash
# Moves an existing TypeScript Streambot ("stream-overlord") install over to the Rust backend:
#  - stops and removes its systemd user service
#  - converts its .env.conf to ~/.config/streambot/backend.env
#  - backs up ~/.config/streambot (without the large asset folders)
#  - removes the old NeoPixel daemon and the old sudo/polkit rules (install.sh writes the new ones)
# The shared data in ~/.config/streambot (macros, assets, settings, integrations.json) and the
# PostgreSQL database are used as they are. The old checkout is left in place.
#
# Usage: ./migrate-from-typescript.sh [--yes] [--source=/path/to/stream-overlord]
# Safe to run again: without a TypeScript install it does nothing.
set -euo pipefail

SCRIPTPATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
. "$SCRIPTPATH/lib.sh"

SOURCE_DIR=""

for ARGUMENT in "$@"; do
  KEY="${ARGUMENT%%=*}"
  VALUE="${ARGUMENT#*=}"
  [[ "$ARGUMENT" != *=* ]] && VALUE=""

  case "$KEY" in
    --yes | -y) ASSUME_YES=1 ;;
    --source) SOURCE_DIR="$VALUE" ;;
  esac
done

require_regular_user

CONFIG_DIR="$HOME/.config/streambot"
BACKEND_ENV="$CONFIG_DIR/backend.env"
USER_UNIT_DIR="$HOME/.config/systemd/user"

# The legacy user services are called stream-overlord, optionally with a suffix.
legacy_units() {
  compgen -G "$USER_UNIT_DIR/stream-overlord*.service" >/dev/null || return 0
  for unit in "$USER_UNIT_DIR"/stream-overlord*.service; do
    basename "$unit"
  done
}

# The directory a legacy unit runs in (%h is the home directory).
unit_working_directory() {
  sed -n 's/^WorkingDirectory=//p' "$USER_UNIT_DIR/$1" | head -n1 | sed "s#%h#$HOME#g"
}

find_source() {
  [[ -n "$SOURCE_DIR" ]] && return 0

  local unit directory
  for unit in $(legacy_units); do
    directory="$(unit_working_directory "$unit")"
    if [[ -f "$directory/.env.conf" ]]; then
      SOURCE_DIR="$directory"
      return 0
    fi
  done

  [[ -f "$HOME/stream-overlord/.env.conf" ]] && SOURCE_DIR="$HOME/stream-overlord"
  return 0
}

find_source
UNITS="$(legacy_units)"

MARKER="$CONFIG_DIR/.migrated-from-typescript"

if [[ -z "$UNITS" && ( -z "$SOURCE_DIR" || -e "$MARKER" ) ]]; then
  ok_msg "No TypeScript Streambot install found, nothing to migrate."
  exit 0
fi

title_msg "TypeScript Streambot install found."
[[ -n "$SOURCE_DIR" ]] && echo "  Checkout:  $SOURCE_DIR"
[[ -n "$UNITS" ]] && echo "  Services:  $(echo "$UNITS" | tr '\n' ' ')"
echo "  Config:    $CONFIG_DIR (kept)"
echo

if ! ask_yes_no "Migrate it to the Rust backend? The old service will be stopped and removed" y; then
  warn_msg "Migration skipped. The old and the new backend use the same ports and cannot run together."
  exit 2
fi

backup_config() {
  status_msg "Back up $CONFIG_DIR"

  [[ -d "$CONFIG_DIR" ]] || { echo "No config directory yet."; return 0; }

  local archive="$HOME/streambot-config-backup-$(date +%Y%m%d-%H%M%S).tar.gz"
  tar -czf "$archive" -C "$(dirname "$CONFIG_DIR")" \
    --exclude=streambot/assets --exclude=streambot/compressed_assets "$(basename "$CONFIG_DIR")"
  chmod 600 "$archive"
  ok_msg "Backup written to $archive (assets are not included)"
}

stop_legacy_services() {
  status_msg "Stop the TypeScript backend"

  local unit
  for unit in $UNITS; do
    systemctl --user disable --now "$unit" 2>/dev/null || true
    rm -f "$USER_UNIT_DIR/$unit"
    ok_msg "Removed user service $unit"
  done
  systemctl --user daemon-reload 2>/dev/null || true
}

convert_config() {
  status_msg "Convert the configuration"

  local source="$SOURCE_DIR/.env.conf"
  if [[ ! -f "$source" ]]; then
    warn_msg "No .env.conf found, the backend starts with its defaults."
    return 0
  fi

  mkdir -p "$CONFIG_DIR"
  local target="$BACKEND_ENV"
  if [[ -e "$BACKEND_ENV" ]]; then
    target="$BACKEND_ENV.from-typescript"
    warn_msg "$BACKEND_ENV exists already and stays as it is; the converted file is $target"
  fi

  python3 -I - "$source" "$target" <<'PYTHON'
import re
import sys

source, target = sys.argv[1], sys.argv[2]

# Keys the Rust backend has no use for. Twitch login runs through the cloud, so the secret is not copied.
UNUSED = {("twitch", "client_secret"), ("twitch", "channels")}

# TypeScript section -> (key, Rust section, Rust key)
RENAMED = {
    ("websocket", "port"): ("server", "wsport"),
    ("webserver", "port"): ("server", "restport"),
}

sections = {}
order = []
dropped = []
section = ""

for raw in open(source, encoding="utf-8"):
    line = raw.rstrip("\n")
    stripped = line.strip()
    if not stripped or stripped.startswith(("#", ";")):
        continue
    header = re.fullmatch(r"\[(.+)\]", stripped)
    if header:
        section = header.group(1).strip().lower()
        if section not in sections:
            sections[section] = []
            order.append(section)
        continue
    # YAML-style list entries ("- name") have no key; the Rust backend does not read them from the .env.
    if stripped.startswith("- ") or ":" not in stripped:
        dropped.append(f"[{section}] list entry")
        continue
    key, _, value = stripped.partition(":")
    key, value = key.strip().lower(), value.strip()
    if (section, key) in UNUSED:
        continue
    sections.setdefault(section, [])
    if section not in order:
        order.append(section)
    sections[section].append((key, value))

def put(name, key, value):
    if name not in sections:
        sections[name] = []
        order.append(name)
    sections[name] = [(k, v) for k, v in sections[name] if k != key] + [(key, value)]

for (old_section, old_key), (new_section, new_key) in RENAMED.items():
    entries = dict(sections.pop(old_section, []))
    if old_section in order:
        order.remove(old_section)
    if old_key in entries:
        put(new_section, new_key, entries[old_key])

redis = dict(sections.pop("redis", []))
if "redis" in order:
    order.remove("redis")
if redis:
    host, port = redis.get("host", "localhost").strip("'\""), redis.get("port", "6379").strip("'\"")
    put("cache", "backend", "redis")
    put("cache", "redis_url", f"redis://{host}:{port}/")

with open(target, "w", encoding="utf-8") as out:
    out.write("# Converted from the TypeScript backend's .env.conf by migrate-from-typescript.sh.\n")
    out.write("# Twitch authentication now runs through the cloud, so client_secret and channels were left out.\n")
    for name in order:
        if name == "" and not sections[name]:
            continue
        out.write(f"\n[{name}]\n" if name else "\n")
        for key, value in sections[name]:
            out.write(f"{key}: {value}\n")

if dropped:
    print("Skipped entries the Rust backend does not read from the .env: " + ", ".join(sorted(set(dropped))))
PYTHON
  chmod 600 "$target"
  ok_msg "Wrote $target"
}

# The TypeScript backend drove NeoPixels through a root daemon; the Rust backend talks to the kernel device itself.
remove_old_neopixel_daemon() {
  if ! systemctl list-unit-files stream-overlord-neopixel.service 2>/dev/null | grep -q stream-overlord-neopixel; then
    return 0
  fi

  status_msg "Remove the old NeoPixel daemon"

  sudo systemctl disable --now stream-overlord-neopixel.service || true
  sudo rm -f /etc/systemd/system/stream-overlord-neopixel.service /usr/local/bin/stream-overlord-neopixel
  sudo systemctl daemon-reload
  ok_msg "Removed stream-overlord-neopixel.service (the Python venv in ~/neopixel-venv can be deleted)"
}

remove_old_rules() {
  status_msg "Remove the old sudo and polkit rules"

  sudo rm -f /etc/sudoers.d/stream-overlord-systemctl-restart /etc/polkit-1/rules.d/49-stream-overlord-power.rules
  ok_msg "Old rules removed (install.sh writes the new ones)"
}

backup_config
stop_legacy_services
convert_config
remove_old_neopixel_daemon
remove_old_rules
mkdir -p "$CONFIG_DIR" && date -Iseconds > "$MARKER"

echo
ok_msg "Migration finished."
[[ -n "$SOURCE_DIR" ]] && echo "  The old checkout is still at $SOURCE_DIR. Delete it once the new backend works for you."
echo "  Twitch login now goes through the cloud: connect your account there if it is not connected yet."
echo "  Node.js is no longer needed by the backend; it can be removed with: sudo apt-get purge nodejs"
