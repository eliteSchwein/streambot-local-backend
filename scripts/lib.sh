#!/bin/bash
# Shared helpers of the Streambot installer scripts. Source it, do not run it.

green=$(echo -en "\e[92m")
yellow=$(echo -en "\e[93m")
red=$(echo -en "\e[91m")
cyan=$(echo -en "\e[96m")
default=$(echo -en "\e[39m")

status_msg() { echo; echo -e "${yellow}###### $1${default}"; }
ok_msg() { echo -e "${green}>>>>>> $1${default}"; }
warn_msg() { echo -e "${red}<!!!!> $1${default}"; }
title_msg() { echo -e "${cyan}$1${default}"; }

# Set by --yes: every question takes its default.
ASSUME_YES="${ASSUME_YES:-0}"

# The installer may run as `curl ... | bash`, where stdin is the script itself.
# Questions are read from the terminal instead.
has_terminal() { [[ -r /dev/tty ]] && { : </dev/tty; } 2>/dev/null; }

# ask_yes_no "question" default(y|n) -> exit status 0 for yes
ask_yes_no() {
  local question="$1" default_answer="${2:-n}" hint answer
  [[ "$default_answer" == y ]] && hint="Y/n" || hint="y/N"

  if [[ "$ASSUME_YES" == 1 ]] || ! has_terminal; then
    [[ "$default_answer" == y ]]
    return
  fi

  while true; do
    read -r -p "${cyan}${question} [${hint}]: ${default}" answer </dev/tty
    case "${answer:-$default_answer}" in
      y | Y | yes | YES) return 0 ;;
      n | N | no | NO) return 1 ;;
    esac
  done
}

# ask_text "question" "default" -> prints the answer
ask_text() {
  local question="$1" default_answer="$2" answer=""
  if [[ "$ASSUME_YES" != 1 ]] && has_terminal; then
    read -r -p "${cyan}${question} (leave empty for ${default_answer}): ${default}" answer </dev/tty
  fi
  printf '%s' "${answer:-$default_answer}"
}

require_regular_user() {
  if [[ ${UID} == 0 ]]; then
    warn_msg "Run this script as your normal user, not as root. It uses sudo where needed."
    exit 1
  fi
}

# rename_backend_env CONFIG_DIR: v0.0.1 called the installed backend's config backend.env.
# An existing .env is never overwritten.
rename_backend_env() {
  local old="$1/backend.env" new="$1/.env"

  [[ -e "$old" || -L "$old" ]] || return 0
  if [[ -e "$new" || -L "$new" ]]; then
    warn_msg "Both $new and $old exist: .env is used, backend.env is left as it is."
    return 0
  fi

  mv -n -- "$old" "$new"
  [[ ! -f "$new" ]] || chmod 600 "$new"
  ok_msg "Renamed $old to $new"
}

require_trixie() {
  if [[ ! -r /etc/os-release ]]; then
    warn_msg "Unable to detect the operating system."
    exit 1
  fi

  . /etc/os-release

  if [[ "${ID:-}" != "debian" && "${ID_LIKE:-}" != *debian* ]] || [[ "${VERSION_CODENAME:-}" != "trixie" ]]; then
    warn_msg "Streambot requires Debian 13 (Trixie) or Raspberry Pi OS based on it."
    warn_msg "Detected: ${PRETTY_NAME:-unknown}"
    exit 1
  fi

  ok_msg "Debian 13 (Trixie) detected"
}
