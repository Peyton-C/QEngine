"""Exercise the deploy.sh receiver on disposable JP22 disks and serialized paths."""
import fcntl
import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
from unittest.mock import patch

import build
from instance_env import assignments
from receive import receive, TAG


def check(root):
    source = root / "source $test's tree"
    source.mkdir()
    build.check(source)
    src = source / "build/instances/test"
    scripts = source / "scripts/test"
    scripts.mkdir()
    for name in ("common.sh", "instance_env.py"):
        shutil.copy(build.ROOT / "scripts/test" / name, scripts)
    kernel = subprocess.check_output(
        ["bash", "-ec", 'source scripts/test/common.sh; instance_var test KERNEL_IMG'],
        cwd=source, env=dict(os.environ, QENGINE_TEST_KEY=str(src / "instance.env")), text=True)
    assert Path(kernel.strip()) == source / "build/vmlinuz-generic-arm64"

    dest = root / "build/instances/test"
    env = dest / "instance.env"
    disk = dest / "data_disk.img"
    lock = dest / ".run.lock"
    marker = dest / ".build"
    args = ["--server", ".", str(dest)]

    def transfer(command, **kwargs):
        with lock.open() as contender:
            try:
                fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("launch could lock during transfer")
        stage = Path(command[-1])
        for path in src.iterdir():
            if path.is_file() and path.name != ".run.lock":
                shutil.copy(path, stage)

    def deploy():
        with patch("receive.subprocess.run", transfer):
            receive(str(source), args)

    def interrupt(path, target):
        replace(path, target)
        if target == disk:
            raise KeyboardInterrupt

    replace = Path.replace
    for existing in (False, True):
        if existing:
            disk.write_bytes(b"previous")
        for fault in ("transfer", "relocation", "publication"):
            try:
                if fault == "publication":
                    with patch.object(Path, "replace", interrupt):
                        deploy()
                elif fault == "transfer":
                    with patch("receive.subprocess.run", side_effect=OSError("rsync failed")):
                        receive(str(source), args)
                else:
                    with patch("receive.relocate", side_effect=OSError("bad paths")):
                        deploy()
            except (KeyboardInterrupt, OSError):
                pass
            else:
                raise AssertionError(fault)
            if fault != "publication":
                assert not marker.exists() and env.exists() == existing
                assert not existing or disk.read_bytes() == b"previous"
        assert marker.read_text().startswith(TAG)
        result = subprocess.run([build.CLI, "--json", "run", "--name", "test", "--dry-run"],
                                env=dict(os.environ, QENGINE_ROOT=str(root)), capture_output=True)
        assert result.returncode and b"incomplete instance" in result.stdout, result
        deploy()
        assert not marker.exists() and disk.read_bytes() == b"keep"
        values = dict(assignments(env.read_text()))
        assert values["DATA_IMG"] == str(disk)
        assert values["FIRMWARE_IMG"] == str(root / "an updater's image.img")
        assert "export MEM=3072" in env.read_text()
    with lock.open() as running:
        fcntl.flock(running, fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            deploy()
        except SystemExit as error:
            assert "running or building" in str(error)
        else:
            raise AssertionError("published over a locked instance")
    marker.write_text("BUILD_ID=unfinished\n")
    try:
        deploy()
    except SystemExit:
        assert marker.read_text() == "BUILD_ID=unfinished\n"
    else:
        raise AssertionError("lost build recovery settings")


with TemporaryDirectory(prefix="remote tree ", dir=build.ROOT / "build") as tmp:
    check(Path(tmp).resolve())
print("Deployment checks passed")
