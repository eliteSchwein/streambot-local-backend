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
from urllib.error import HTTPError
from urllib.request import urlopen


def available_ports():
    with socket.socket() as rest, socket.socket() as websocket, socket.socket() as mcp:
        sockets = (rest, websocket, mcp)
        for item in sockets:
            item.bind(("127.0.0.1", 0))
        return [item.getsockname()[1] for item in sockets]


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


def check_mcp_needs_token(port):
    deadline = time.monotonic() + 5
    while True:
        try:
            urlopen(f"http://127.0.0.1:{port}/mcp", data=b"{}", timeout=1)
        except HTTPError as error:
            if error.code == 401:
                return
            raise RuntimeError(f"MCP answered {error.code} without a token") from error
        except OSError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.1)
            continue
        raise RuntimeError("MCP server accepted a request without a token")


def main(executable):
    with tempfile.TemporaryDirectory(prefix="streambot-smoke-") as directory:
        directory = Path(directory)
        rest, websocket, mcp = available_ports()
        config = directory / "backend.env"
        config.write_text(
            f"[cache]\nbackend: file\nfile_path: {directory / 'cache.json'}\n"
            f"[server]\nrestport: {rest}\nwsport: {websocket}\nmcpport: {mcp}\n"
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
                check_mcp_needs_token(mcp)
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
