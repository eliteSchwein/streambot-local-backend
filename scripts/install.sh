#!/bin/bash
# Streambot backend installer for Debian 13 (Trixie) and Raspberry Pi OS based on it.
#
# Run it from a checkout, or without any checkout (see install-remote.sh):
#   curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash
#
# Options (also work through install-remote.sh):
#   --yes                  take the default answer of every question
#   --migrate/--no-migrate move an existing TypeScript install over (default: ask, yes)
#   --with-touch           also install the Streambot Touch kiosk (default: ask, no)
#   --no-touch
#
# Environment:
#   STREAMBOT_BACKEND_DEB  install this local .deb instead of the package from the APT repository
#   STREAMBOT_TOUCH_INSTALLER_URL  where the Touch installer is downloaded from
set -euo pipefail

SCRIPTPATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
. "$SCRIPTPATH/lib.sh"

SERVICE_NAME="streambotbackend"
PACKAGE="streambot-backend"
DATA_DIR="$HOME/.local/share/streambot"
CONFIG_DIR="$HOME/.config/streambot"
TOUCH_INSTALLER_URL="${STREAMBOT_TOUCH_INSTALLER_URL:-https://raw.githubusercontent.com/eliteSchwein/streambot-local-touch-frontend/main/scripts/install-remote.sh}"

MIGRATE=ask
MIGRATION_DECLINED=no
WITH_TOUCH=ask
BACKEND_ANSWERED=no

for ARGUMENT in "$@"; do
  case "$ARGUMENT" in
    --yes | -y) ASSUME_YES=1 ;;
    --migrate) MIGRATE=yes ;;
    --no-migrate)
      MIGRATE=no
      MIGRATION_DECLINED=yes
      ;;
    --with-touch) WITH_TOUCH=yes ;;
    --no-touch) WITH_TOUCH=no ;;
    *)
      warn_msg "Unknown option: $ARGUMENT"
      exit 1
      ;;
  esac
done

require_regular_user
require_trixie

has_legacy_install() {
  compgen -G "$HOME/.config/systemd/user/stream-overlord*.service" >/dev/null ||
    [[ -e "$CONFIG_DIR/.migrating-from-typescript" ]] ||
    [[ -f "$HOME/stream-overlord/.env.conf" && ! -e "$CONFIG_DIR/.migrated-from-typescript" ]]
}

questions() {
  title_msg "Welcome to the Streambot backend installer."

  if has_legacy_install; then
    if [[ "$MIGRATE" == ask ]]; then
      warn_msg "A TypeScript Streambot install was found. It cannot run next to the Rust backend (same ports)."
      ask_yes_no "Migrate it (stops its service, converts the config, keeps all your data)?" y && MIGRATE=yes || MIGRATE=no
    fi
    if [[ "$MIGRATE" == no ]]; then
      MIGRATION_DECLINED=yes
      warn_msg "Not migrating: stop the old service yourself, or the new backend cannot bind its ports."
    fi
  else
    MIGRATE=no
  fi

  if [[ "$WITH_TOUCH" == ask ]]; then
    echo "Streambot Touch is the touchscreen kiosk for this machine. It takes over the display (labwc on tty1)."
    ask_yes_no "Install Streambot Touch as well?" n && WITH_TOUCH=yes || WITH_TOUCH=no
  fi
}

setup_apt() {
  status_msg "Install APT bootstrap dependencies"

  sudo apt-get update
  sudo apt-get -y install --no-install-recommends ca-certificates curl debian-archive-keyring gpg

  status_msg "Enable tludwig dev repo"

  curl -fsSL https://apt.tludwig.dev/install.sh | sh
  sudo apt-get update
}

migrate_legacy() {
  [[ "$MIGRATE" == yes ]] || return 0

  # The old checkout is only deleted after the new backend has answered, see finish_migration.
  "$SCRIPTPATH/migrate-from-typescript.sh" --yes --from-installer
}

install_dependencies() {
  status_msg "Install dependencies"

  sudo apt-get -y install --no-install-recommends \
    alsa-utils \
    cava \
    evtest \
    ffmpeg \
    git \
    mpv \
    mpv-mpris \
    pipewire \
    pipewire-pulse \
    playerctl \
    postgresql-client \
    pulseaudio-utils \
    python3 \
    python3-pip \
    redis-server \
    tar \
    unzip \
    v4l-utils \
    wireplumber \
    zip \
    zstd

  sudo systemctl enable --now redis-server
}

install_yt_dlp() {
  status_msg "Install yt-dlp"

  local asset
  case "$(uname -m)" in
    x86_64) asset=yt-dlp_linux ;;
    aarch64) asset=yt-dlp_linux_aarch64 ;;
    armv7l) asset=yt-dlp_linux_armv7l ;;
    *)
      warn_msg "No yt-dlp build for $(uname -m); song requests from links will not work."
      return 0
      ;;
  esac

  sudo curl -fsSL "https://github.com/yt-dlp/yt-dlp/releases/latest/download/$asset" -o /usr/local/bin/yt-dlp
  sudo chmod +x /usr/local/bin/yt-dlp
}

install_streamrip() {
  status_msg "Install streamrip"

  python3 -m pip install --user --break-system-packages streamrip

  if [[ ! -x "$HOME/.local/bin/rip" ]]; then
    warn_msg "streamrip was installed, but $HOME/.local/bin/rip is missing; Qobuz/Tidal downloads will not work."
  fi
}

install_backend_package() {
  status_msg "Install Streambot backend"

  local package="${STREAMBOT_BACKEND_DEB:-$PACKAGE}"
  if [[ "$package" != "$PACKAGE" ]]; then
    package="$(realpath "$package")"
  fi
  sudo apt-get -y install "$package"
}

install_frontends() {
  status_msg "Install admin panel and overlay"

  mkdir -p "$DATA_DIR"

  local name repository target
  for name in admin overlay; do
    repository="https://github.com/eliteSchwein/streambot-local-${name}-frontend.git"
    target="$DATA_DIR/stream-overlord-${name}"

    if [[ -d "$target/.git" ]]; then
      git -C "$target" pull --ff-only || warn_msg "Could not update $target, keeping the current version."
    else
      git clone --depth 1 "$repository" "$target"
    fi
  done
}

write_config() {
  status_msg "Write the backend configuration"

  mkdir -p "$CONFIG_DIR"

  if [[ -e "$CONFIG_DIR/.env" ]]; then
    ok_msg "$CONFIG_DIR/.env exists, keeping it"
    return 0
  fi

  # A v0.0.1 backend still reads backend.env, so it is renamed together with the new unit.
  if [[ -e "$CONFIG_DIR/backend.env" ]]; then
    ok_msg "$CONFIG_DIR/backend.env is kept as .env when the service is installed"
    return 0
  fi

  local example=/usr/share/doc/streambot-backend/backend.env.example
  if [[ -r "$example" ]]; then
    install -m 600 "$example" "$CONFIG_DIR/.env"
  else
    install -m 600 /dev/null "$CONFIG_DIR/.env"
  fi
  ok_msg "Created $CONFIG_DIR/.env"
}

install_system_parts() {
  status_msg "Install PostgreSQL"
  "$SCRIPTPATH/install_postgres.sh" "$USER" streambot

  status_msg "Configure Redis as a cache"
  "$SCRIPTPATH/install_redis_cache_only.sh"

  status_msg "Install MediaMTX"
  "$SCRIPTPATH/install_mediamtx.sh"

  status_msg "Grant Coral Edge TPU access (harmless without a Coral)"
  sudo bash "$SCRIPTPATH/install_coral_udev.sh" "$USER"

  status_msg "Allow updates, restarts and power actions"
  "$SCRIPTPATH/install_sudoers.sh" "$SERVICE_NAME" streambottouch
  "$SCRIPTPATH/install_polkit.sh"
}

modify_user() {
  status_msg "Update user permissions"

  local group
  for group in audio video render input gpio; do
    if getent group "$group" >/dev/null; then
      sudo usermod -aG "$group" "$USER"
    fi
  done
  # The backend runs as a system service but needs the user's audio session.
  sudo loginctl enable-linger "$USER"
}

install_service() {
  status_msg "Install the $SERVICE_NAME service"

  local template="$SCRIPTPATH/streambotbackend.service"
  local uid
  uid="$(id -u "$USER")"

  sed -e "s#MC_USER#$USER#g" -e "s#MC_UID#$uid#g" -e "s#MC_HOME#$HOME#g" "$template" |
    sudo tee "/etc/systemd/system/$SERVICE_NAME.service" >/dev/null

  # Right after the unit that sets STREAMBOT_CONFIG, so the old one is never left without its file.
  rename_backend_env "$CONFIG_DIR"
  sudo systemctl daemon-reload
  sudo systemctl enable "$SERVICE_NAME.service"
  sudo systemctl restart "$SERVICE_NAME.service"

  ok_msg "Installed and started $SERVICE_NAME.service"
}

# [server] restport of the backend's configuration, as the backend reads it.
rest_port() {
  local port=""
  if [[ -r "$CONFIG_DIR/.env" ]]; then
    port="$(awk '
      { line = $0; gsub(/^[ \t\r]+|[ \t\r]+$/, "", line) }
      line ~ /^\[.*\]$/ {
        section = tolower(substr(line, 2, length(line) - 2))
        gsub(/^[ \t]+|[ \t]+$/, "", section)
        next
      }
      section == "server" && index(line, ":") {
        key = tolower(substr(line, 1, index(line, ":") - 1))
        gsub(/[ \t]+$/, "", key)
        if (key == "restport") {
          port = substr(line, index(line, ":") + 1)
          gsub(/^[ \t]+|[ \t]+$/, "", port)
          gsub(/^["\047]|["\047]$/, "", port)
        }
      }
      END { print port }
    ' "$CONFIG_DIR/.env")"
  fi
  [[ "$port" =~ ^[0-9]+$ ]] || port=8105
  printf '%s' "$port"
}

wait_for_backend() {
  status_msg "Wait for the backend"

  local attempt port
  port="$(rest_port)"
  for attempt in $(seq 1 30); do
    if curl -fsS -o /dev/null "http://127.0.0.1:$port/status" 2>/dev/null; then
      ok_msg "The backend is running"
      BACKEND_ANSWERED=yes
      return 0
    fi
    sleep 2
  done

  warn_msg "The backend did not answer yet. Check: journalctl -u $SERVICE_NAME -n 50"
}

finish_migration() {
  [[ "$MIGRATION_DECLINED" == no ]] || return 0
  # Set by the migration of this run, or of an earlier run that did not get this far.
  grep -qx 'removal=pending' "$CONFIG_DIR/.migrated-from-typescript" 2>/dev/null || return 0

  if [[ "$BACKEND_ANSWERED" == yes ]]; then
    "$SCRIPTPATH/migrate-from-typescript.sh" --remove-source --yes ||
      warn_msg "The old checkout could not be removed."
    return 0
  fi

  warn_msg "The old TypeScript checkout was kept, because the new backend did not answer."
  echo "  Once it works, run the installer again, or: migrate-from-typescript.sh --remove-source"
  echo "  (see https://github.com/eliteSchwein/streambot-local-backend/blob/main/INSTALL.md)"
}

install_touch() {
  [[ "$WITH_TOUCH" == yes ]] || return 0

  status_msg "Install Streambot Touch"

  local installer
  installer="$(mktemp)"
  curl -fsSL "$TOUCH_INSTALLER_URL" -o "$installer"

  local flags=()
  [[ "$ASSUME_YES" == 1 ]] && flags+=(--yes)

  if has_terminal; then
    bash "$installer" "${flags[@]}" </dev/tty || { rm -f "$installer"; return 1; }
  else
    bash "$installer" "${flags[@]}" </dev/null || { rm -f "$installer"; return 1; }
  fi
  rm -f "$installer"
}

questions
setup_apt
migrate_legacy
install_dependencies
install_yt_dlp
install_streamrip
install_backend_package
install_frontends
write_config
install_system_parts
modify_user
install_service
wait_for_backend
finish_migration
install_touch

echo
ok_msg "Installation finished."
echo "  Admin panel: http://$(uname -n):$(rest_port)/commander"
echo "  Configuration: $CONFIG_DIR (.env, integrations.json)"
echo "  Logs: journalctl -u $SERVICE_NAME -f"
[[ "$WITH_TOUCH" == yes ]] && echo "  Reboot to start the Touch kiosk."
if [[ "$MIGRATE" == yes ]] && grep -qx 'keep=config' "$CONFIG_DIR/.migrated-from-typescript" 2>/dev/null; then
  warn_msg "Your TypeScript configuration is NOT in use: the existing one was customised and kept."
  echo "  Merge what you need from $CONFIG_DIR/.env.from-typescript. The old checkout was kept."
fi
exit 0
