#!/usr/bin/env bash
# Lets the backend's update manager do its work without a password prompt: restart the listed
# services and refresh/upgrade the Streambot packages, nothing else.
#
# Usage: bash install_sudoers.sh [service ...]   (default: streambotbackend streambottouch)
set -euo pipefail

USER_NAME="${SUDO_USER:-$USER}"
SUDOERS_FILE="/etc/sudoers.d/streambot-update-manager"
SYSTEMCTL_BIN="$(command -v systemctl)"
APT_GET_BIN="$(command -v apt-get)"
PACKAGES=(streambot-backend streambot-touch)

if [[ -z "${SYSTEMCTL_BIN}" || -z "${APT_GET_BIN}" ]]; then
  echo "systemctl and apt-get are required"
  exit 1
fi

if [[ "$#" -eq 0 ]]; then
  SERVICES=(streambotbackend streambottouch)
else
  SERVICES=("$@")
fi

normalize_service() {
  local service="${1%.service}"

  if [[ ! "$service" =~ ^[A-Za-z0-9_.@:-]+$ ]]; then
    echo "Invalid service name: $1" >&2
    exit 1
  fi

  printf '%s' "$service"
}

echo "Installing the update manager sudo rules for user: ${USER_NAME}"

TMP_FILE="$(mktemp)"
trap 'rm -f "$TMP_FILE"' EXIT

{
  echo "# Managed by streambot install_sudoers.sh"
  echo "# Allows ${USER_NAME} to restart the listed services and to update the Streambot packages."
  echo

  for service in "${SERVICES[@]}"; do
    name="$(normalize_service "$service")"
    echo "${USER_NAME} ALL=(root) NOPASSWD: ${SYSTEMCTL_BIN} restart ${name}"
    echo "${USER_NAME} ALL=(root) NOPASSWD: ${SYSTEMCTL_BIN} restart ${name}.service"
  done

  echo "${USER_NAME} ALL=(root) NOPASSWD: ${APT_GET_BIN} update -qq"
  for package in "${PACKAGES[@]}"; do
    echo "${USER_NAME} ALL=(root) NOPASSWD: ${APT_GET_BIN} install -y --only-upgrade -o APT\\:\\:Status-Fd\\=1 ${package}"
  done
} > "$TMP_FILE"

if ! sudo visudo -cf "$TMP_FILE" >/dev/null; then
  echo "The generated sudoers configuration is invalid."
  exit 1
fi

sudo install -o root -g root -m 0440 "$TMP_FILE" "$SUDOERS_FILE"

# Older installs used this file for the restart rules only.
sudo rm -f /etc/sudoers.d/stream-overlord-systemctl-restart

echo "Installed ${SUDOERS_FILE}"
