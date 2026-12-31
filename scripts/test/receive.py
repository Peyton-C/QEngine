"""Remote rsync receiver for deploy.sh. Keep the instance locked through relocation."""
import fcntl
import os
from pathlib import Path
import subprocess
import sys


def receive(prefix, args):
    directory = Path(args[-1])
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / ".run.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit(f"Cannot deploy to {directory}, running or building")
        # Keep the lock even if SSH kills the parent while rsync is writing.
        subprocess.run(["rsync", *args], pass_fds=(lock.fileno(),), check=True)
        env = directory / "instance.env"
        root = directory.resolve().parents[2]
        env.write_text(env.read_text().replace(prefix + "/", str(root) + "/"))


if __name__ == "__main__":
    receive(os.fsdecode(bytes.fromhex(sys.argv[1])), sys.argv[2:])
