#!/bin/sh

set -eu

if [ "$#" -ne 3 ]; then
    echo "usage: $0 CONTAINER RUN_DIR TARGET" >&2
    exit 2
fi

container=$1
run_dir=$2
target=$3
case "$target" in
    ''|*[!0-9]*) echo "TARGET must be an integer" >&2; exit 2 ;;
esac
[ "$target" -ge 1 ]
[ "$target" -le 446 ]

state_file=$run_dir/tg-prefix-watcher.state
mkdir -p "$run_dir"
printf 'WAIT_CONTAINER %s target=%s/446\n' "$(date '+%F %T')" "$target" >"$state_file"

while ! docker inspect "$container" >/dev/null 2>&1; do
    sleep 2
done
printf 'CONTAINER_FOUND %s\n' "$(date '+%F %T')" >>"$state_file"

last_progress=''
while [ "$(docker inspect -f '{{.State.Running}}' "$container" 2>/dev/null || printf false)" = true ]; do
    progress=$(
        { docker logs "$container" 2>&1 || true; } |
            tr '\r' '\n' |
            sed -n 's/.*[[:space:]]\([0-9][0-9]*\)\/446:.*/\1/p' |
            tail -1
    )
    case "$progress" in
        ''|*[!0-9]*) ;;
        *)
            if [ "$progress" != "$last_progress" ]; then
                printf 'PROGRESS %s %s/446\n' "$(date '+%F %T')" "$progress" >>"$state_file"
                last_progress=$progress
            fi
            if [ "$progress" -ge "$target" ]; then
                printf 'SIGNAL_INT %s observed=%s/446 target=%s/446\n' \
                    "$(date '+%F %T')" "$progress" "$target" >>"$state_file"
                docker kill --signal=INT "$container" >/dev/null
                exit 0
            fi
            ;;
    esac
    sleep 3
done

printf 'CONTAINER_EXITED %s before_target=%s/446\n' \
    "$(date '+%F %T')" "$target" >>"$state_file"
exit 1
