#!/bin/sh
# Fails when a shipped file or folder is missing, unreadable or larger than its limit. Pass stripped files, as they ship.
# usage: check-size.sh <path> <limit in bytes> [<path> <limit in bytes> ...]
set -eu
usage() { echo "usage: check-size.sh <path> <limit in bytes> ..." >&2; exit 2; }
[ $# -ge 2 ] && [ $(($# % 2)) -eq 0 ] || usage
failed=0
while [ $# -gt 0 ]; do
    case "$2" in '' | *[!0-9]*) usage ;; esac
    if [ ! -e "$1" ]; then
        echo "check-size: $1 is missing" >&2
        failed=1
    elif ! counts=$(find -H "$1" -type f -exec sh -c 'for file; do wc -c <"$file" || exit 1; done' sh {} +) || [ -z "$counts" ]; then
        echo "check-size: cannot read all of $1" >&2
        failed=1
    else
        size=$(printf '%s\n' "$counts" | awk '{ sum += $1 } END { printf "%.0f", sum }')
        if [ "$size" -gt "$2" ]; then
            echo "check-size: $1 is $size bytes, over its limit of $2 by $((size - $2)); shrink it, or raise the limit with the reason in the commit" >&2
            failed=1
        else
            echo "check-size: $1 is $size bytes of $2"
        fi
    fi
    shift 2
done
exit "$failed"
