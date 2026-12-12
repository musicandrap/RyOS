#!/bin/sh
set -u

name=$1
pid=$2
log=$3
interval=${4:-120}
rules_file=${5:-/Users/chen/Desktop/工作空间/OPENRE-syscall-iteration-20260806/docs/下一阶段行为准则.md}
cpu_probe=${6:-}

last_signature=""
last_heartbeat=""
last_size=""
stagnant=0
heartbeat_stagnant=0
quiet_samples=0
# 静默至少持续 4 分钟才进入严格复核，且任何判定都只报告、不 kill。
review_samples=$(((240 + interval - 1) / interval))
if [ "$review_samples" -lt 3 ]; then
    review_samples=3
fi

while kill -0 "$pid" 2>/dev/null; do
    now=$(date '+%Y-%m-%d %H:%M:%S')
    size=$(wc -c < "$log" 2>/dev/null || echo 0)
    cpu=$(ps -p "$pid" -o %cpu= 2>/dev/null | tr -d ' ')
    cpu_source=supervisor
    case "$cpu_probe" in
        docker-id:*)
            container_id=${cpu_probe#docker-id:}
            docker_cpu=$(docker stats --no-stream --format '{{.CPUPerc}}' "$container_id" 2>/dev/null | tr -d '%')
            if [ -n "$docker_cpu" ]; then
                cpu=$docker_cpu
                cpu_source=docker
            fi
            ;;
        docker-cidfile:*)
            cidfile=${cpu_probe#docker-cidfile:}
            if [ -r "$cidfile" ]; then
                container_id=$(sed -n '1p' "$cidfile")
                docker_cpu=$(docker stats --no-stream --format '{{.CPUPerc}}' "$container_id" 2>/dev/null | tr -d '%')
                if [ -n "$docker_cpu" ]; then
                    cpu=$docker_cpu
                    cpu_source=docker
                fi
            fi
            ;;
        pidfile:*)
            qemu_pidfile=${cpu_probe#pidfile:}
            if [ -r "$qemu_pidfile" ]; then
                qemu_pid=$(sed -n '1p' "$qemu_pidfile")
                qemu_cpu=$(ps -p "$qemu_pid" -o %cpu= 2>/dev/null | tr -d ' ')
                if [ -n "$qemu_cpu" ]; then
                    cpu=$qemu_cpu
                    cpu_source=qemu
                fi
            fi
            ;;
    esac
    elapsed=$(ps -p "$pid" -o etime= 2>/dev/null | tr -d ' ')
    progress=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -E 'Resolving dependency graph|Building \[' | tail -n 1)
    heartbeat=$(tr '\r' '\n' < "$log" 2>/dev/null | grep '\[HB n=' | tail -n 1)
    compiles=$(tr '\r' '\n' < "$log" 2>/dev/null | grep -c '^[[:space:]]*Compiling ')
    preflight_results=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -Ec '^(FD_(UNLINK|RENAME|LINK|RENAME_OVERWRITE)|DIR_RENAME|TRUNCATE)_RESULT status=OK')
    group_starts=$(tr '\r' '\n' < "$log" 2>/dev/null | grep -c '^#### OS COMP TEST GROUP START ')
    group_ends=$(tr '\r' '\n' < "$log" 2>/dev/null | grep -c '^#### OS COMP TEST GROUP END ')
    build_ok=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -Ec 'BUILDSTORM_(COMPILE|RESULT).*(ok=true|status=OK)|BUILDSTORM返回成功')
    build_fail=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -Ec 'BUILDSTORM_(COMPILE|RESULT).*(ok=false|status=FAIL)|BUILDSTORM返回失败')
    panics=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -Ec '\[kernel\] Panicked|dead lock|allocating page failed')
    significant=$(tr '\r' '\n' < "$log" 2>/dev/null \
        | grep -E 'BUILDSTORM_|^(FD_(UNLINK|RENAME|LINK|RENAME_OVERWRITE)|DIR_RENAME|TRUNCATE)_RESULT|Resolving dependency graph|Building \[|Compiling |\[framediag\]|panic|dead lock|allocating page failed|USERFAULT|EXEC-KILL' \
        | tail -n 4)
    signature="${progress}|${compiles}|${preflight_results}|${group_starts}|${group_ends}|${build_ok}|${build_fail}|${panics}"
    rules_hash=$(shasum -a 256 "$rules_file" 2>/dev/null | awk '{print $1}')

    # 业务停滞只看编译/测例/结果语义；HB 与 framediag 持续刷屏不得把软挂伪装成进展。
    if [ "$signature" = "$last_signature" ]; then
        stagnant=$((stagnant + 1))
    else
        stagnant=0
    fi

    if [ "$heartbeat" = "$last_heartbeat" ]; then
        heartbeat_stagnant=$((heartbeat_stagnant + 1))
    else
        heartbeat_stagnant=0
    fi

    if [ -n "$last_size" ] && [ "$size" = "$last_size" ]; then
        quiet_samples=$((quiet_samples + 1))
    else
        quiet_samples=0
    fi

    if [ "$panics" -gt 0 ] || [ "$build_fail" -gt 0 ]; then
        verdict=failure-evidence
    elif [ "$stagnant" -eq 0 ]; then
        verdict=business-progress
    elif [ "$heartbeat_stagnant" -eq 0 ]; then
        verdict=guest-active-no-business-progress
    elif [ "$quiet_samples" -eq 0 ]; then
        verdict=output-active-no-business-progress
    elif [ "$stagnant" -ge "$review_samples" ] \
        && [ "$heartbeat_stagnant" -ge "$review_samples" ] \
        && [ "$quiet_samples" -ge "$review_samples" ]; then
        verdict=needs-strict-stall-review
    else
        verdict=observing-no-business-progress
    fi

    printf '[MONITOR] script=monitor_run.sh name=%s time=%s pid=%s alive=yes cpu=%s cpu_source=%s elapsed=%s bytes=%s business_stagnant=%s heartbeat_stagnant=%s quiet_seconds=%s verdict=%s\n' \
        "$name" "$now" "$pid" "${cpu:-?}" "$cpu_source" "${elapsed:-?}" "$size" "$stagnant" "$heartbeat_stagnant" "$((quiet_samples * interval))" "$verdict"
    printf '[MONITOR] progress=%s\n' "${progress:-<none>}"
    printf '[MONITOR] heartbeat=%s\n' "${heartbeat:-<none>}"
    printf '[MONITOR] summary compiles=%s preflight_ok=%s/6 groups=%s/%s build_ok=%s build_fail=%s panics=%s rules_sha256=%s\n' \
        "$compiles" "$preflight_results" "$group_starts" "$group_ends" "$build_ok" "$build_fail" "$panics" "${rules_hash:-unavailable}"
    printf '[MONITOR] recent:\n%s\n' "${significant:-<none>}"

    last_signature=$signature
    last_heartbeat=$heartbeat
    last_size=$size
    sleep "$interval"
done

now=$(date '+%Y-%m-%d %H:%M:%S')
normalized_summary=$(tr '\r' '\n' < "$log" 2>/dev/null \
    | grep -E '^(FD_(UNLINK|RENAME|LINK|RENAME_OVERWRITE)|DIR_RENAME|TRUNCATE)_RESULT|^#### OS COMP TEST GROUP (START|END)|BUILDSTORM_|\[kernel\] Panicked|dead lock|allocating page failed' \
    | tail -n 30)
printf '[MONITOR] script=monitor_run.sh name=%s time=%s pid=%s alive=no final_bytes=%s\n' \
    "$name" "$now" "$pid" "$(wc -c < "$log" 2>/dev/null || echo 0)"
printf '[MONITOR] final-summary:\n%s\n' "${normalized_summary:-<none>}"
