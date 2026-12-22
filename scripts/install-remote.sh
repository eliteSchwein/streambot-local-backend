#!/bin/bash
# Installs the Streambot backend without cloning the repository:
#
#   curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash
#
# Options go to install.sh:
#   curl -fsSL .../install-remote.sh | bash -s -- --yes --with-touch
set -euo pipefail

REPOSITORY="${STREAMBOT_BACKEND_REPOSITORY:-eliteSchwein/streambot-local-backend}"
BRANCH="${STREAMBOT_BACKEND_BRANCH:-main}"
RAW_BASE="https://raw.githubusercontent.com/${REPOSITORY}/${BRANCH}/scripts"

TEMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TEMP_DIR"' EXIT

files=(
  lib.sh
  install.sh
  migrate-from-typescript.sh
  streambotbackend.service
  install_postgres.sh
  install_redis_cache_only.sh
  install_mediamtx.sh
  mediamtx.service
  mediamtx.yml
  install_coral_udev.sh
  install_sudoers.sh
  install_polkit.sh
)

echo "Downloading the Streambot backend installer..."

for file in "${files[@]}"; do
  curl -fsSL "${RAW_BASE}/${file}" -o "${TEMP_DIR}/${file}"
  chmod +x "${TEMP_DIR}/${file}"
done

# `curl | bash` uses stdin for this script, so the questions are read from the terminal.
if [[ -r /dev/tty ]] && { : </dev/tty; } 2>/dev/null; then
  "${TEMP_DIR}/install.sh" "$@" </dev/tty
else
  "${TEMP_DIR}/install.sh" "$@" </dev/null
fi
