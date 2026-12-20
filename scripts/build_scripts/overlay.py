#!/usr/bin/env python3
"""Check an overlay directory and take the copy a build applies.

    overlay.py SRC [--snapshot DEST]

Prints the overlay's digest, sha256 over a manifest of every entry's path,
type, mode and content (a link's target), so the build plan records exactly
what went in. With --snapshot, copies SRC to DEST first and reads the digest
from the copy, so a directory that changes during the build changes nothing.
DEST.manifest keeps the manifest.

Refuses here what can be told without the rootfs, before anything is built:
anything other than files, directories and links, QML and Qt resources, QEngine's
own paths and executables meant for the application's tree. apply_overlay.sh
checks again in the rootfs, where links and the files being replaced are known.
Exit 2 with the reasons on stderr when refused.
"""

import hashlib
import os
import shutil
import stat
import sys

QML = (".qml", ".qmlc", ".jsc", ".rcc", ".qrc")
APP_TREES = ("usr/Engine", "usr/JP07", "usr/Evil", "usr/Looper")
MOUNTED = ("proc", "sys", "dev", "run")


def under(path, roots):
    return any(path == r or path.startswith(r + "/") for r in roots)


def refusal(rel, st, full):
    name = os.path.basename(rel)
    if not (stat.S_ISREG(st.st_mode) or stat.S_ISDIR(st.st_mode) or stat.S_ISLNK(st.st_mode)):
        return "is not a file, directory or link"
    if "|" in rel or "\n" in rel:
        return "has | or a line break in its name"
    if name.endswith(QML) or name == "qmldir":
        return "is QML or a Qt resource; those change through MONTERO's mods"
    if under(rel, MOUNTED):
        return "is under a directory the guest mounts over"
    if (
        under(rel, ("root/montero", "usr/share/qengine", "root/healthcollector"))
        or (rel.startswith("root/montero") and rel.endswith(".so"))
        or (rel.endswith(".service.d/qengine.conf"))
        or os.path.basename(rel) == "qengine-health.service"
        or "/qengine-health.service.d/" in "/" + rel + "/"
    ):
        return "is QEngine's own, which follows the build profile"
    if stat.S_ISREG(st.st_mode) and under(rel, APP_TREES):
        with open(full, "rb") as f:
            if f.read(4) == b"\x7fELF":
                return "is an executable or library for the application's tree"
    return None


def walk(src):
    """(rel, full, lstat) for every entry below src, sorted, parents first."""
    out = []
    for dirpath, dirnames, filenames in os.walk(src, followlinks=False):
        dirnames.sort()
        for n in dirnames + filenames:
            full = os.path.join(dirpath, n)
            out.append((os.path.relpath(full, src), full, os.lstat(full)))
    out.sort(key=lambda e: e[0])
    return out


def manifest(src):
    lines = []
    for rel, full, st in walk(src):
        mode = "%04o" % stat.S_IMODE(st.st_mode)
        if stat.S_ISLNK(st.st_mode):
            lines.append("l\t%s\t%s\t%s" % (mode, rel, os.readlink(full)))
        elif stat.S_ISDIR(st.st_mode):
            lines.append("d\t%s\t%s\t-" % (mode, rel))
        else:
            h = hashlib.sha256()
            with open(full, "rb") as f:
                for chunk in iter(lambda: f.read(1 << 20), b""):
                    h.update(chunk)
            lines.append("f\t%s\t%s\t%s" % (mode, rel, h.hexdigest()))
    return "".join(line + "\n" for line in lines)


def main(argv):
    if len(argv) not in (2, 4) or (len(argv) == 4 and argv[2] != "--snapshot"):
        print("usage: " + __doc__.strip().splitlines()[2].strip(), file=sys.stderr)
        return 1
    src = argv[1]
    if not os.path.isdir(src):
        print("ERROR: overlay %s is not a directory." % src, file=sys.stderr)
        return 2
    refused = []
    for rel, full, st in walk(src):
        why = refusal(rel, st, full)
        if why:
            refused.append("    /%s %s" % (rel, why))
    if refused:
        print("\n".join(refused), file=sys.stderr)
        print("ERROR: the overlay was refused: " + refused[0].strip(), file=sys.stderr)
        return 2
    if len(argv) == 4:
        dest = argv[3]
        if os.path.lexists(dest):
            shutil.rmtree(dest)
        shutil.copytree(src, dest, symlinks=True)
        src = dest
    text = manifest(src)
    if len(argv) == 4:
        with open(argv[3] + ".manifest", "w") as f:
            f.write(text)
    print("sha256:" + hashlib.sha256(text.encode()).hexdigest())
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
