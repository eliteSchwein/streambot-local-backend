#!/bin/bash
# Moves an existing TypeScript Streambot ("stream-overlord") install over to the Rust backend:
#  - stops and removes its systemd user service
#  - converts its .env.conf to ~/.config/streambot/.env (a backend.env there is renamed first)
#  - backs up ~/.config/streambot (without the large asset folders) and the checkout's config files
#  - removes the old NeoPixel daemon and the old sudo/polkit rules (install.sh writes the new ones)
#  - deletes the old checkout, unless it holds something that exists nowhere else
# The shared data in ~/.config/streambot (macros, assets, settings, integrations.json) and the
# PostgreSQL database are used as they are.
#
# Usage: ./migrate-from-typescript.sh [--yes] [--source=/path/to/stream-overlord]
#                                     [--keep-source | --remove-source]
#   --keep-source    migrate, but leave the old checkout in place
#   --remove-source  only delete the old checkout of an already migrated install
#   --from-installer used by install.sh: keep the checkout until it has seen the new backend answer,
#                    and leave the renaming of backend.env to it
# Safe to run again: without a TypeScript install it does nothing (a left over checkout is offered for removal).
set -euo pipefail

SCRIPTPATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
. "$SCRIPTPATH/lib.sh"

SOURCE_DIR=""
KEEP_SOURCE=0
REMOVE_ONLY=0
FROM_INSTALLER=0

for ARGUMENT in "$@"; do
  KEY="${ARGUMENT%%=*}"
  VALUE="${ARGUMENT#*=}"
  [[ "$ARGUMENT" != *=* ]] && VALUE=""

  case "$KEY" in
    --yes | -y) ASSUME_YES=1 ;;
    --source)
      if [[ -z "$VALUE" || "$VALUE" == *$'\n'* ]]; then
        warn_msg "--source needs a path without line breaks: --source=/path/to/stream-overlord"
        exit 1
      fi
      SOURCE_DIR="$VALUE"
      ;;
    --keep-source) KEEP_SOURCE=1 ;;
    --from-installer)
      FROM_INSTALLER=1
      KEEP_SOURCE=1
      ;;
    --remove-source) REMOVE_ONLY=1 ;;
    # A mistyped --keep-source must not end in a deleted checkout.
    *)
      warn_msg "Unknown option: $ARGUMENT"
      exit 1
      ;;
  esac
done

if [[ "$KEEP_SOURCE" == 1 && "$REMOVE_ONLY" == 1 ]]; then
  warn_msg "--keep-source and --remove-source contradict each other."
  exit 1
fi

require_regular_user

# Absolute, but with symlinks unresolved: a symlinked checkout is never deleted.
[[ -z "$SOURCE_DIR" ]] || SOURCE_DIR="$(realpath -ms -- "$SOURCE_DIR")"
SOURCE_OPTION="$SOURCE_DIR"

if [[ -n "$SOURCE_OPTION" && "$REMOVE_ONLY" == 0 && ! -f "$SOURCE_OPTION/.env.conf" ]]; then
  warn_msg "There is no .env.conf in $SOURCE_OPTION, so it is not a configured TypeScript checkout. Nothing was changed."
  exit 1
fi

CONFIG_DIR="$HOME/.config/streambot"
BACKEND_ENV="$CONFIG_DIR/.env"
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

  local unit directory candidate
  for unit in $(legacy_units); do
    directory="$(unit_working_directory "$unit")"
    [[ "$directory" == /* ]] || continue
    # A unit may also run in <checkout>/backend.
    for candidate in "$directory" "$(dirname "$directory")"; do
      if [[ -f "$candidate/.env.conf" ]]; then
        SOURCE_DIR="$candidate"
        return 0
      fi
    done
  done

  [[ -f "$HOME/stream-overlord/.env.conf" ]] && SOURCE_DIR="$HOME/stream-overlord"
  return 0
}

MARKER="$CONFIG_DIR/.migrated-from-typescript"
# Exists while a migration is under way, so that a rerun after a failure still knows the checkout.
PROGRESS="$CONFIG_DIR/.migrating-from-typescript"
# The unit of an installed backend. Those of v0.0.1 do not set STREAMBOT_CONFIG.
SYSTEM_UNIT="${STREAMBOT_SYSTEM_UNIT:-/etc/systemd/system/streambotbackend.service}"

# recorded_source FILE: the checkout noted in it (old markers only hold a date).
recorded_source() {
  [[ -f "$1" ]] || return 0
  sed -n 's/^source=//p' "$1" | head -n1
}

# A recorded checkout that lost its .env.conf is no use; the normal search follows.
RECORDED="$(recorded_source "$PROGRESS")"
if [[ -z "$SOURCE_DIR" && -n "$RECORDED" && -f "$RECORDED/.env.conf" ]]; then
  SOURCE_DIR="$RECORDED"
fi
find_source
[[ -z "$SOURCE_DIR" ]] || SOURCE_DIR="$(realpath -ms -- "$SOURCE_DIR")"
UNITS="$(legacy_units)"
# What an unfinished earlier run wrote as configuration may be written again.
WRITTEN_SUM=""
[[ ! -f "$PROGRESS" ]] || WRITTEN_SUM="$(sed -n 's/^written=//p' "$PROGRESS" | tail -n1)"
# Set when a customised configuration stays in use instead of the converted one.
CONFIG_NOT_APPLIED=0

# The examples install.sh copies into place (v0.0.1 and the current .env.example); the packaged one
# is compared as well.
EXAMPLE_SUMS="2537efada471b98e3e51f76295c92ad2b1149872044a4f8135ef48156f134390
1c435160913e3017ad1bdaec80d6735a7dad7dc12544170d19dc1990c628afc9"
EXAMPLE_ENV="${STREAMBOT_EXAMPLE_ENV:-/usr/share/doc/streambot-backend/backend.env.example}"

file_sum() {
  local sum
  sum="$(sha256sum -- "$1")"
  printf '%s' "${sum%% *}"
}

# is_replaceable FILE: empty, an untouched example, or what this migration wrote itself.
is_replaceable() {
  [[ -f "$1" && ! -L "$1" ]] || return 1
  [[ -s "$1" ]] || return 0
  [[ -f "$EXAMPLE_ENV" ]] && cmp -s "$1" "$EXAMPLE_ENV" && return 0
  local sum
  sum="$(file_sum "$1")"
  [[ "$sum" == "$WRITTEN_SUM" || $'\n'"$EXAMPLE_SUMS"$'\n' == *$'\n'"$sum"$'\n'* ]]
}

# The service of a v0.0.1 install only finds backend.env.
old_unit() {
  [[ -f "$SYSTEM_UNIT" ]] && ! grep -q STREAMBOT_CONFIG "$SYSTEM_UNIT"
}

# The checkout an earlier migration left behind.
leftover_source() {
  local directory="${SOURCE_OPTION:-$(recorded_source "$MARKER")}"
  printf '%s' "${directory:-$HOME/stream-overlord}"
}

# Reads the TypeScript configuration. It holds secrets: never print values.
#   files   ROOT                   "name\0path\0" of every config file that lives in the checkout
#   check   ROOT                   fails, naming the keys, when the Rust backend would reject values
#   convert ROOT TARGET            writes the Rust backend's .env
#   unsaved ROOT LIST ARCHIVE...   the NUL separated paths in LIST that no backup archive holds
legacy_config() {
  python3 -I - "$@" <<'PYTHON'
import fnmatch
import os
import re
import sys
import tarfile
import tempfile
import zlib

BACKUP_FOLDER = "typescript-checkout"
SECRET_FILES = (".env.conf", ".credentials.conf", ".env.*.conf", "credentials.cfg", "twitchTokens.json")

# Keys the Rust backend has no use for. Twitch login runs through the cloud, so the secret is not copied.
UNUSED = {("twitch", "client_secret"), ("twitch", "channels")}

# TypeScript section -> (key, Rust section, Rust key)
RENAMED = {
    ("websocket", "port"): ("server", "wsport"),
    ("webserver", "port"): ("server", "restport"),
}


COMMENT = re.compile("#[^\\r\\n\u2028\u2029]*")

# Empty values mean "not set" to the TypeScript backend; the Rust backend rejects or misreads them.
OMIT_WHEN_EMPTY = (("server", "restport"), ("server", "wsport"), ("twitch", "test_mode"),
                   ("cache", "backend"), ("cache", "redis_url"), ("cache", "file_path"), ("cloud", "url"))


def read_config(root, name, stack, included, warn):
    """Reads a file the way the TypeScript backend did: {section: {key: value}}.

    `#` starts a comment anywhere, even inside quotes. A section repeated later replaces the earlier
    one. `[include x.cfg]` (relative to the checkout) is merged into what has been read so far and
    does not change the section of the including file."""
    result = {}
    path = f"{root}/{name}"
    real = os.path.realpath(path)
    if real in stack:
        warn(f"Skipped [include {name}]: it includes itself.")
        return result
    if not os.path.isfile(path):
        warn(f"Skipped [include {name}]: the file does not exist.")
        return result
    included.append(os.path.normpath(path))

    with open(path, encoding="utf-8", errors="replace", newline="") as handle:
        lines = handle.read().split("\n")
    # What stands before the first section header is not part of the configuration.
    title, section = None, {}
    for number, raw in enumerate(lines, 1):
        raw = raw.replace("\r", "")
        line = COMMENT.sub("", raw)
        include = re.fullmatch(r"\[include\s(.*\.cfg)\]", line)
        if include:
            other = read_config(root, include.group(1).strip(), stack | {real}, included, warn)
            for included_title, entries in other.items():
                result.setdefault(included_title, {}).update(entries)
            continue
        header = re.fullmatch(r"\[([^\]]+)\]", line)
        if header:
            title = header.group(1)
            section = result[title] = {}
            continue
        stripped = line.strip()
        if not stripped or stripped.startswith(";"):
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            warn(f"Skipped {name} line {number}: the TypeScript backend did not read it either "
                 "(spaces or a comment around a section header).")
            continue
        # YAML-style list entries ("- name") have no key; the Rust backend does not read them from the .env.
        if stripped.startswith("- ") or ":" not in stripped:
            warn(f"Skipped a list entry of [{title or ''}]: the Rust backend does not read it from the .env.")
            continue
        key, _, value = stripped.partition(":")
        key, value = key.strip().lower(), value.strip()
        if line != raw and value.count("'") % 2:
            # The comment cut a quoted value; the TypeScript backend dropped the quotes left over.
            value = value.replace("'", "")
            warn(f"[{title}] {key}: '#' starts a comment, so the value ends there, as it did before.")
        section[key] = value
    return result


def config_files(root):
    """Name inside the backup -> path of every config file of the checkout."""
    paths = []
    for directory, folders, names in os.walk(root):
        folders[:] = [folder for folder in folders if folder not in (".git", "node_modules")]
        paths += [os.path.join(directory, name) for name in names
                  if any(fnmatch.fnmatchcase(name, pattern) for pattern in SECRET_FILES)]
    if os.path.isfile(f"{root}/.env.conf"):
        included = []
        read_config(root, ".env.conf", frozenset(), included, lambda message: None)
        paths += included

    files = {}
    for path in paths:
        if not os.path.isfile(path):
            continue
        name = os.path.relpath(path, root)
        if name == ".." or name.startswith("../"):
            name = "_outside/" + os.path.abspath(path).lstrip("/")
        files[name] = path
    return files


def unquote(value):
    """As the Rust parser does it."""
    return value[1:-1] if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"" else value


def translate(root, warn):
    """The Rust backend's sections, and where renamed keys came from."""
    read = read_config(root, ".env.conf", frozenset(), [], warn)
    sections = {}
    # Rust ignores the case of section names; the lower case spelling, which was in use, wins.
    for title in sorted(read, key=lambda title: title == title.lower()):
        sections.setdefault(title.strip().lower(), {}).update(read[title])

    for section, key in UNUSED:
        sections.get(section, {}).pop(key, None)

    origins = {}
    for (old_section, old_key), (new_section, new_key) in RENAMED.items():
        entries = sections.pop(old_section, {})
        if old_key in entries:
            sections.setdefault(new_section, {})[new_key] = entries[old_key]
            origins[new_section, new_key] = f" (from [{old_section}] {old_key})"

    redis = sections.pop("redis", {})
    if redis:
        host = redis.get("host", "").strip("'\"") or "localhost"
        port = redis.get("port", "").strip("'\"") or "6379"
        sections.setdefault("cache", {}).update(backend="redis", redis_url=f"redis://{host}:{port}/")

    for section, key in OMIT_WHEN_EMPTY:
        if unquote(sections.get(section, {}).get(key, "-")) == "":
            del sections[section][key]

    # This section would point the update manager at the old checkout instead of the APT package.
    for title in [title for title in sections if title.split() == ["update_manager", "backend"]]:
        del sections[title]
        warn(f"Dropped the section [{title}]: the backend is now updated through APT.")

    return sections, origins


def invalid_values(sections, origins):
    """The keys whose values the Rust parser refuses. Never includes the values."""
    rules = [
        ("server", "restport", "a port number from 1 to 65535"),
        ("server", "wsport", "a port number from 1 to 65535"),
        ("twitch", "test_mode", "true or false"),
        ("cache", "backend", "redis or file"),
    ]
    problems = []
    for section, key, expected in rules:
        if key not in sections.get(section, {}):
            continue
        value = unquote(sections[section][key])
        if section == "server":
            valid = re.fullmatch(r"\+?0*[0-9]{1,5}", value) is not None and 0 < int(value) <= 65535
        elif section == "twitch":
            valid = value.lower() in ("true", "yes", "1", "on", "false", "no", "0", "off")
        else:
            valid = value.lower() in ("redis", "file")
        if not valid:
            problems.append(f"[{section}] {key}{origins.get((section, key), '')} has to be {expected}.")
    return problems


def check(root):
    problems = invalid_values(*translate(root, lambda message: None))
    for problem in problems:
        print(problem)
    sys.exit(1 if problems else 0)


def convert(root, target):
    messages = []
    sections, _ = translate(root, messages.append)

    # mkstemp creates the file with mode 600; the rename never leaves a half written configuration.
    handle, temporary = tempfile.mkstemp(prefix=".env.tmp-", dir=os.path.dirname(target))
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as out:
            out.write("# Converted from the TypeScript backend's .env.conf by migrate-from-typescript.sh.\n")
            out.write("# Twitch authentication now runs through the cloud, so client_secret and channels were left out.\n")
            for title, entries in sections.items():
                out.write(f"\n[{title}]\n")
                for key, value in entries.items():
                    out.write(f"{key}: {value}\n")
        os.replace(temporary, target)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)

    for message in dict.fromkeys(messages):
        print(message)


def unsaved(root, listing, archives):
    with open(listing, "rb") as handle:
        paths = [os.fsdecode(path) for path in handle.read().split(b"\0") if path]
    files = config_files(root)
    wanted = {}
    for path in paths:
        if path in files:
            with open(files[path], "rb") as handle:
                wanted[f"{BACKUP_FOLDER}/{path}"] = (path, handle.read())

    saved = set()
    for archive in archives:
        try:
            with tarfile.open(archive) as backup:
                for member in backup:
                    if member.name in wanted and member.isfile():
                        path, content = wanted[member.name]
                        if backup.extractfile(member).read() == content:
                            saved.add(path)
        except (OSError, EOFError, tarfile.TarError, zlib.error):
            continue

    for path in paths:
        if path not in saved:
            print(path)


mode, root = sys.argv[1], sys.argv[2]
if mode == "files":
    for name, path in config_files(root).items():
        sys.stdout.buffer.write(os.fsencode(name) + b"\0" + os.fsencode(path) + b"\0")
elif mode == "check":
    check(root)
elif mode == "convert":
    convert(root, sys.argv[3])
else:
    unsaved(root, sys.argv[3], sys.argv[4:])
PYTHON
}

# git on the checkout, without inherited repository variables and without writing to it.
checkout_git() {
  local directory="$1"
  shift
  LC_ALL=C GIT_OPTIONAL_LOCKS=0 env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
    git -C "$directory" "$@"
}

# Why PATH must not be deleted under any circumstances; prints nothing for the legacy checkout.
refusal_reason() {
  local path="$1" resolved home config top url

  [[ ! -L "$path" ]] || { echo "it is a symbolic link"; return 0; }
  resolved="$(realpath -e -- "$path" 2>/dev/null)" && [[ -d "$resolved" ]] || { echo "it is not a directory"; return 0; }
  home="$(realpath -m -- "$HOME")"
  config="$(realpath -m -- "$CONFIG_DIR")"

  if [[ "$resolved" == / || "$home/" == "$resolved/"* ]]; then
    echo "it is /, your home directory or one of its parents"
  elif [[ "$config/" == "$resolved/"* ]]; then
    echo "it contains $CONFIG_DIR"
  elif ! command -v git >/dev/null; then
    echo "git is not installed, so it cannot be checked"
  elif [[ ! -f "$resolved/package.json" || ! -d "$resolved/backend" ]]; then
    echo "it does not look like the TypeScript backend (package.json and backend/)"
  elif ! top="$(checkout_git "$resolved" rev-parse --show-toplevel 2>/dev/null)"; then
    echo "git cannot read it"
  elif [[ "$(realpath -m -- "$top")" != "$resolved" ]]; then
    echo "it is not the top level of its own git repository"
  elif ! url="$(checkout_git "$resolved" config --get remote.origin.url 2>/dev/null)" || [[ "$url" != *stream-overlord* ]]; then
    echo "its git origin is not a stream-overlord repository"
  fi
}

# print_findings TITLE LINES
print_findings() {
  [[ -n "$2" ]] || return 0

  local total
  total="$(printf '%s\n' "$2" | wc -l)"
  echo "  $1:"
  printf '%s\n' "$2" | sed -n '1,20s/^/    /p'
  [[ "$total" -le 20 ]] || echo "    ... and $((total - 20)) more"
}

# Prints what only exists in the checkout, and everything that kept it from being looked at.
# Runs as a subshell, so that its temporary files are removed on every way out.
checkout_findings() (
  directory="$1"
  work="$(mktemp -d)" || exit 1
  trap 'rm -rf "$work"' EXIT
  : >"$work/errors"
  : >"$work/unsaved"

  # collect NAME COMMAND...: the output goes to $work/NAME. A failure or a warning is a finding.
  collect() {
    local name="$1"
    shift
    "$@" >"$work/$name" 2>"$work/stderr" || echo "the $name check failed" >>"$work/errors"
    cat "$work/stderr" >>"$work/errors"
  }

  collect status checkout_git "$directory" status --porcelain --untracked-files=all
  collect stashes checkout_git "$directory" stash list
  collect commits checkout_git "$directory" log --oneline --exclude=refs/stash --all --reflog --not --remotes --
  collect index checkout_git "$directory" ls-files -v
  collect staged checkout_git "$directory" ls-files --stage
  collect worktrees checkout_git "$directory" worktree list --porcelain
  # Only these exact places hold nothing but generated files.
  collect ignored checkout_git "$directory" ls-files -z --others --ignored --exclude-standard -- . \
    ':(exclude,top,glob)node_modules/**' ':(exclude,top,glob).idea/**' \
    ':(exclude,top,glob)backend/node_modules/**' ':(exclude,top,glob)backend/dist/**' \
    ':(exclude,top,glob)backend/helper/**/__pycache__/**'
  collect folders find "$directory" -type d \( ! -readable -o ! -executable \) -prune -print
  if [[ -s "$work/ignored" ]]; then
    archives=("$HOME"/streambot-config-backup-*.tar.gz)
    collect unsaved legacy_config unsaved "$directory" "$work/ignored" "${archives[@]}"
  fi

  print_findings "Modified or untracked files" "$(cat "$work/status")"
  print_findings "Stashes" "$(cat "$work/stashes")"
  print_findings "Commits that are on no remote (the reflog included)" "$(cat "$work/commits")"
  print_findings "Files whose changes git is told to ignore" "$(grep '^[a-zS] ' "$work/index" || true)"
  print_findings "Submodules" "$(grep '^160000 ' "$work/staged" | cut -f2 || true)"
  print_findings "Other worktrees of this repository" "$(sed -n 's/^worktree //p' "$work/worktrees" | sed 1d)"
  print_findings "Ignored files without a backup" "$(cat "$work/unsaved")"
  print_findings "Folders that cannot be read" "$(cat "$work/folders")"
  print_findings "Errors while checking" "$(cat "$work/errors")"
)

removal_hint() {
  echo "  Remove it later with: migrate-from-typescript.sh --remove-source (run it in a terminal to decide yourself)"
}

# remove_checkout PATH [offer]: deletes the old checkout unless something would be lost.
# With "offer" it is asked even when nothing would be lost.
remove_checkout() {
  local path="$1" offer="${2:-}" reason findings

  if [[ ! -e "$path" && ! -L "$path" ]]; then
    ok_msg "There is no old checkout at $path."
    return 0
  fi

  status_msg "Remove the old checkout"

  reason="$(refusal_reason "$path")"
  if [[ -n "$reason" ]]; then
    warn_msg "Keeping $path: $reason."
    return 0
  fi
  path="$(realpath -e -- "$path")"

  if ! findings="$(checkout_findings "$path")"; then
    warn_msg "Keeping $path: it could not be checked for unsaved work."
    removal_hint
    return 0
  fi

  if [[ -n "$findings" ]]; then
    warn_msg "$path holds things that may exist nowhere else:"
    echo "$findings"
    if ! ask_yes_no "Delete it anyway?" n; then
      ok_msg "Kept $path"
      removal_hint
      return 0
    fi
  elif [[ -n "$offer" ]] && ! ask_yes_no "Delete the old checkout $path? Nothing would be lost" y; then
    ok_msg "Kept $path"
    return 0
  fi

  cd "$HOME"
  if rm -rf --one-file-system -- "$path"; then
    ok_msg "Deleted $path"
  else
    warn_msg "Could not delete all of $path (files of another user?)."
    echo "  Look at what is left first: sudo find '$path'"
    echo "  Only when nothing there is needed any more: sudo rm -rf '$path'"
  fi
}

# The installer retries a removal as long as the marker says it is pending.
clear_pending_removal() {
  [[ ! -f "$MARKER" ]] || sed -i '/^removal=pending$/d' "$MARKER"
}

if [[ "$REMOVE_ONLY" == 1 ]]; then
  if [[ ! -e "$MARKER" || -e "$PROGRESS" || -n "$UNITS" ]]; then
    warn_msg "The TypeScript backend is not migrated yet. Run this script without --remove-source first."
    exit 1
  fi
  remove_checkout "$(leftover_source)"
  clear_pending_removal
  exit 0
fi

if [[ ! -e "$PROGRESS" && -z "$UNITS" && ( -z "$SOURCE_DIR" || -e "$MARKER" ) ]]; then
  if [[ -e "$MARKER" && "$KEEP_SOURCE" == 0 && -d "$(leftover_source)" ]] && ! grep -qx 'keep=config' "$MARKER"; then
    title_msg "The TypeScript backend is migrated, but its checkout is still there."
    remove_checkout "$(leftover_source)" offer
    clear_pending_removal
  else
    # Keeping it on request ends the installer's attempts.
    [[ "$KEEP_SOURCE" == 0 || "$FROM_INSTALLER" == 1 ]] || clear_pending_removal
    ok_msg "No TypeScript Streambot install found, nothing to migrate."
  fi
  exit 0
fi

if [[ -n "$UNITS" && -z "$SOURCE_DIR" ]]; then
  warn_msg "A TypeScript service is installed, but its checkout (with .env.conf) was not found. Nothing was changed."
  echo "  Run: migrate-from-typescript.sh --source=/path/to/stream-overlord"
  echo "  If you already deleted the checkout, run the installer with --no-migrate and remove the old service:"
  echo "    systemctl --user disable --now $(echo "$UNITS" | tr '\n' ' ')"
  echo "    then delete its unit file in $USER_UNIT_DIR"
  exit 1
fi

title_msg "TypeScript Streambot install found."
if [[ -n "$SOURCE_DIR" ]]; then
  echo "  Checkout:  $SOURCE_DIR"
  [[ "$KEEP_SOURCE" == 1 ]] || echo "             (deleted at the end if nothing would be lost; --keep-source keeps it)"
fi
[[ -n "$UNITS" ]] && echo "  Services:  $(echo "$UNITS" | tr '\n' ' ')"
echo "  Config:    $CONFIG_DIR (kept)"
echo

# Before anything is changed: the new backend must be able to start with the converted file.
if [[ -n "$SOURCE_DIR" && -f "$SOURCE_DIR/.env.conf" ]]; then
  if ! problems="$(legacy_config check "$SOURCE_DIR")"; then
    warn_msg "$SOURCE_DIR/.env.conf cannot be converted. Correct it (or its included files) and run this again."
    echo "$problems"
    echo "  Nothing was changed."
    exit 1
  fi
fi

if ! ask_yes_no "Migrate it to the Rust backend? The old service will be stopped and removed" y; then
  warn_msg "Migration skipped. The old and the new backend use the same ports and cannot run together."
  exit 2
fi

# A subshell, so that the umask and the cleanup of the staged secrets stay local.
backup_config() (
  status_msg "Back up the configuration"
  umask 077

  staging="$(mktemp -d)"
  trap 'rm -rf "$staging"' EXIT
  members=()

  [[ ! -d "$CONFIG_DIR" ]] || members+=(-C "$(dirname "$CONFIG_DIR")" "$(basename "$CONFIG_DIR")")

  # The originals of the checkout, which is deleted at the end.
  if [[ -n "$SOURCE_DIR" && -d "$SOURCE_DIR" ]]; then
    legacy_config files "$SOURCE_DIR" >"$staging/files"
    while IFS= read -r -d '' name && IFS= read -r -d '' path; do
      mkdir -p "$staging/typescript-checkout/$(dirname "$name")"
      cp -L -- "$path" "$staging/typescript-checkout/$name"
    done <"$staging/files"
    [[ ! -d "$staging/typescript-checkout" ]] || members+=(-C "$staging" typescript-checkout)
  fi

  if [[ ${#members[@]} == 0 ]]; then
    echo "Nothing to back up yet."
    exit 0
  fi

  archive="$HOME/streambot-config-backup-$(date +%Y%m%d-%H%M%S).tar.gz"
  [[ ! -e "$archive" ]] || archive="${archive%.tar.gz}-$$.tar.gz"
  if ! tar -czf "$archive" --exclude=streambot/assets --exclude=streambot/compressed_assets "${members[@]}"; then
    rm -f "$archive"
    warn_msg "The backup failed, nothing was changed."
    exit 1
  fi
  ok_msg "Backup written to $archive (assets are not included)"
)

stop_legacy_services() {
  status_msg "Stop the TypeScript backend"

  local unit state
  for unit in $UNITS; do
    systemctl --user disable --now "$unit" 2>/dev/null || true
    # Without a user session systemctl fails; the backend may then still be running.
    state="$(systemctl --user is-active "$unit" 2>/dev/null || true)"
    if [[ "$state" != inactive && "$state" != failed ]]; then
      warn_msg "Could not confirm that $unit is stopped (state: ${state:-unknown})."
      echo "  Stop it with 'systemctl --user disable --now $unit' in a session of $(id -un) and run this again."
      echo "  Nothing was deleted."
      exit 1
    fi
  done

  for unit in $UNITS; do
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
  IN_USE=""
  if [[ -e "$BACKEND_ENV" || -L "$BACKEND_ENV" ]]; then
    IN_USE="$BACKEND_ENV"
  elif [[ -e "$CONFIG_DIR/backend.env" || -L "$CONFIG_DIR/backend.env" ]]; then
    IN_USE="$CONFIG_DIR/backend.env"
  fi
  if [[ -n "$IN_USE" ]]; then
    if is_replaceable "$IN_USE"; then target="$IN_USE"; else target="$BACKEND_ENV.from-typescript"; fi
  fi

  legacy_config convert "$SOURCE_DIR" "$target"

  if [[ "$target" != "$BACKEND_ENV.from-typescript" ]]; then
    printf 'written=%s\n' "$(file_sum "$target")" >>"$PROGRESS"
  elif cmp -s "$IN_USE" "$target"; then
    rm -f "$target"
    ok_msg "$IN_USE already holds the converted configuration"
    return 0
  else
    CONFIG_NOT_APPLIED=1
    warn_msg "$IN_USE is customised and stays in use; the converted file is $target"
  fi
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

mkdir -p "$CONFIG_DIR"
printf 'source=%s\nwritten=%s\n' "$SOURCE_DIR" "$WRITTEN_SUM" >"$PROGRESS"
# The installer renames it only when it also installs the unit that points the backend at .env.
[[ "$FROM_INSTALLER" == 1 ]] || old_unit || rename_backend_env "$CONFIG_DIR"
convert_config
# Only now that the configuration is saved and converted is the old install taken apart.
stop_legacy_services
remove_old_neopixel_daemon
remove_old_rules

RECORDED_SOURCE="${SOURCE_DIR:-$(recorded_source "$MARKER")}"
{
  date -Iseconds
  if [[ -n "$RECORDED_SOURCE" ]]; then
    echo "source=$RECORDED_SOURCE"
    if [[ "$CONFIG_NOT_APPLIED" == 1 ]]; then
      echo "keep=config"
    elif [[ "$FROM_INSTALLER" == 1 ]]; then
      echo "removal=pending"
    fi
  fi
} >"$MARKER"
rm -f "$PROGRESS"

echo
ok_msg "Migration finished."
echo "  Twitch login now goes through the cloud: connect your account there if it is not connected yet."
echo "  Node.js is no longer needed by the backend; it can be removed with: sudo apt-get purge nodejs"
if [[ "$FROM_INSTALLER" == 0 ]] && old_unit; then
  warn_msg "The installed streambotbackend service is an old one that reads backend.env only. Run the installer now:"
  echo "  curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash"
fi

# Last step: everything above succeeded.
if [[ -n "$SOURCE_DIR" && "$FROM_INSTALLER" == 0 && "$CONFIG_NOT_APPLIED" == 0 ]]; then
  if [[ "$KEEP_SOURCE" == 1 ]]; then
    echo "  The old checkout was kept at $SOURCE_DIR."
    removal_hint
  else
    remove_checkout "$SOURCE_DIR"
  fi
fi

if [[ "$CONFIG_NOT_APPLIED" == 1 ]]; then
  echo
  warn_msg "The TypeScript configuration is NOT in use, because $IN_USE is customised."
  echo "  Merge what you need from $BACKEND_ENV.from-typescript. The old checkout was kept at $SOURCE_DIR;"
  echo "  remove it afterwards with: migrate-from-typescript.sh --remove-source"
fi
