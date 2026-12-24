#!/bin/bash
# Install or update the qengine CLI on another Linux host, so that `qengine --host`,
# `push` and `tunnel` work with it from here:
#
#   scripts/remote/setup_host.sh HOST...
#
# HOST is an ssh alias or [user@]name. The CLI is built here in Docker, for the host's
# architecture, as a static binary, so the host needs neither Rust nor a matching libc.
# With it go the launcher scripts and the registry, which is all a run needs. They land in
# ~/qengine-host, or in QENGINE_REMOTE_ROOT, which qengine reads as well.
#
# Nothing under the host's build/ is touched: its instances, layers, snapshots and
# sessions stay as they are, and sessions that are running keep running on the binary
# they started with. install.json there says what is installed. It goes first and comes
# back last, so an update that was cut off is refused by the next command and not used
# half done. Run this again to finish it.
#
# Not ~/qengine: that is the Pi chroot's (scripts/pi) and the test host's (scripts/test).
#
# Written for bash 3.2, which is /bin/bash on macOS.
set -euo pipefail

SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SELF/../.." && pwd)"
REMOTE_ROOT="${QENGINE_REMOTE_ROOT:-~/qengine-host}"

usage() {
    echo "usage: $0 HOST..." >&2
    exit 2
}

[ $# -gt 0 ] || usage

# The rules of remote::Host and remote::check_root: nothing here can be an option of
# ssh's, or anything but one word to the shell there.
for host in "$@"; do
    name="${host#*@}"
    user="${host%%@*}"
    case "$host" in
        -h|--help) usage ;;
        *@*@*|*[!A-Za-z0-9._@-]*) echo "ERROR: '$host' is not a host; use an ssh alias or [user@]name." >&2; exit 2 ;;
    esac
    case "$name" in [A-Za-z0-9]*) ;; *) echo "ERROR: '$host' is not a host." >&2; exit 2 ;; esac
    case "$user" in [A-Za-z0-9]*) ;; *) echo "ERROR: '$host' is not a host." >&2; exit 2 ;; esac
done
# The ~ is for the shell on the host.
# shellcheck disable=SC2088
case "$REMOTE_ROOT" in
    *[!A-Za-z0-9./_~-]*|*//*|*/|*/../*|*/..|*/./*|*/.|*/-*|?*~*)
        echo "ERROR: QENGINE_REMOTE_ROOT must be ~/NAME or /PATH of letters, digits, '.', '_' and '-'." >&2; exit 2 ;;
    '~/'?*|/?*) ;;
    *) echo "ERROR: QENGINE_REMOTE_ROOT must be ~/NAME or /PATH." >&2; exit 2 ;;
esac

# What qengine itself passes (remote/client.rs), less what only matters to it. The keys,
# the known_hosts and everything else are the user's own configuration.
on_host() {
    local _host="$1"
    shift
    ssh -o BatchMode=yes -o RequestTTY=no -o ForwardAgent=no -o ForwardX11=no \
        -o ClearAllForwardings=yes -o ControlMaster=no -o PermitLocalCommand=no \
        -o RemoteCommand=none -- "$_host" "$@"
}

# shellcheck source=scripts/build_scripts/build_job.sh
. "$REPO/scripts/build_scripts/build_job.sh"
build_job_init
finish() {
    # Only this job's own directory, and only one this script started.
    [ "$BUILD_JOB_OWNER" = 1 ] && rm -rf "$QENGINE_BUILD_DIR"
}
trap finish EXIT

sha() {
    if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

REVISION="$(git -C "$REPO" rev-parse --verify HEAD 2>/dev/null || true)"
DIRTY=""
if [ -n "$REVISION" ]; then
    DIRTY=0
    [ -z "$(git -C "$REPO" --no-optional-locks status --porcelain --untracked-files=normal)" ] || DIRTY=1
fi

# build_cli <rust target>: a static binary. rust-lld links it, so no cross compiler is
# needed for either architecture. The cargo directories are kept in build/remote-cli: a
# second run compiles only what changed.
build_cli() {
    local _target="$1" _cache="$REPO/build/remote-cli" _image _platform _var
    mkdir -p "$_cache/cargo" "$_cache/target"
    _platform="$(build_host_platform)"
    _image="$(build_image "$_platform" rust:1-bookworm)"
    _var="CARGO_TARGET_$(printf '%s' "$_target" | tr 'a-z-' 'A-Z_')_LINKER"
    # label=disable: a checkout on an SELinux host is not labelled for containers, and
    # relabelling it would change the user's files.
    # shellcheck disable=SC2016
    build_docker_run remote_cli --rm ${_platform:+--platform "$_platform"} \
        --security-opt label=disable \
        -v "$REPO/Cargo.toml:/src/Cargo.toml:ro" -v "$REPO/Cargo.lock:/src/Cargo.lock:ro" \
        -v "$REPO/crates:/src/crates:ro" -v "$REPO/scripts:/src/scripts:ro" \
        -v "$REPO/shims:/src/shims:ro" -v "$_cache:/cache" \
        -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
        -e "QENGINE_BUILD_REVISION=$REVISION" -e "QENGINE_BUILD_DIRTY=$DIRTY" \
        -e "$_var=rust-lld" -e "TARGET=$_target" -w /src "$_image" bash -ec '
            trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /cache" EXIT
            rustup target add "$TARGET"
            cargo build --release --locked --target "$TARGET"'
}

# stage <rust target> <dir>: the runtime as it will lie on the host, with SUMS, which the
# host checks it by, and install.json.
stage() {
    local _target="$1" _dir="$2" _f _sep=""
    mkdir -p "$_dir/bin" "$_dir/scripts/build_scripts"
    cp "$REPO/build/remote-cli/target/$_target/release/qengine" "$_dir/bin/qengine"
    cp -R "$REPO/scripts/qemu" "$_dir/scripts/qemu"
    cp -R "$REPO/scripts/build_scripts/registry" "$_dir/scripts/build_scripts/registry"
    (cd "$_dir" && find bin scripts -type f | LC_ALL=C sort | while IFS= read -r _f; do sha "$_f"; done) > "$_dir/SUMS"
    {
        printf '{\n  "schema_version": 1,\n'
        if [ -n "$REVISION" ]; then printf '  "git_revision": "%s",\n' "$REVISION"; else printf '  "git_revision": null,\n'; fi
        case "$DIRTY" in 0) printf '  "git_dirty": false,\n' ;; 1) printf '  "git_dirty": true,\n' ;; *) printf '  "git_dirty": null,\n' ;; esac
        printf '  "target": "%s",\n' "$_target"
        printf '  "binary_sha256": "%s",\n' "$(awk '$2 == "bin/qengine" { print $1 }' "$_dir/SUMS")"
        printf '  "installed_at": "%s",\n  "files": {' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        while read -r _digest _f; do
            printf '%s\n    "%s": "%s"' "$_sep" "$_f" "$_digest"
            _sep=,
        done < "$_dir/SUMS"
        printf '\n  }\n}\n'
    } > "$_dir/install.json"
    cp "$SELF/install.sh" "$_dir/install.sh"
}

built=""
for host in "$@"; do
    # The last line: a login may say something of its own first.
    machine="$(on_host "$host" uname -sm | tail -n 1)"
    case "$machine" in
        "Linux aarch64") target=aarch64-unknown-linux-musl ;;
        "Linux x86_64")  target=x86_64-unknown-linux-musl ;;
        *) echo "ERROR: $host is '$machine'; a remote host is Linux on aarch64 or x86_64." >&2; exit 1 ;;
    esac
    staged="$QENGINE_BUILD_DIR/work/$target"
    case " $built " in
        *" $target "*) ;;
        *)
            echo "=== building the CLI for $target ==="
            build_cli "$target"
            stage "$target" "$staged"
            built="$built $target"
            ;;
    esac
    echo "=== installing on $host in $REMOTE_ROOT ==="
    # The outer shell is the login's, of whatever kind; sh does the rest. The ~ is its to
    # expand, and a root of these characters is one word to it. The lock comes first, since
    # install.sh removes what setups that were cut off left.
    # shellcheck disable=SC2016
    COPYFILE_DISABLE=1 tar -C "$staged" -cf - . |
        on_host "$host" "exec sh -c 'set -e; umask 077; root=$REMOTE_ROOT; mkdir -p \$root; cd \$root; command -v flock >/dev/null || { echo \"ERROR: this host has no flock, which is in util-linux\" >&2; exit 1; }; exec 9>>.setup.lock; flock -w 120 9 || { echo \"ERROR: another setup of this host, or a start, is under way\" >&2; exit 1; }; new=\$(mktemp -d .setup.XXXXXX); tar -xf - -C \$new; exec sh \$new/install.sh \$new'"
done
