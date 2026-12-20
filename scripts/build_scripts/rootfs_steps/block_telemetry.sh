# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Points every telemetry host Engine OS talks to at localhost, so the connection
# fails to connect rather than reaching InMusic. Engine already handles telemetry
# failures, so nothing else is affected. See docs/BLOCKING_TELEMETRY.md.
#
#   block_telemetry [rootfs mount point]            (default /mnt/rootfs)
#   verify_telemetry_blocked [rootfs mount point]
#
# To block another host, add a line to the list in _telemetry_hosts below —
# one hostname per line, with a comment saying what it is for. Blank lines and
# `#` comments are skipped, and trailing comments after a hostname are ignored,
# so entries can be annotated in place. Each is appended only if it is not
# already there, so re-running over a rootfs that has been through this before
# is a no-op rather than a pile of duplicates.
#
# Hostnames only. These become /etc/hosts entries, which cannot express
# wildcards, ports or paths — a blocked `*.example.com` needs each subdomain
# Engine actually resolves listed separately.
#
# The Engine builders run block_telemetry first and again as their last step, after
# everything an overlay or a profile put in, then verify_telemetry_blocked. The
# check is on what resolving each host could give, not on the lines this step
# wrote: every /etc/hosts line naming a host, in any case, must give loopback,
# since a resolver may take the first or return them all, and nsswitch.conf
# must ask the file first and stop there: an action item after it may only
# return, never continue or merge, and never with a negated status, since
# [!NOTFOUND=continue] goes on after a success.

_telemetry_hosts() {
    while read -r _host _rest; do
        case "$_host" in ''|'#'*) continue ;; esac
        printf '%s\n' "$_host"
    done <<'TELEMETRY_HOSTS'
# List of telemetry hosts
o230257.ingest.sentry.io
analytics.inmusicbrands.com
posthog.data.aws.inmusic.dev
posthog.inmusic-cloud.prod.aws.inmusic.dev
ssl.google-analytics.com
TELEMETRY_HOSTS
}

block_telemetry() {
    _rootfs="${1:-/mnt/rootfs}"
    _hosts="$_rootfs/etc/hosts"

    echo "--- blocking telemetry hosts (docs/BLOCKING_TELEMETRY.md) ---"
    # Fed by a heredoc rather than a pipeline so the loop is not a subshell.
    while read -r _host; do
        _line="127.0.0.1 $_host"
        if grep -qxF "$_line" "$_hosts"; then
            echo "    already blocked: $_host"
        else
            echo "$_line" >> "$_hosts"
            echo "    blocked: $_host"
        fi
    done <<EOF
$(_telemetry_hosts)
EOF
}

verify_telemetry_blocked() {
    _rootfs="${1:-/mnt/rootfs}"
    _hosts="$_rootfs/etc/hosts"
    _bad=""

    echo "--- checking that telemetry stays blocked ---"
    if [ -L "$_hosts" ] || [ ! -f "$_hosts" ]; then
        echo "ERROR: /etc/hosts is not a plain file." >&2
        return 1
    fi
    while read -r _host; do
        _addrs="$(awk -v h="$(printf '%s' "$_host" | tr '[:upper:]' '[:lower:]')" '{ sub(/#.*/, "") }
            NF > 1 { for (i = 2; i <= NF; i++) if (tolower($i) == h) { print $1; break } }' "$_hosts")"
        [ -n "$_addrs" ] || _bad="$_bad $_host(missing)"
        for _addr in $_addrs; do
            case "$_addr" in
                127.0.0.1|::1|0.0.0.0) ;;
                *) _bad="$_bad $_host($_addr)" ;;
            esac
        done
    done <<EOF
$(_telemetry_hosts)
EOF
    if [ -n "$_bad" ]; then
        echo "ERROR: telemetry hosts that would not resolve to loopback:$_bad" >&2
        return 1
    fi

    # files has to come first, and an action item may not send a lookup the
    # file answered on to the next source.
    _ns="$_rootfs/etc/nsswitch.conf"
    if [ -L "$_ns" ]; then
        echo "ERROR: /etc/nsswitch.conf is a symbolic link." >&2
        return 1
    fi
    if [ -e "$_ns" ]; then
        _order="$(sed -n 's/#.*//; s/^[[:space:]]*hosts[[:space:]]*:[[:space:]]*//p' "$_ns" | tail -n 1)"
        if [ -n "$_order" ]; then
            case "$_order" in
                files|files[[:space:]]*) ;;
                *) echo "ERROR: nsswitch.conf resolves hosts with '$_order', which does not ask /etc/hosts first." >&2
                   return 1 ;;
            esac
            # The action item straight after files, if there is one.
            _action="$(printf '%s' "${_order#files}" | sed -n 's/^[[:space:]]*\(\[[^]]*\]\).*/\1/p' | tr '[:upper:]' '[:lower:]')"
            case "$_action" in
                *continue*|*merge*|*!*)
                    echo "ERROR: nsswitch.conf resolves hosts with '$_order', which can go on to DNS after /etc/hosts answers." >&2
                    return 1 ;;
            esac
        fi
    fi
    echo "    every telemetry host resolves to loopback"
}
