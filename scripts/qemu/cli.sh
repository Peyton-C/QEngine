# shellcheck shell=bash
export QENGINE_ROOT="${root:?}"
cli="${QENGINE_CLI:-$root/build/cli/qengine}"
if [ -z "${QENGINE_CLI:-}" ] && [ ! -x "$cli" ]; then
    cli="$root/build/desktop/qengine"
fi
if [ ! -x "$cli" ]; then
    echo "Build the QEngine CLI first (docs/CLI.md) or set QENGINE_CLI to its path." >&2
    exit 1
fi
