# Installing the Streambot backend

Debian 13 (Trixie) or Raspberry Pi OS based on it. Run as your normal user (not root); sudo is used where needed. No clone is required:

```sh
curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash
```

Options follow `bash -s --`, for example `... | bash -s -- --yes --with-touch`:

| Option | Meaning |
| --- | --- |
| `--yes` | take the default answer of every question (also used when there is no terminal) |
| `--migrate` / `--no-migrate` | move an existing TypeScript install over (default: ask, yes) |
| `--with-touch` / `--no-touch` | also install the Streambot Touch kiosk (default: ask, no) |

The installer asks whether the Touch kiosk should be installed too. Touch also has its own one-liner, see its README.

`STREAMBOT_BACKEND_REPOSITORY` and `STREAMBOT_BACKEND_BRANCH` choose where `install-remote.sh` downloads the scripts from. `STREAMBOT_BACKEND_DEB=/path/to/streambot-backend.deb` installs a local package instead of the one from `apt.tludwig.dev`.

## What it does

1. Adds the `apt.tludwig.dev` repository and installs the runtime tools (mpv, cava, ffmpeg, PipeWire, Redis, ...), yt-dlp and streamrip.
2. Installs the `streambot-backend` package, clones the admin panel and the overlay into `~/.local/share/streambot/` (the update manager keeps them current) and creates `~/.config/streambot/.env` when missing (a `backend.env` from v0.0.1 is renamed to it when the new service unit is installed).
3. Sets up PostgreSQL (database `streambot`, peer authentication), Redis as a cache, MediaMTX and Coral access. NeoPixel strips need no daemon; the backend user is added to the `gpio` group (see PORTING.md for the device setup).
4. Writes the sudo rules (`/etc/sudoers.d/streambot-update-manager`: restart the services, update the Streambot packages) and the polkit rule for reboot/power-off.
5. Installs and starts the `streambotbackend` system service (it runs as your user). The admin panel is at `http://<host>:8105/commander` (or the `[server] restport` of the `.env`).

Running it again updates everything in place; existing configuration is kept.

## Migrating from the TypeScript backend

The installer detects an old install (the `stream-overlord` user service, `~/stream-overlord/.env.conf`) and offers to migrate it. Remotely:

```sh
curl -fsSL https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/install-remote.sh | bash -s -- --migrate
```

The work is done by `scripts/migrate-from-typescript.sh`, which can also be run by itself. In this order it

- checks that the Rust backend accepts the values of `.env.conf` (ports, `test_mode`, cache backend). If not, it names the keys and changes nothing,
- backs up `~/.config/streambot` (without the asset folders) to `~/streambot-config-backup-<date>.tar.gz`, readable only by you. The folder `typescript-checkout/` in it holds the originals from the old checkout: `.env.conf`, the included `.cfg` files, `.credentials.conf`, `.env.*.conf`, `credentials.cfg` and `twitchTokens.json`. When the backup fails, nothing is changed,
- renames a `~/.config/streambot/backend.env` to `.env` (unless `.env` exists; under the installer, or while an old `streambotbackend` unit is installed, the installer does this later, together with the new unit),
- converts `.env.conf` to `~/.config/streambot/.env`, then
- stops and removes the old user service. If it cannot confirm that the service is stopped (no user session for `systemctl --user`), it stops there and deletes nothing,
- removes the old NeoPixel daemon (`stream-overlord-neopixel`), which would otherwise compete for the pins, and the old sudo and polkit rules,
- deletes the old checkout.

After a failure, run it again: it continues and remembers a `--source` path.

The conversion reads the file as the TypeScript backend did: `#` starts a comment anywhere, even inside quotes; a section that appears again replaces the earlier one; `[include some.cfg]` (relative to the checkout) is merged in; what stands before the first section, or under a section header followed by spaces or a comment, was never read and is left out. `[redis]` becomes `[cache]`, the `[websocket]`/`[webserver]` ports become `[server]`, empty ports and `test_mode` are left out, `client_secret` and the `channels` list are dropped because Twitch login now runs through the cloud, and `[update_manager backend]` is dropped because it points at the old checkout. An existing configuration that is empty or still the unchanged example is replaced. A customised one is kept: the result then goes to `.env.from-typescript`, and the old checkout is not deleted automatically (merge what you need, then use `--remove-source`).

When the service's checkout has no `.env.conf` (also not one folder up), nothing is changed; pass `--source`.

Macros, assets, settings, `integrations.json` and the database are shared and used as they are. After the migration, connect the Twitch account in the cloud. After a standalone migration on a machine that already has a v0.0.1 `streambotbackend` service, run the installer so that the service reads `.env`.

### Deleting the old checkout

The script deletes the checkout as its last step. The installer only does so after the new backend has answered; otherwise it keeps it and tries again the next time it runs.

The checkout is kept, and the reason listed, when it has

- modified or untracked files, stashes, or commits that are on no remote (commits only the reflog still knows count too),
- submodules, other worktrees, or files git is told to ignore changes of,
- ignored files, except those in the top-level `node_modules` and `.idea`, in `backend/node_modules`, `backend/dist` and `__pycache__` folders under `backend/helper`, and config files that a migration backup in your home directory holds unchanged,
- folders that cannot be read, or when git or any other check fails or prints a warning.

Run by hand in a terminal, the script asks whether to delete it anyway (default: no). The installer passes `--yes`, so it never asks and the checkout stays; the same applies to `--yes` or no terminal. The checkout is never deleted without git, when it is a symlink, does not look like the `stream-overlord` checkout, or contains your home directory or `~/.config/streambot`.

| Option | Meaning |
| --- | --- |
| `--source=/path` | the old checkout, when it is not found on its own; it has to contain `.env.conf` |
| `--keep-source` | migrate, but leave the checkout in place (the installer then leaves it too) |
| `--remove-source` | only delete the checkout of an already migrated install (same rules) |
| `--yes` | take the default answer of every question |

To remove a kept checkout later without a clone:

```sh
scripts=$(mktemp -d)
for file in lib.sh migrate-from-typescript.sh; do
  curl -fsSL "https://raw.githubusercontent.com/eliteSchwein/streambot-local-backend/main/scripts/$file" -o "$scripts/$file"
done
bash "$scripts/migrate-from-typescript.sh" --remove-source
```

## Package notes

The package's `postinst` must not restart `streambotbackend`: the update manager runs `apt-get install --only-upgrade` from inside the backend and restarts the service itself.
