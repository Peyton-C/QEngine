#!/usr/bin/env -S uv run --script
"""Exercise the build coordinator against small ext4 fixtures, without Docker or firmware."""
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[2]
CLI = Path(os.environ.get("QENGINE_CLI", ROOT / "build/cli/qengine")).resolve()


def check(root):
    scripts = root / "scripts/build_scripts"
    scripts.mkdir(parents=True)
    (scripts / "registry").symlink_to(ROOT / "scripts/build_scripts/registry")
    build = root / "build"
    build.mkdir()
    for kernel in ("vmlinuz", "initrd"):
        (build / f"{kernel}-generic-arm64").write_bytes(b"fixture")

    # Only extraction and assembly are stand-ins. The coordinator reads the
    # real registry, probes both images and publishes under the instance lock.
    (scripts / "extract_rootfs.sh").write_text('extract_rootfs() { cp "$1" "$2"; }\n')
    builder = scripts / "build_arm64_rootfs.sh"
    builder.write_text('''#!/bin/bash
set -eu
test "$PRODUCT_CODE" = JP22
test "$MONTERO" = 1
mv "$QENGINE_BUILD_DIR/work/probe.img" "$4"
''')
    builder.chmod(0o700)
    disk = scripts / "make_disk.sh"
    disk.write_text('#!/bin/bash\necho fresh > "$3"\n')
    disk.chmod(0o700)
    tree = root / "tree"
    for directory in ("lib", "usr/Engine", "etc/qengine", "root/fake-dt"):
        (tree / directory).mkdir(parents=True)
    (tree / "lib/ld-linux-aarch64.so.1").touch()
    (tree / "root/fake-dt/inmusic,product-code").write_text("JP22")
    (tree / "etc/qengine/screen").write_text("1280x800")
    firmware = root / "an updater's image.img"
    subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", "-d", tree, firmware, "8M"], check=True)

    def run(*options, error=None):
        result = subprocess.run([CLI, "--json", "build", "--name", "test", *options],
                                env=dict(os.environ, QENGINE_ROOT=str(root)),
                                capture_output=True, text=True, timeout=30)
        doc = json.loads(result.stdout)
        if error:
            assert result.returncode and error in doc["error"], doc
        else:
            assert not result.returncode, (doc, result.stderr)
        return doc

    run("--firmware", firmware, "--product-code", "JP22", "--montero")
    directory = build / "instances/test"
    data = directory / "data_disk.img"
    data.write_bytes(b"keep")
    config = directory / "instance.env"
    settings = "SSH_PORT=2345\nVNC_DISPLAY=0\nSMP=6\nexport MEM=3072\nDISPLAY_MODE=vnc\n"
    with config.open("a") as out:
        out.write(settings + "ROOT_UUID=old\nGPU_MAX_OUTPUTS=1\nSCREEN=1x1\nMIDI_PORT=6300\nENGINE_VNC_PORT=6050\n")
    before = config.read_bytes()
    image = directory / "rootfs.img"
    inode = image.stat().st_ino
    run("--no-montero", error="require --force")
    run("--force", "--product-code", "JC11", error="unsupported product")
    original = builder.read_text()
    builder.write_text(original + 'truncate -s 0 "$4"\n')
    run("--force", error="unsupported firmware")
    builder.write_text(original)
    assert config.read_bytes() == before and image.stat().st_ino == inode
    result = run("--force")
    assert result["heads"] == 3 and not result["legacy"] and not result["midi"]
    lines = config.read_text().splitlines()
    assert set(settings.splitlines()) <= set(lines)
    assert "SCREEN=1280x800" in lines and "ROOT_UUID=old" not in lines
    assert data.read_bytes() == b"keep" and image.stat().st_ino != inode
    assert not (directory / ".build").exists()


if __name__ == "__main__":
    with TemporaryDirectory(dir=ROOT / "build") as tmp:
        check(Path(tmp))
    print("Build checks passed")
