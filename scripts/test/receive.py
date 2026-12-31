"""Remote rsync receiver for deploy.sh. Publish only a complete instance."""
import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import sys

from instance_env import assignments, encode

TAG = "# QEngine deployment in progress\n"


def relocate(stage, directory, prefix):
    root = directory.resolve().parents[2]
    env = stage / "instance.env"
    lines = []
    for line in env.read_text().split("\n"):
        for key, value in assignments(line):
            if key.endswith("_IMG") and value.startswith(prefix + "/"):
                line = line.partition("=")[0] + "=" + encode(str(root) + value[len(prefix):])
        lines.append(line)
    config = "\n".join(lines)
    settings = dict(assignments(config))
    for key in ("ROOTFS_IMG", "DATA_IMG", "SD_IMG"):
        if key == "SD_IMG" and not settings.get(key):
            continue
        path = Path(settings[key])
        disk = stage / path.name
        if path.parent != directory.resolve() or not disk.is_file() or not disk.stat().st_size:
            raise ValueError(f"Missing or misplaced {key}")
    env.write_text(config)
    return config


def receive(prefix, args):
    directory = Path(args[-1])
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / ".run.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit(f"Cannot deploy to {directory}, running or building")
        marker = directory / ".build"
        if marker.exists() and not marker.read_text().startswith(TAG):
            sys.exit(f"Finish the interrupted build in {directory} before deploying")
        # A killed receiver may have left a partially populated staging tree.
        stage = directory / ".deploy-incoming"
        if stage.exists():
            shutil.rmtree(stage)
        stage.mkdir()
        try:
            subprocess.run(["rsync", *args[:-1], str(stage)], pass_fds=(lock.fileno(),), check=True)
            files = list(stage.iterdir())
            if any(p.name in (".build", ".run.lock") or p.is_symlink() or not p.is_file() for p in files):
                raise ValueError("Invalid or incomplete source instance")
            config = relocate(stage, directory, prefix)
            # Like host/build.cpp, publish recovery settings before the first
            # rename. Launch refuses a mixed generation until the last unlink.
            pending = stage / ".build"
            pending.write_text(TAG + config)
            pending.replace(marker)
            for path in files:
                if path.name != "instance.env":
                    path.replace(directory / path.name)
            (stage / "instance.env").replace(directory / "instance.env")
            marker.unlink()
        finally:
            shutil.rmtree(stage)


if __name__ == "__main__":
    receive(os.fsdecode(bytes.fromhex(sys.argv[1])), sys.argv[2:])
