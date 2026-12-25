# shellcheck shell=bash
# build_info.sh — sourced by new_instance.sh and the rootfs builders, never run.
# The shell side of build_info.py, which writes build-info.json: the build's
# firmware, the QEngine revision it came from, its profile and overrides, and
# what it put in the guest, mods with their digests among it.
#
# The manifest is made once per build, in the build's job directory, in order:
#   build_info_begin       new_instance.sh, once the plan is resolved and before
#                          the builder runs: the draft, with the build ID the
#                          job already has. A builder run by hand begins its own.
#   build_info_display     the builder, before build_montero.sh: the fields the
#                          Settings entry shows, the only part a mod embeds.
#   build_info_finalize    the builder, once the mods are staged and before the
#                          rootfs is assembled: their digests, the release and Qt
#                          the rootfs states. Written as build-info.json, which
#                          rootfs_steps/write_build_info.sh copies into the guest.
#   build_info_check       new_instance.sh, after the builder: the guest's copy is
#                          the job's, byte for byte, and every mod in the rootfs,
#                          and the health probe's library, has the digest the
#                          manifest gives it.
# new_instance.sh then publishes the job's copy beside the instance's rootfs.

_BUILD_INFO_DIR_SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

build_info_draft() { printf '%s\n' "$QENGINE_BUILD_DIR/build-info.draft.json"; }
build_info_file() { printf '%s\n' "$QENGINE_BUILD_DIR/build-info.json"; }

# build_info_begin FIRMWARE KEY=VALUE...
build_info_begin() {
    _bi_fw="$1"
    shift
    echo "--- recording build $QENGINE_BUILD_ID's identity (hashing the firmware) ---"
    python3 -I "$_BUILD_INFO_DIR_SELF/build_info.py" begin --out "$(build_info_draft)" \
        --repo "$(cd "$_BUILD_INFO_DIR_SELF/../.." && pwd)" --build-id "$QENGINE_BUILD_ID" \
        --firmware "$_bi_fw" "$@"
}

# build_info_ensure_draft: a builder run by hand begins its own draft, from
# what it knows, before it extracts anything, so the digest is of the image
# it then reads. Under new_instance.sh the draft is there already.
build_info_ensure_draft() {
    [ ! -s "$(build_info_draft)" ] || return 0
    build_info_begin "$FIRMWARE_IMG" BUILDER="$(basename "$0")" PRODUCT_CODE="${PRODUCT_CODE:-}" \
        ARCH="${SHIM_ARCH:-}" \
        HEALTH_PROBES="$([ "${HEALTH_PROBES:-}" = effective ] &&
            { [ "${MONTERO:-0}" = 1 ] || [ "${HEALTH_PROBE_KIND:-}" = app ]; } && echo effective)" \
        HEALTH_PROBE_KIND="${HEALTH_PROBE_KIND:-}" \
        MONTERO="${MONTERO:-0}" \
        MONTERO_MODS_DIR="$([ "${MONTERO:-0}" != 1 ] || echo "${MONTERO_MODS_DIR:-/root/montero/mods}")" \
        MONTERO_MODS_ONLY="${MONTERO_MODS_ONLY:-0}" PRELOAD_OWNER="${PRELOAD_OWNER:-qengine}" >&2
}

# build_info_display STAGE: writes STAGE/qengine-display.js and prints its path.
build_info_display() {
    _bi_stage="$1"
    build_info_ensure_draft
    python3 -I "$_BUILD_INFO_DIR_SELF/build_info.py" display --draft "$(build_info_draft)" \
        --out "$_bi_stage/qengine-display.js"
    printf '%s\n' "$_bi_stage/qengine-display.js"
}

# build_info_finalize ROOTFS_IMAGE [STAGE MODS_DEST COLLECTOR [PROBE_LIBRARY]]
build_info_finalize() {
    _bi_img="$1"
    _bi_stage="${2:-}"
    _bi_dest="${3:-/root/montero/mods}"
    _bi_collector="${4:-0}"
    _bi_probe="${5:-}"
    build_info_ensure_draft
    # shellcheck source=detect_guest.sh
    . "$_BUILD_INFO_DIR_SELF/detect_guest.sh"
    detect_guest "$_bi_img"
    _bi_mods=()
    if [ -n "$_bi_stage" ] && [ -d "$_bi_stage/montero-mods" ]; then
        _bi_mods=(--mods "$_bi_stage/montero-mods" --mods-dest "$_bi_dest"
                  --mods-root "$_BUILD_INFO_DIR_SELF/../../shims/montero/mods")
    fi
    python3 -I "$_BUILD_INFO_DIR_SELF/build_info.py" finalize --draft "$(build_info_draft)" \
        --out "$(build_info_file)" --qt "$GUEST_QT" --release "$ENGINE_RELEASE" \
        ${FIRMWARE_IMG:+--firmware "$FIRMWARE_IMG"} \
        --collector "$_bi_collector" ${_bi_probe:+--probe "$_bi_probe"} ${_bi_mods[@]+"${_bi_mods[@]}"}
    echo "--- build-info.json for build $QENGINE_BUILD_ID: release ${ENGINE_RELEASE:-unknown}, Qt ${GUEST_QT:-none} ---"
}

# build_info_check ROOTFS_IMAGE DEBUGFS: fails unless the rootfs holds this
# build's manifest and the mods and probe library it lists, as they are listed.
build_info_check() {
    _bi_img="$1"
    _bi_fs="$2"
    _bi_file="$(build_info_file)"
    [ -s "$_bi_file" ] || { echo "ERROR: the builder wrote no build-info.json for build $QENGINE_BUILD_ID." >&2; return 1; }
    _bi_guest="$(build_tmp guest-build-info)"
    # Removed before each dump: debugfs leaves the file alone when the path
    # is not in the image, and a stale copy would pass.
    rm -f "$_bi_guest"
    "$_bi_fs" -R "dump /usr/share/qengine/build-info.json $_bi_guest" "$_bi_img" >/dev/null 2>&1 || true
    if ! cmp -s "$_bi_file" "$_bi_guest"; then
        echo "ERROR: /usr/share/qengine/build-info.json in the rootfs is not build $QENGINE_BUILD_ID's manifest." >&2
        return 1
    fi
    python3 -I - "$_bi_file" "$QENGINE_BUILD_ID" <<'EOF' > "$_bi_guest.mods" || return 1
import json, sys
d = json.load(open(sys.argv[1]))
if d.get("build_id") != sys.argv[2] or d.get("draft"):
    sys.exit("ERROR: build-info.json is for build %s, not %s" % (d.get("build_id"), sys.argv[2]))
for m in d["features"].get("mods") or []:
    for f in m["files"]:
        print(f["sha256"], f["path"])
lib = (d["features"].get("health_probes") or {}).get("library")
if lib:
    print(lib["sha256"], lib["path"])
EOF
    while read -r _bi_sum _bi_path; do
        rm -f "$_bi_guest"
        "$_bi_fs" -R "dump $_bi_path $_bi_guest" "$_bi_img" >/dev/null 2>&1 || true
        _bi_got="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$_bi_guest" 2>/dev/null || true)"
        if [ "$_bi_got" != "$_bi_sum" ]; then
            echo "ERROR: $_bi_path in the rootfs does not have the digest build-info.json gives it." >&2
            return 1
        fi
    done < "$_bi_guest.mods"
    rm -f "$_bi_guest" "$_bi_guest.mods"
}
