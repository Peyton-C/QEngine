"""Check the deploy.sh receiver against disposable instance directories."""
import fcntl
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from receive import receive


with TemporaryDirectory() as tmp:
    instance = Path(tmp) / "build/instances/check"
    args = ["--server", ".", str(instance)]
    env = instance / "instance.env"
    disk = instance / "rootfs.img"
    lock = instance / ".run.lock"

    def transfer(command, **kwargs):
        assert command == ["rsync", *args]
        with lock.open() as contender:
            try:
                fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("launch could lock during transfer")
        disk.write_bytes(b"test")
        env.write_text("KERNEL_IMG=/source tree/build/kernel\n")

    with patch("receive.subprocess.run", transfer):
        receive("/source tree", args)
        assert env.read_text() == f"KERNEL_IMG={Path(tmp).resolve()}/build/kernel\n"
        with lock.open() as running:
            fcntl.flock(running, fcntl.LOCK_EX | fcntl.LOCK_NB)
            disk.write_bytes(b"busy")
            try:
                receive("/source tree", args)
            except SystemExit as error:
                assert "running or building" in str(error)
            else:
                raise AssertionError("published over a locked instance")
            assert disk.read_bytes() == b"busy"
print("Deployment locking passed")
