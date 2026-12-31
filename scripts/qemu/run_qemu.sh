#!/bin/bash
# Direct launch using environment overrides, without a named instance.
set -eu
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=cli.sh
. "$root/scripts/qemu/cli.sh"
exec "$cli" run-raw "$@"
