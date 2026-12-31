#!/bin/bash
# Keep existing build commands working with the CLI and desktop's coordinator.
set -eu
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../qemu/cli.sh
. "$root/scripts/qemu/cli.sh"
exec "$cli" build "$@"
