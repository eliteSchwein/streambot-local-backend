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
2. Installs the `streambot-backend` package, clones the admin panel and the overlay into `~/.local/share/streambot/` (the update manager keeps them current) and creates `~/.config/streambot/backend.env` when missing.
3. Sets up PostgreSQL (database `streambot`, peer authentication), Redis as a cache, MediaMTX and Coral access. NeoPixel strips need no daemon; the backend user is added to the `gpio` group (see PORTING.md for the device setup).
4. Writes the sudo rules (`/etc/sudoers.d/streambot-update-manager`: restart the services, update the Streambot packages) and the polkit rule for reboot/power-off.
5. Installs and starts the `streambotbackend` system service (it runs as your user). The admin panel is at `http://<host>:8105/commander`.

Running it again updates everything in place; existing configuration is kept.

## Migrating from the TypeScript backend

The installer detects an old install (the `stream-overlord` user service, `~/stream-overlord/.env.conf`) and offers to run `scripts/migrate-from-typescript.sh`, which can also be run by itself. It

- backs up `~/.config/streambot` (without the asset folders) to `~/streambot-config-backup-<date>.tar.gz`,
- stops and removes the old user service,
- converts `.env.conf` to `~/.config/streambot/backend.env` (`[redis]` becomes `[cache]`, `[websocket]`/`[webserver]` ports become `[server]`; `client_secret` and the `channels` list are left out because Twitch login now runs through the cloud; an existing `backend.env` is never overwritten),
- removes the old NeoPixel daemon (`stream-overlord-neopixel`), which would otherwise compete for the pins, and the old sudo and polkit rules.

Macros, assets, settings, `integrations.json` and the database are shared and used as they are. The old checkout is left in place; delete it once the new backend works. After the migration, connect the Twitch account in the cloud.

## Package notes

The package's `postinst` must not restart `streambotbackend`: the update manager runs `apt-get install --only-upgrade` from inside the backend and restarts the service itself.
