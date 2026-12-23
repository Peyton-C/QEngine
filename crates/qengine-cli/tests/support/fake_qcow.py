"""A toy qcow2 for the CLI's tests: a real header, so what reads one is happy,
with everything else as JSON behind it. fake_qmp.py keeps the VM state and what
its guest wrote in one, and qemu-img creates, checks and copies them, without
QEMU on the machine the tests run on."""

import json
import os
import struct

BODY = 4096


def create(path, backing):
    size = os.stat(backing).st_size
    write(path, {"backing": backing, "size": size, "snapshots": [], "files": {}})
    return size


def read(path):
    with open(path, "rb") as f:
        head = f.read(BODY)
        if head[:4] != b"QFI\xfb":
            raise ValueError("not a qcow2 image")
        n, = struct.unpack(">Q", f.read(8))
        body = f.read(n)
    if len(body) != n:
        raise ValueError("cut short")
    return json.loads(body)


def write(path, disk):
    """In place, as QEMU writes, so a copy or an open descriptor sees it."""
    body = json.dumps(disk).encode()
    head = bytearray(BODY)
    head[:8] = b"QFI\xfb" + struct.pack(">I", 3)
    head[24:32] = struct.pack(">Q", disk["size"])
    head[60:64] = struct.pack(">I", len(disk["snapshots"]))
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
    with open(fd, "wb") as f:
        f.write(bytes(head) + struct.pack(">Q", len(body)) + body)
        f.truncate()
