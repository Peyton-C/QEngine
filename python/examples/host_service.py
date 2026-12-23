"""Give an isolated guest one service of the host and nothing else: serve a file
on a loopback port, fetch it in the guest, and show that another loopback port,
which any guest on the default network reaches at 10.0.2.2, is out of reach.

    uv run --project python python python/examples/host_service.py acvg-3.11.0 \
        --out build/host-service.1

Works for any family whose application qengine knows, with wget in the guest.
Assertions are this script's; the client only reports.
"""

import argparse
import sys
import tempfile
import threading
import uuid
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from first_slice import wait_for_app

from qengine_client import QEngine, QEngineError


def serve(directory: str) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer(("127.0.0.1", 0), partial(SimpleHTTPRequestHandler, directory=directory))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def fetch(s, url: str) -> dict:
    # MPC's guests have no curl, and BusyBox's wget no long options.
    return s.exec(["wget", "-q", "-T", "10", "-O", "-", url], check=False, timeout=180)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("instance")
    ap.add_argument("--out", required=True)
    ap.add_argument("--accel", default="tcg")
    ap.add_argument("--lease", default="30m")
    ap.add_argument("--qengine", default="qengine")
    a = ap.parse_args()

    q = QEngine(binary=a.qengine)
    with tempfile.TemporaryDirectory() as d:
        content = uuid.uuid4().hex
        (Path(d) / "file").write_text(content)
        # Both serve the same file, so only the network tells them apart.
        given, other = serve(d), serve(d)
        try:
            with q.session(a.instance, out=a.out, stop_force=True, lease=a.lease, require_accel=a.accel,
                           ephemeral=True, display="vnc", audio_backend="none", network="isolated",
                           host_service=f"tcp:8080:127.0.0.1:{given.server_port}") as s:
                print("session", s.id, file=sys.stderr)
                wait_for_app(s, 600)
                address = s.started["network"]["host_services"][0]["guest"]
                got = fetch(s, f"http://{address}/file")
                assert got["exit_code"] == 0 and got["stdout"] == content, got
                print(address, "serves the file:", got["stdout"])
                refused = fetch(s, f"http://10.0.2.2:{other.server_port}/file")
                assert refused["exit_code"] != 0 and content not in refused["stdout"], refused
                print(f"10.0.2.2:{other.server_port} is out of reach: {refused['stderr'].strip()}")
        except QEngineError as e:
            print(f"failed: {type(e).__name__}: {e}", file=sys.stderr)
            return 1
        finally:
            for server in (given, other):
                server.shutdown()
                server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
