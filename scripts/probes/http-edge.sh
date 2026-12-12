#!/bin/sh

# HTTP 边界行为。需由 PROBE_NETLAB=1 启动，使用完全离线端点 10.0.2.2:18083。
set -u
work=/tmp/ryos-http-edge
rm -rf "$work"
mkdir -p "$work"
pass=0
fail=0
base=${RYOS_HTTP_EDGE_BASE:-http://10.0.2.2:18083}

cap() {
    if [ "$1" = 0 ]; then
        pass=$((pass + 1)); echo "[HTTP CAP_PASS] $2"
    else
        fail=$((fail + 1)); echo "[HTTP CAP_FAIL] $2${3:+ $3}"
    fi
}

fetch() {
    output=$1
    url=$2
    shift 2
    timeout 30 wget -q "$@" -O "$output" "$url"
}

if ! command -v wget >/dev/null 2>&1; then
    echo '[HTTP PROBE_ERROR] wget missing'
    exit 2
fi

# The edge server is a host-side fixture.  Without PROBE_NETLAB=1 every fetch
# would consume its own timeout and the resulting CAP_FAIL lines would obscure
# a test-invocation error as a kernel network regression.
if ! timeout 5 wget -q -T 2 -t 1 -O "$work/preflight" "$base/plain" ||
        ! grep -qx RYOS_HTTP_EDGE_OK "$work/preflight"; then
    echo "[HTTP PROBE_ERROR] edge server unavailable at $base (run with PROBE_NETLAB=1)"
    echo '[RYOS_PROBE_RESULT] status=FAIL probe=http-edge reason=fixture-unavailable'
    exit 2
fi

for code in 301 302 307 308; do
    if fetch "$work/redirect-$code" "$base/redirect/$code" && grep -qx RYOS_HTTP_EDGE_OK "$work/redirect-$code"; then
        cap 0 "redirect:$code"
    else
        cap 1 "redirect:$code"
    fi
done

if ! timeout 10 wget -q -O "$work/loop" "$base/redirect-loop" >"$work/loop.log" 2>&1; then
    cap 0 'redirect:loop-rejected'
else
    cap 1 'redirect:loop-rejected' 'client followed forever or reported success'
fi

if fetch "$work/chunked" "$base/chunked" && grep -qx RYOS_HTTP_CHUNKED_OK "$work/chunked"; then
    cap 0 'transfer:chunked'
else
    cap 1 'transfer:chunked'
fi

if fetch "$work/large" "$base/large" && [ "$(wc -c <"$work/large" | tr -d ' ')" = 2097152 ]; then
    cap 0 'transfer:large-2mib'
else
    cap 1 'transfer:large-2mib'
fi

head -c 1048576 "$work/large" >"$work/range"
if timeout 30 wget -q -c -O "$work/range" "$base/range" &&
        [ "$(wc -c <"$work/range" | tr -d ' ')" = 2097152 ] &&
        cmp -s "$work/large" "$work/range"; then
    cap 0 'range:206-offset-1mib'
else
    cap 1 'range:206-offset-1mib'
fi

# 第一次连接必须在 1/4 处断开并失败；第二次 -c 应以 Range 从断点恢复。
rm -f "$work/resume"
if ! timeout 20 wget -q -t 1 -O "$work/resume" "$base/drop" >"$work/drop-first.log" 2>&1 &&
        [ -s "$work/resume" ] && [ "$(wc -c <"$work/resume" | tr -d ' ')" -lt 2097152 ] &&
        timeout 30 wget -q -c -O "$work/resume" "$base/drop" >"$work/drop-resume.log" 2>&1 &&
        cmp -s "$work/resume" "$work/large"; then
    cap 0 'range:resume-after-disconnect'
else
    cap 1 'range:resume-after-disconnect'
fi

if fetch "$work/slow" "$base/slow" && grep -qx RYOS_HTTP_EDGE_OK "$work/slow"; then
    cap 0 'transfer:slow-body'
else
    cap 1 'transfer:slow-body'
fi

pids=''
i=0
while [ "$i" -lt 4 ]; do
    timeout 30 wget -q -O "$work/concurrent-$i" "$base/large" >"$work/concurrent-$i.log" 2>&1 &
    pids="$pids $!"
    i=$((i + 1))
done
concurrent_ok=0
for pid in $pids; do
    wait "$pid" || concurrent_ok=1
done
i=0
while [ "$i" -lt 4 ]; do
    [ -f "$work/concurrent-$i" ] && cmp -s "$work/concurrent-$i" "$work/large" || concurrent_ok=1
    i=$((i + 1))
done
cap "$concurrent_ok" 'transfer:four-concurrent-downloads'

echo "[HTTP SUMMARY] cap_pass=$pass cap_fail=$fail"
if [ "$fail" -ne 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=FAIL probe=http-edge reason=capability-failure'
    exit 1
fi
echo '[RYOS_PROBE_RESULT] status=PASS probe=http-edge meaning=measurement-complete'
