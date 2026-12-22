#!/usr/bin/env python3
"""Runs the migration from the TypeScript backend against a temporary HOME with fake checkouts.

systemctl, sudo and curl are replaced by stubs that only log their arguments; nothing outside the
temporary directory is touched and no network is used.

Usage: python3 packaging/test-migration.py
STREAMBOT_TEST_SCRIPTS=/path/to/scripts tests another copy of the scripts.
"""
import hashlib
import os
import pty
import pwd
import select
import shutil
import signal
import subprocess
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

SCRIPTS = Path(os.environ.get("STREAMBOT_TEST_SCRIPTS") or Path(__file__).resolve().parent.parent / "scripts")
SCRIPTS_REPOSITORY = Path(__file__).resolve().parent.parent
MIGRATE = SCRIPTS / "migrate-from-typescript.sh"
SECRET = "s3cr3t-do-not-print"
ORIGIN = "https://github.com/eliteSchwein/stream-overlord.git"

ENV_CONF = f"""# TypeScript configuration
[twitch]
client_id: abc
client_secret: {SECRET}
[webserver]
port: 9000
[obs]
password: {SECRET}
[include extra.cfg]
ip: 10.0.0.1
[update_manager backend]
path: ~/stream-overlord
[include missing.cfg]
"""
EXTRA_CFG = f"""[wled desk]
token: {SECRET}
[include nested.cfg]
[include extra.cfg]
"""
NESTED_CFG = "[yolobox]\nenable: true\n"


def mode(path):
    return path.stat().st_mode & 0o777


class MigrationTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="streambot-migration-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.home = self.root / "home"
        self.bin = self.root / "bin"
        self.log = self.root / "stubs.log"
        self.config = self.home / ".config/streambot"
        self.env = self.config / ".env"
        self.checkout = self.home / "stream-overlord"
        self.unit = self.home / ".config/systemd/user/stream-overlord.service"
        self.marker = self.config / ".migrated-from-typescript"
        for directory in (self.home, self.bin, self.root / "tmp"):
            directory.mkdir()
        self.system_unit = self.root / "streambotbackend.service"
        self.progress = self.config / ".migrating-from-typescript"
        self.stub("systemctl", 'case "$*" in *is-active*) echo inactive; exit 3 ;; esac')
        # Swallows what is piped into tee and notes whether backend.env was still there at that moment.
        self.stub("sudo", 'if [ "$1" = tee ]; then cat >/dev/null\n'
                          '  [ ! -e "$HOME/.config/streambot/backend.env" ] || echo backend.env-present >>"$STUB_LOG"\n'
                          'fi')
        self.environment = {
            "HOME": str(self.home),
            "PATH": f"{self.bin}:/usr/local/bin:/usr/bin:/bin",
            "TMPDIR": str(self.root / "tmp"),
            "STUB_LOG": str(self.log),
            "STREAMBOT_SYSTEM_UNIT": str(self.system_unit),
            "STREAMBOT_EXAMPLE_ENV": str(self.root / "backend.env.example"),
            "USER": pwd.getpwuid(os.getuid()).pw_name,
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "LANG": "C.UTF-8",
        }

    # --- fixtures ---------------------------------------------------------------------------------

    def stub(self, name, body):
        path = self.bin / name
        path.write_text(f'#!/bin/sh\necho "{name} $*" >>"$STUB_LOG"\n{body}\n')
        path.chmod(0o755)

    def write(self, path, content="x\n"):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def git(self, directory, *arguments):
        identity = ["-c", "user.name=test", "-c", "user.email=test@example.invalid"]
        subprocess.run(["git", "-C", str(directory), *identity, *arguments],
                       env=self.environment, check=True, capture_output=True)

    def make_checkout(self, path=None, unit=True, origin=ORIGIN):
        path = path or self.checkout
        self.write(path / "package.json", "{}\n")
        self.write(path / "backend/src/index.ts")
        self.write(path / ".gitignore", "node_modules\n.idea\ndist\n__pycache__\n.env.conf\ntwitchTokens.json\n"
                                        ".credentials.conf\n.env.*.conf\ncredentials.cfg\nassets/*\ncompressed_assets\n")
        self.write(path / "extra.cfg", EXTRA_CFG)
        self.write(path / "nested.cfg", NESTED_CFG)
        self.git(path, "init", "-q", "-b", "main")
        self.git(path, "add", "-A")
        self.git(path, "commit", "-q", "-m", "initial")
        self.git(path, "remote", "add", "origin", origin)
        self.git(path, "update-ref", "refs/remotes/origin/main", "HEAD")
        self.write(path / ".env.conf", ENV_CONF)
        self.write(path / "twitchTokens.json", f'{{"token": "{SECRET}"}}\n')
        self.write(path / "backend/.credentials.conf", f"{SECRET}\n")
        for ignored in ("node_modules/a/index.js", "backend/node_modules/b.js", "backend/dist/index.js",
                        ".idea/workspace.xml", "backend/helper/__pycache__/a.pyc",
                        "backend/helper/bat/__pycache__/b.pyc"):
            self.write(path / ignored)
        if unit:
            self.write(self.unit, f"[Service]\nWorkingDirectory={str(path).replace(str(self.home), '%h')}\n")
        return path

    def run_script(self, *arguments, script=MIGRATE, status=0):
        result = subprocess.run(["bash", str(script), *arguments], env=self.environment, cwd=self.root,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                start_new_session=True, timeout=60)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, status, output)
        self.assertNotIn(SECRET, output)
        return output

    def run_in_terminal(self, answers, *arguments, script=MIGRATE):
        """Runs the script on a pseudo terminal; `answers` are (question, reply) pairs."""
        child, terminal = pty.fork()
        if child == 0:
            os.execve("/bin/bash", ["bash", str(script), *arguments], self.environment)
        output, pending, deadline = b"", list(answers), time.monotonic() + 60
        while time.monotonic() < deadline:
            if pending and pending[0][0].encode() in output:
                os.write(terminal, pending.pop(0)[1].encode() + b"\n")
            if select.select([terminal], [], [], 0.1)[0]:
                try:
                    chunk = os.read(terminal, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                output += chunk
        if time.monotonic() >= deadline:
            os.kill(child, signal.SIGKILL)  # an unexpected question would block forever
        status = os.waitpid(child, 0)[1]
        os.close(terminal)
        self.assertEqual(os.waitstatus_to_exitcode(status), 0, output)
        self.assertEqual(pending, [], output)
        self.assertNotIn(SECRET.encode(), output)
        return output.decode()

    def assert_untouched(self):
        """Nothing of the old install was changed or removed."""
        self.assertTrue(self.unit.exists())
        self.assertTrue(self.checkout.exists())
        self.assertFalse(self.env.exists())
        self.assertFalse(self.marker.exists())
        self.assertNotIn("disable", self.log.read_text() if self.log.exists() else "")

    def remote_commit(self):
        """Makes the current state count as pushed."""
        self.git(self.checkout, "add", "-A")
        self.git(self.checkout, "commit", "-q", "-m", "more")
        self.git(self.checkout, "update-ref", "refs/remotes/origin/main", "HEAD")

    def migrated_and_kept(self):
        """A migrated install whose clean checkout is still there."""
        self.make_checkout()
        self.run_script("--yes", "--keep-source")

    def backups(self):
        return sorted(self.home.glob("streambot-config-backup-*.tar.gz"))

    def reset(self):
        self.doCleanups()
        self.setUp()

    # --- conversion and backup --------------------------------------------------------------------

    def test_clean_checkout_is_converted_backed_up_and_deleted(self):
        self.make_checkout()
        self.write(self.config / "integrations.json", "{}\n")
        self.write(self.config / "assets/big.bin")

        output = self.run_script("--yes")

        self.assertFalse(self.checkout.exists(), output)
        self.assertFalse(self.unit.exists())
        converted = self.env.read_text()
        self.assertEqual(mode(self.env), 0o600)
        for expected in ("[wled desk]\ntoken: ", "[yolobox]\nenable: true\n", "[server]\nrestport: 9000\n"):
            self.assertIn(expected, converted)
        # The setting after the include stays in the section of the including file.
        self.assertIn(f"[obs]\npassword: {SECRET}\nip: 10.0.0.1\n", converted)
        for unexpected in ("include", "update_manager", "client_secret:", "stream-overlord\n"):
            self.assertNotIn(unexpected, converted)
        self.assertIn("Dropped the section [update_manager backend]", output)
        self.assertIn("[include missing.cfg]: the file does not exist", output)
        self.assertIn("[include extra.cfg]: it includes itself", output)
        self.assertEqual(list(self.config.glob(".env.tmp-*")), [])

        [archive] = self.backups()
        self.assertEqual(mode(archive), 0o600)
        with tarfile.open(archive) as backup:
            names = backup.getnames()
            original = backup.extractfile("typescript-checkout/.env.conf").read().decode()
        self.assertEqual(original, ENV_CONF)
        self.assertFalse(self.progress.exists())
        for name in ("extra.cfg", "nested.cfg", "twitchTokens.json", "backend/.credentials.conf"):
            self.assertIn(f"typescript-checkout/{name}", names)
        self.assertIn("streambot/integrations.json", names)
        self.assertNotIn("streambot/assets/big.bin", names)

        self.assertIn(f"source={self.checkout}\n", self.marker.read_text())
        self.assertIn("systemctl --user disable --now stream-overlord.service", self.log.read_text())
        self.assertEqual(list((self.root / "tmp").iterdir()), [], "staged secrets are removed")

        second = self.run_script("--yes")
        self.assertIn("nothing to migrate", second)
        self.assertEqual(self.env.read_text(), converted)
        self.assertEqual(len(self.backups()), 1)

    def test_existing_env_is_not_touched(self):
        self.make_checkout()
        self.write(self.env, "[server]\nrestport: 1\n")
        other = self.config / ".env.from-typescript"
        self.write(other, "old\n")
        other.chmod(0o644)

        self.run_script("--yes")

        self.assertEqual(self.env.read_text(), "[server]\nrestport: 1\n")
        self.assertIn("restport: 9000", other.read_text())
        self.assertEqual(mode(other), 0o600)

    def test_backend_env_is_renamed_before_the_conversion(self):
        self.make_checkout()
        self.write(self.config / "backend.env", "[server]\nrestport: 2\n")

        self.run_script("--yes")

        self.assertFalse((self.config / "backend.env").exists())
        self.assertEqual(self.env.read_text(), "[server]\nrestport: 2\n")
        self.assertEqual(mode(self.env), 0o600)
        self.assertTrue((self.config / ".env.from-typescript").is_file())

    def test_both_env_files_are_kept(self):
        self.make_checkout()
        self.write(self.config / "backend.env", "old\n")
        self.write(self.env, "new\n")

        output = self.run_script("--yes")

        self.assertEqual((self.config / "backend.env").read_text(), "old\n")
        self.assertEqual(self.env.read_text(), "new\n")
        self.assertIn(".env is used", output)

    def test_failed_backup_changes_nothing(self):
        self.make_checkout()
        self.write(self.config / "backend.env", "old\n")
        self.stub("tar", "exit 2")

        self.run_script("--yes", status=1)

        self.assertTrue(self.unit.exists())
        self.assertTrue(self.checkout.exists())
        self.assertTrue((self.config / "backend.env").exists())
        self.assertFalse(self.env.exists())
        self.assertFalse(self.marker.exists())
        self.assertNotIn("disable", self.log.read_text() if self.log.exists() else "")

    # --- what keeps a checkout --------------------------------------------------------------------

    def test_unsaved_work_keeps_the_checkout(self):
        def unpushed(path):
            self.write(path / "new.ts")
            self.git(path, "add", "new.ts")
            self.git(path, "commit", "-q", "-m", "local work")

        def stash(path):
            self.write(path / "package.json", "changed\n")
            self.git(path, "stash", "-q")

        def assumed_unchanged(path):
            self.git(path, "update-index", "--assume-unchanged", "package.json")
            self.write(path / "package.json", "changed\n")

        cases = {
            "package.json": lambda path: self.write(path / "package.json", "changed\n"),
            "untracked.txt": lambda path: self.write(path / "untracked.txt"),
            "Stashes": stash,
            "local work": unpushed,
            "assets/alert.mp4": lambda path: self.write(path / "assets/alert.mp4"),
            "git is told to ignore": assumed_unchanged,
            "Other worktrees": lambda path: self.git(path, "worktree", "add", "-q", "--detach",
                                                     str(self.root / "worktree")),
        }
        for expected, change in cases.items():
            with self.subTest(expected):
                self.reset()
                change(self.make_checkout())
                output = self.run_script("--yes")
                self.assertTrue(self.checkout.exists(), output)
                self.assertIn(expected, output)
                self.assertIn("Kept", output)
                self.assertTrue(self.marker.exists())

    def test_interactive_question_defaults_to_keeping(self):
        self.write(self.make_checkout() / "untracked.txt")
        self.run_in_terminal([("Migrate it", "y"), ("Delete it anyway?", "")])
        self.assertTrue(self.checkout.exists())

        output = self.run_in_terminal([("Delete it anyway?", "y")])
        self.assertIn("untracked.txt", output)
        self.assertFalse(self.checkout.exists())

    def test_git_failure_keeps_the_checkout(self):
        self.make_checkout()
        self.stub("git", "exit 128")

        output = self.run_script("--yes")

        self.assertTrue(self.checkout.exists())
        self.assertIn("git cannot read it", output)

    def test_failing_removal_only_warns(self):
        locked = self.make_checkout() / "node_modules/a"
        locked.chmod(0o500)
        self.addCleanup(lambda: locked.exists() and locked.chmod(0o700))

        output = self.run_script("--yes")

        self.assertIn("Could not delete all of", output)
        self.assertTrue(self.marker.exists())

    # --- removal on its own -----------------------------------------------------------------------

    def test_keep_source_then_remove_source(self):
        custom = self.make_checkout(self.home / "projects/bot")

        self.run_script("--yes", "--keep-source", f"--source={custom}/")
        self.assertTrue(custom.exists())
        self.assertIn(f"source={custom}\n", self.marker.read_text())

        # Edited after the backup: the archive no longer holds it.
        self.write(custom / ".env.conf", ENV_CONF + "# edited\n")
        output = self.run_script("--yes", "--remove-source")
        self.assertIn("Ignored files without a backup", output)
        self.assertTrue(custom.exists())

        self.write(custom / ".env.conf", ENV_CONF)
        self.run_script("--yes", "--remove-source")
        self.assertFalse(custom.exists())
        self.assertIn("no old checkout", self.run_script("--yes", "--remove-source"))

    def test_remove_source_needs_a_finished_migration(self):
        self.make_checkout()
        self.run_script("--yes", "--remove-source", status=1)
        self.assertTrue(self.checkout.exists())
        self.assertTrue(self.unit.exists())

    def test_old_marker_holds_only_a_date(self):
        self.make_checkout(unit=False)
        self.write(self.marker, "2026-01-01T00:00:00+00:00\n")

        # No backup holds the originals, so they are listed and the checkout stays.
        output = self.run_script("--yes")
        self.assertIn("its checkout is still there", output)
        self.assertIn(".env.conf", output)
        self.assertTrue(self.checkout.exists())
        self.assertEqual(self.backups(), [])

        for name in (".env.conf", "twitchTokens.json", "backend/.credentials.conf"):
            (self.checkout / name).unlink()
        self.run_script("--yes")
        self.assertFalse(self.checkout.exists())
        self.assertIn("nothing to migrate", self.run_script("--yes"))

    def test_keep_source_does_not_offer_the_removal(self):
        self.make_checkout(unit=False)
        self.write(self.marker, "2026-01-01T00:00:00+00:00\n")
        self.assertIn("nothing to migrate", self.run_script("--yes", "--keep-source"))
        self.assertTrue(self.checkout.exists())

    def test_unsafe_paths_are_refused(self):
        self.write(self.marker, "2026-01-01T00:00:00+00:00\n")
        clean = self.make_checkout(self.home / "real", unit=False)
        link = self.home / "link"
        link.symlink_to(clean)
        foreign = self.make_checkout(self.home / "foreign", unit=False, origin="https://example.invalid/other.git")
        # Each of these passes for a checkout, apart from where it is.
        self.make_checkout(self.home, unit=False)
        self.make_checkout(self.config.parent, unit=False)

        cases = {
            "/": "your home directory or one of its parents",
            str(self.home): "your home directory or one of its parents",
            str(self.root): "your home directory or one of its parents",
            str(self.config.parent): "it contains",
            str(link): "symbolic link",
            f"{link}/": "symbolic link",
            str(foreign): "origin is not a stream-overlord repository",
            str(clean / "backend"): "does not look like",
        }
        for path, reason in cases.items():
            with self.subTest(path):
                output = self.run_script("--yes", "--remove-source", f"--source={path}")
                self.assertIn(reason, output)
                self.assertTrue(Path(path).exists())
        self.assertTrue((clean / "package.json").exists())

    def test_mistyped_option_is_refused(self):
        self.make_checkout()
        self.run_script("--yes", "--keep-soruce", status=1)
        self.run_script("--yes", "--keep-source", "--remove-source", status=1)
        self.assertTrue(self.unit.exists())

    # --- conversion rules -------------------------------------------------------------------------

    def convert(self, env_conf, files=()):
        """Converts `env_conf`; returns the sections of the written .env without its header comments."""
        self.make_checkout()
        for name, content in files:
            self.write(self.checkout / name, content)
        self.write(self.checkout / ".env.conf", env_conf)
        self.output = self.run_script("--yes", "--keep-source")
        return "".join(line for line in self.env.read_text().splitlines(True) if not line.startswith("#"))

    def test_comments_are_stripped_like_the_typescript_parser(self):
        converted = self.convert("""# file comment
[webserver]
port: 8105 # rest port
[websocket]
port: 8100#ws
[twitch]
test_mode: false # live
[redis]
host: localhost # the local one
port: 6380 # other
[wled desk] # this header was never read
[theme]
color: '10e8cb'
hash: '#10e8cb'
double: "a#b"
# [ignored]
""")
        self.assertEqual(converted, """
[twitch]
test_mode: false

[theme]
color: '10e8cb'
hash: 
double: "a

[server]
wsport: 8100
restport: 8105

[cache]
backend: redis
redis_url: redis://localhost:6380/
""")
        self.assertIn("[theme] hash: '#' starts a comment", self.output)
        self.assertIn(".env.conf line 11: the TypeScript backend did not read it either", self.output)

    def test_empty_values_are_left_out(self):
        converted = self.convert("""[webserver]
port:
[server]
wsport: ''
[twitch]
test_mode: # unset
[cache]
backend:
[redis]
host:
port: ""
""")
        self.assertEqual(converted, """
[server]

[twitch]

[cache]
backend: redis
redis_url: redis://localhost:6379/
""")

    def test_later_sections_replace_earlier_ones_and_includes_merge(self):
        converted = self.convert("""stray: before any section
[obs]
ip: 1
password: old
[obs]
ip: 2
[wled a]
ip: 3
[include more.cfg]
name: still a
""", [("more.cfg", "lost: x\n[wled a]\nleds: 4\n[wled b]\nip: 5\n")])
        self.assertEqual(converted, """
[obs]
ip: 2

[wled a]
ip: 3
leds: 4
name: still a

[wled b]
ip: 5
""")

    def test_invalid_values_stop_before_any_change(self):
        cases = {
            "[server] restport (from [webserver] port)": f"[webserver]\nport: {SECRET}\n",
            "[server] wsport (from [websocket] port)": "[websocket]\nport: 70000\n",
            "[server] restport has": "[server]\nrestport: 0\n",
            "[twitch] test_mode": f"[twitch]\ntest_mode: {SECRET}\n",
            "[cache] backend": f"[cache]\nbackend: {SECRET}\n",
        }
        for expected, env_conf in cases.items():
            with self.subTest(expected):
                self.reset()
                self.make_checkout()
                self.write(self.checkout / ".env.conf", env_conf)
                self.write(self.config / "backend.env", "old\n")
                output = self.run_script("--yes", status=1)
                self.assertIn(expected, output)
                self.assertIn("Nothing was changed", output)
                self.assert_untouched()
                self.assertTrue((self.config / "backend.env").exists())
                self.assertEqual(self.backups(), [])

    # --- what else must not be lost ---------------------------------------------------------------

    def test_only_exact_locations_count_as_generated(self):
        for name in ("assets/dist/alert.mp4", "assets/node_modules/clip.mp4", "assets/__pycache__/a.mp4",
                     "compressed_assets/dist/a.mp4", "compressed_assets/.idea/a.mp4",
                     "backend/src/node_modules/a.js", "helper/__pycache__/a.pyc", "backend/.idea/a.xml",
                     "overlay/dist/a.js"):
            with self.subTest(name):
                self.reset()
                self.write(self.make_checkout() / name)
                output = self.run_script("--yes")
                self.assertTrue((self.checkout / name).exists(), output)
                self.assertIn(name, output)

    def test_commit_only_in_the_reflog_keeps_the_checkout(self):
        self.make_checkout()
        self.write(self.checkout / "new.ts")
        self.git(self.checkout, "add", "new.ts")
        self.git(self.checkout, "commit", "-q", "-m", "reset away")
        self.git(self.checkout, "reset", "-q", "--hard", "HEAD~1")

        output = self.run_script("--yes")

        self.assertTrue(self.checkout.exists())
        self.assertIn("reset away", output)

    def test_submodule_keeps_the_checkout(self):
        self.make_checkout()
        library = self.root / "library"
        self.write(library / "a.txt")
        self.git(library, "init", "-q", "-b", "main")
        self.git(library, "add", "-A")
        self.git(library, "commit", "-q", "-m", "library")
        self.git(self.checkout, "-c", "protocol.file.allow=always", "submodule", "add", "-q", str(library), "lib")
        self.remote_commit()

        output = self.run_script("--yes")

        self.assertTrue(self.checkout.exists())
        self.assertIn("Submodules", output)

    def test_unreadable_folder_keeps_the_checkout(self):
        locked = self.make_checkout() / "node_modules/a"
        locked.chmod(0)
        self.addCleanup(lambda: locked.exists() and locked.chmod(0o700))

        output = self.run_script("--yes")

        self.assertIn("Folders that cannot be read", output)
        self.assertIn(str(locked), output)
        self.assertTrue((self.checkout / "package.json").exists())

    def test_one_failing_check_keeps_the_checkout(self):
        stubs = {
            "status exits": ("git", 'case "$*" in *" status "*) exit 128 ;; esac'),
            "status warns": ("git", 'case "$*" in *" status "*) echo "warning: something" >&2 ;; esac'),
            "stash list": ("git", 'case "$*" in *" stash list"*) exit 128 ;; esac'),
            "log": ("git", 'case "$*" in *" log "*) exit 128 ;; esac'),
            "worktree list": ("git", 'case "$*" in *" worktree list"*) exit 128 ;; esac'),
            "ignored files": ("git", 'case "$*" in *" --others "*) exit 128 ;; esac'),
            "backup comparison": ("python3", 'case "$*" in *" unsaved "*) exit 1 ;; esac'),
            "no temporary folder": ("mktemp", "exit 1"),
        }
        for label, (name, body) in stubs.items():
            with self.subTest(label):
                self.reset()
                self.migrated_and_kept()
                self.stub(name, f'{body}\nexec /usr/bin/{name} "$@"')
                output = self.run_script("--yes", "--remove-source")
                self.assertTrue(self.checkout.exists(), output)
                self.assertIn("Keep", output.replace("Kept", "Keep"))

    def test_missing_git_keeps_the_checkout(self):
        self.migrated_and_kept()
        tools = self.root / "tools"
        tools.mkdir()
        for tool in Path("/usr/bin").iterdir():
            if not tool.name.startswith("git"):
                (tools / tool.name).symlink_to(tool)
        self.environment["PATH"] = f"{self.bin}:{tools}"

        output = self.run_script("--yes", "--remove-source")

        self.assertTrue(self.checkout.exists())
        self.assertIn("git is not installed", output)

    def test_folder_inside_another_repository_is_refused(self):
        self.migrated_and_kept()
        nested = self.checkout / "nested"
        self.write(nested / "package.json")
        self.write(nested / "backend/a.ts")
        self.remote_commit()

        output = self.run_script("--yes", "--remove-source", f"--source={nested}")

        self.assertIn("not the top level of its own git repository", output)
        self.assertTrue(nested.exists())

    def test_removal_failure_does_not_suggest_blind_deletion(self):
        locked = self.make_checkout() / "node_modules/a"
        locked.chmod(0o500)
        self.addCleanup(lambda: locked.exists() and locked.chmod(0o700))

        output = self.run_script("--yes")

        self.assertLess(output.index("Look at what is left first"), output.index("sudo rm -rf"))

    # --- arguments, order and failures ------------------------------------------------------------

    def test_explicit_source_needs_an_env_conf(self):
        self.make_checkout()
        empty = self.home / "empty"
        empty.mkdir()
        for argument in (f"--source={empty}", f"--source={self.home}/typo", "--source=", "--source",
                         f"--source={self.checkout}\n"):
            with self.subTest(argument):
                self.run_script("--yes", argument, status=1)
                self.assert_untouched()
                self.assertEqual(self.backups(), [])

    def test_backend_that_cannot_be_stopped_is_left_alone(self):
        for state in ("echo active", "echo activating", 'echo "Failed to connect to bus" >&2; exit 1'):
            with self.subTest(state):
                self.reset()
                custom = self.make_checkout(self.home / "projects/bot")
                self.stub("systemctl", f'case "$*" in *is-active*) {state} ;; *) exit 1 ;; esac')

                output = self.run_script("--yes", status=1)

                self.assertIn("Could not confirm", output)
                self.assertTrue(self.unit.exists())
                self.assertTrue(custom.exists())
                self.assertFalse(self.marker.exists())
                self.assertIn(f"source={custom}\n", self.progress.read_text())

                self.stub("systemctl", 'case "$*" in *is-active*) echo inactive ;; esac')
                self.run_script("--yes")
                self.assertFalse(custom.exists())
                self.assertFalse(self.progress.exists())

    def test_failed_conversion_leaves_the_services(self):
        self.make_checkout()
        self.stub("python3", 'case "$*" in *" convert "*) exit 1 ;; esac\nexec /usr/bin/python3 "$@"')
        self.run_script("--yes", status=1)
        self.assert_untouched()

    def test_rerun_after_a_late_failure_keeps_the_custom_path(self):
        custom = self.make_checkout(self.home / "projects/bot", unit=False)
        self.write(self.unit, "[Service]\nWorkingDirectory=%h/elsewhere\n")
        self.stub("sudo", "exit 1")

        self.run_script("--yes", f"--source={custom}", status=1)
        self.assertFalse(self.unit.exists())
        self.assertFalse(self.marker.exists())
        self.assertIn("not migrated yet", self.run_script("--remove-source", status=1))

        self.stub("sudo", "exit 0")
        output = self.run_script("--yes")
        self.assertFalse(custom.exists(), output)
        self.assertIn(f"source={custom}\n", self.marker.read_text())
        self.assertFalse(self.progress.exists())
        self.assertFalse((self.config / ".env.from-typescript").exists())

    def test_standalone_run_points_at_an_old_service_unit(self):
        self.make_checkout()
        self.write(self.system_unit, "[Service]\nExecStart=/usr/bin/streambot-local-backend\n")
        self.assertIn("Run the installer now", self.run_script("--yes"))

        self.reset()
        self.make_checkout()
        self.write(self.system_unit, "Environment=STREAMBOT_CONFIG=/x/.env\n")
        self.assertNotIn("Run the installer now", self.run_script("--yes"))

    # --- an existing configuration ----------------------------------------------------------------

    def test_untouched_config_is_replaced(self):
        current = (SCRIPTS_REPOSITORY / ".env.example").read_text()
        released = current.replace("~/.config/streambot/.env", "~/.config/streambot/backend.env")
        self.assertEqual(hashlib.sha256(released.encode()).hexdigest(),
                         "2537efada471b98e3e51f76295c92ad2b1149872044a4f8135ef48156f134390", "v0.0.1 example")
        packaged = "# a later example\n"
        cases = {
            "empty .env": (".env", ""),
            "packaged example": (".env", packaged),
            "current example": (".env", current),
            "v0.0.1 example": (".env", released),
            "v0.0.1 backend.env": ("backend.env", released),
        }
        for label, (name, content) in cases.items():
            with self.subTest(label):
                self.reset()
                self.make_checkout()
                self.write(self.root / "backend.env.example", packaged)
                self.write(self.config / name, content)

                output = self.run_script("--yes")

                self.assertIn("restport: 9000", self.env.read_text(), output)
                self.assertEqual(mode(self.env), 0o600)
                self.assertFalse((self.config / ".env.from-typescript").exists())
                self.assertFalse(self.checkout.exists(), output)

    def test_no_migrate_then_migrate_applies_the_configuration(self):
        self.make_checkout()
        self.run_script("--yes", "--no-migrate", script=self.installer(port=1))
        self.assertEqual(self.env.read_text(), "")

        self.run_script("--yes", "--migrate", script=self.installer())

        self.assertIn("restport: 9000", self.env.read_text())
        self.assertFalse(self.checkout.exists())

    def test_customised_config_keeps_the_checkout(self):
        def symlinked():
            self.write(self.root / "dotfiles.env", "")
            self.config.mkdir(parents=True)
            self.env.symlink_to(self.root / "dotfiles.env")

        for label, customise in {"edited": lambda: self.write(self.env, "[server]\nrestport: 1\n"),
                                 "symlinked": symlinked}.items():
            with self.subTest(label):
                self.reset()
                self.make_checkout()
                customise()

                output = self.run_script("--yes")

                self.assertTrue(self.checkout.exists(), output)
                self.assertEqual(self.env.is_symlink(), label == "symlinked")
                self.assertIn("NOT in use", output.split("Migration finished.")[1])
                self.assertIn("keep=config", self.marker.read_text())

                again = self.run_script("--yes")
                self.assertTrue(self.checkout.exists(), again)
                self.run_script("--yes", "--remove-source")
                self.assertFalse(self.checkout.exists())

    def test_installer_keeps_the_checkout_of_an_unapplied_configuration(self):
        self.make_checkout()
        self.write(self.env, "[server]\nrestport: 9100\n")

        output = self.run_script("--yes", script=self.installer(port=9100))

        self.assertTrue(self.checkout.exists(), output)
        self.assertIn("NOT in use", output.split("Installation finished.")[1])
        self.assertNotIn("removal=pending", self.marker.read_text())

    def test_old_unit_gets_the_configuration_through_the_installer(self):
        released = (SCRIPTS_REPOSITORY / ".env.example").read_text().replace(
            "~/.config/streambot/.env", "~/.config/streambot/backend.env")
        for label, content in {"example": released, "customised": "[server]\nrestport: 9100\n"}.items():
            with self.subTest(label):
                self.reset()
                self.make_checkout()
                self.write(self.system_unit, "[Service]\n")
                self.write(self.config / "backend.env", content)

                output = self.run_script("--yes")

                self.assertFalse(self.env.exists(), output)
                in_use = (self.config / "backend.env").read_text()
                self.assertIn("restport: 9000" if label == "example" else "restport: 9100", in_use)

                self.run_script("--yes", script=self.installer())
                self.assertEqual(self.env.read_text(), in_use)

    def test_rerun_rewrites_only_its_own_configuration(self):
        for edited in (False, True):
            with self.subTest(edited=edited):
                self.reset()
                self.make_checkout()
                self.stub("sudo", "exit 1")
                self.run_script("--yes", status=1)
                self.assertIn("restport: 9000", self.env.read_text())

                self.write(self.checkout / ".env.conf", "[webserver]\nport: 9200\n")
                if edited:
                    self.write(self.env, "[server]\nrestport: 1\n")
                self.stub("sudo", "exit 0")
                # A rerun that fails before converting must not lose the checksum.
                self.stub("python3", 'case "$*" in *" convert "*) exit 1 ;; esac\nexec /usr/bin/python3 "$@"')
                self.run_script("--yes", status=1)
                (self.bin / "python3").unlink()
                self.run_script("--yes")

                self.assertIn("restport: 1" if edited else "restport: 9200", self.env.read_text())
                self.assertEqual(self.checkout.exists(), edited)

    # --- finding the checkout ---------------------------------------------------------------------

    def test_unit_running_in_the_backend_folder(self):
        custom = self.make_checkout(self.home / "projects/bot", unit=False)
        self.write(self.unit, "[Service]\nWorkingDirectory=%h/projects/bot/backend/\n")

        self.run_script("--yes")

        self.assertIn("restport: 9000", self.env.read_text())
        self.assertFalse(custom.exists())

    def test_unit_without_a_findable_checkout_stops(self):
        custom = self.make_checkout(self.home / "projects/bot", unit=False)
        for unit in ("[Service]\nWorkingDirectory=%h/elsewhere\n", "[Service]\n"):
            with self.subTest(unit):
                self.write(self.unit, unit)
                output = self.run_script("--yes", status=1)
                self.assertIn("--source=", output)
                self.assertTrue(self.unit.exists())
                self.assertFalse(self.marker.exists())
                self.assertEqual(self.backups(), [])
                self.assertTrue(custom.exists())

    def test_stale_recorded_source_is_ignored(self):
        for unit in (True, False):
            with self.subTest(unit=unit):
                self.reset()
                self.make_checkout(unit=unit)
                stale = self.home / "gone"
                stale.mkdir()
                self.write(self.progress, f"source={stale}\n")

                self.run_script("--yes")

                self.assertIn("restport: 9000", self.env.read_text())
                self.assertFalse(self.checkout.exists())
                self.assertIn(f"source={self.checkout}\n", self.marker.read_text())

    # --- installer --------------------------------------------------------------------------------

    def installer(self, port=9000, before_service=""):
        """install.sh without its Debian check, running only the steps around the migration.

        The backend answers on `port` only; 9000 is the port of the fake checkout's configuration."""
        scripts = self.root / "scripts"
        shutil.rmtree(scripts, ignore_errors=True)
        shutil.copytree(SCRIPTS, scripts)
        with (scripts / "lib.sh").open("a") as library:
            library.write("require_trixie() { :; }\n")
        source = (scripts / "install.sh").read_text()
        functions, separator, main = source.partition("\nquestions\nsetup_apt\n")
        summary = main[main.index("\necho\nok_msg"):]
        self.assertTrue(separator)
        (scripts / "install.sh").write_text(
            f"{functions}\nquestions\nmigrate_legacy\nwrite_config\n{before_service}\ninstall_service\n"
            f"wait_for_backend\nfinish_migration\n{summary}")
        self.stub("sleep", "exit 0")
        self.stub("curl", f'case "$*" in *"127.0.0.1:{port}/status"*) exit 0 ;; esac\nexit 7')
        return scripts / "install.sh"

    def test_installer_deletes_the_checkout_once_the_backend_answers(self):
        self.make_checkout()

        output = self.run_script("--yes", script=self.installer())

        self.assertFalse(self.checkout.exists(), output)
        self.assertIn(":9000/commander", output)
        self.assertNotIn("removal=pending", self.marker.read_text())

    def test_installer_finishes_the_removal_on_a_rerun(self):
        self.make_checkout()

        output = self.run_script("--yes", script=self.installer(port=1))
        self.assertTrue(self.checkout.exists())
        self.assertIn("checkout was kept", output)
        self.assertIn("--remove-source", output)
        self.assertIn("removal=pending", self.marker.read_text())

        output = self.run_script("--yes", script=self.installer())
        self.assertFalse(self.checkout.exists(), output)

    def test_installer_aborted_after_the_migration_removes_on_a_rerun(self):
        self.make_checkout()
        self.run_script("--yes", status=1, script=self.installer(before_service="false"))
        self.assertTrue(self.checkout.exists())

        self.run_script("--yes", script=self.installer())
        self.assertFalse(self.checkout.exists())

    def test_installer_continues_a_half_done_migration(self):
        custom = self.make_checkout(self.home / "projects/bot")
        self.stub("systemctl", 'case "$*" in *is-active*) echo inactive ;; *list-unit*) echo stream-overlord-neopixel ;; esac')
        self.stub("sudo", '[ "$1" != systemctl ] || exit 1\n[ "$1" != tee ] || cat >/dev/null')
        self.run_script("--yes", status=1, script=self.installer())
        self.assertFalse(self.unit.exists())

        self.stub("sudo", '[ "$1" != tee ] || cat >/dev/null')
        self.run_script("--yes", script=self.installer())
        self.assertFalse(custom.exists())

    def test_installer_leaves_a_deliberately_kept_checkout(self):
        self.migrated_and_kept()

        output = self.run_script("--yes", script=self.installer())

        self.assertTrue(self.checkout.exists())
        self.assertNotIn("checkout", output)

    def test_no_migrate_suppresses_a_pending_removal(self):
        self.make_checkout()
        self.run_script("--yes", "--from-installer")

        self.run_script("--yes", "--no-migrate", script=self.installer())

        self.assertTrue(self.checkout.exists())
        self.assertIn("removal=pending", self.marker.read_text())

    def test_declining_the_migration_suppresses_a_pending_removal(self):
        self.make_checkout()
        self.run_script("--yes", "--from-installer")
        self.write(self.progress, "source=\n")

        output = self.run_in_terminal([("Migrate it", "n"), ("Install Streambot Touch", "n")],
                                      script=self.installer())

        self.assertTrue(self.checkout.exists())
        self.assertNotIn("could not be removed", output, "no removal is attempted")

    def test_from_installer_never_removes_by_itself(self):
        self.migrated_and_kept()

        self.run_script("--yes", "--from-installer")

        self.assertTrue(self.checkout.exists())

    def test_keeping_on_request_ends_the_pending_removal(self):
        self.make_checkout()
        self.run_script("--yes", script=self.installer(port=1))
        self.run_script("--yes", "--keep-source")

        self.run_script("--yes", script=self.installer())

        self.assertTrue(self.checkout.exists())

    def test_installer_asks_only_once_about_unsaved_work(self):
        self.write(self.make_checkout() / "untracked.txt")
        self.assertIn("untracked.txt", self.run_script("--yes", script=self.installer()))
        self.assertNotIn("untracked.txt", self.run_script("--yes", script=self.installer()))
        self.assertTrue(self.checkout.exists())

    def test_installer_renames_backend_env_together_with_the_unit(self):
        self.write(self.config / "backend.env", "[server]\nrestport: '9100'\n")

        output = self.run_script("--yes", script=self.installer(port=9100))

        self.assertIn("backend.env-present", self.log.read_text(), "the unit is written first")
        self.assertIn("The backend is running", output)
        self.assertEqual(self.env.read_text(), "[server]\nrestport: '9100'\n")
        self.assertFalse((self.config / "backend.env").exists())

    def test_installer_keeps_backend_env_until_the_unit_is_installed(self):
        self.write(self.config / "backend.env", "old\n")
        self.run_script("--yes", status=1, script=self.installer(before_service="false"))
        self.assertTrue((self.config / "backend.env").exists())
        self.assertFalse(self.env.exists())

    def test_installer_migration_does_not_override_backend_env(self):
        self.make_checkout()
        self.write(self.config / "backend.env", "[server]\nrestport: 9100\n")

        self.run_script("--yes", script=self.installer(port=9100))

        self.assertEqual(self.env.read_text(), "[server]\nrestport: 9100\n")
        self.assertIn("restport: 9000", (self.config / ".env.from-typescript").read_text())

    def test_installer_migration_leaves_backend_env_to_the_installer(self):
        self.make_checkout()
        self.write(self.config / "backend.env", "old\n")

        self.run_script("--yes", status=1, script=self.installer(before_service="false"))

        self.assertEqual((self.config / "backend.env").read_text(), "old\n")
        self.assertFalse(self.env.exists())

    def test_installer_probes_the_default_port(self):
        output = self.run_script("--yes", script=self.installer(port=8105))
        self.assertIn("The backend is running", output)
        self.assertIn(":8105/commander", output)


if __name__ == "__main__":
    unittest.main()
