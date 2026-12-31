#!/bin/bash
# Run a named instance in the foreground, keeping the caller's terminal and PID.
set -eu
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=cli.sh
. "$root/scripts/qemu/cli.sh"
exec "$cli" run "$@"
