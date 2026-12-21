#!/usr/bin/env python3
"""Verify that the installed executable can load runtime config and serve status."""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
from urllib.request import urlopen


def available_ports():
    with socket.socket() as rest, socket.socket() as websocket:
        rest.bind(("127.0.0.1", 0))
        websocket.bind(("127.0.0.1", 0))
        return rest.getsockname()[1], websocket.getsockname()[1]


def check_status(process, port):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Backend exited with status {process.returncode}")
        try:
            with urlopen(f"http://127.0.0.1:{port}/api/status", timeout=1) as response:
                status = json.load(response)["data"]
        except OSError:
            time.sleep(0.1)
            continue
        if not isinstance(status["ready"], bool) or not status["components"]:
            raise RuntimeError(f"Unexpected startup status: {status!r}")
        return
    raise RuntimeError("Backend did not serve status on its configured port")


def main(executable):
    with tempfile.TemporaryDirectory(prefix="streambot-smoke-") as directory:
        directory = Path(directory)
        rest, websocket = available_ports()
        config = directory / "backend.env"
        config.write_text(
            f"[cache]\nbackend: file\nfile_path: {directory / 'cache.json'}\n"
            f"[server]\nrestport: {rest}\nwsport: {websocket}\n"
        )
        log_path = directory / "backend.log"
        with log_path.open("w") as log:
            process = subprocess.Popen(
                [str(executable.resolve())],
                cwd=directory,
                env={**os.environ, "STREAMBOT_CONFIG": str(config)},
                stdout=log,
                stderr=subprocess.STDOUT,
            )
            try:
                check_status(process, rest)
            except Exception:
                print(log_path.read_text(), file=sys.stderr)
                raise
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
    print("Backend served startup status using the supplied configuration.")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
