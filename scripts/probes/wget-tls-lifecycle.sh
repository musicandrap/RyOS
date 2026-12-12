#!/bin/sh

# Verify the BusyBox wget -> socketpair -> openssl s_client lifecycle after
# SHUT_WR.  A successful transfer is not enough: the helper must also exit,
# otherwise a half-close/poll bug can leak a CPU-spinning child.
set -u

url='https://10.0.2.2:18443/fixture.git/info/refs?service=git-upload-pack'
out='/tmp/ryos-wget-tls.out'
rm -f "$out"

echo '[WGET_TLS_LIFE] begin'
timeout 30 /usr/bin/wget --no-check-certificate -q -O "$out" "$url"
rc=$?
bytes=$(wc -c <"$out" 2>/dev/null || echo 0)
echo "[WGET_TLS_LIFE] wget_rc=$rc bytes=$bytes"

# Give the vforked OpenSSL helper time to consume the peer FIN and exit.
sleep 2
if command -v pgrep >/dev/null 2>&1; then
    helpers=$(pgrep -x openssl 2>/dev/null | wc -l | tr -d ' ')
else
    helpers=$(ps 2>/dev/null | awk '$0 ~ /openssl/ && $0 !~ /awk/ { n++ } END { print n + 0 }')
fi
echo "[WGET_TLS_LIFE] openssl_helpers=$helpers"

if [ "$rc" -eq 0 ] && [ "$bytes" -gt 0 ] && [ "$helpers" -eq 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=PASS probe=wget-tls-lifecycle'
    exit 0
fi

echo '[RYOS_PROBE_RESULT] status=FAIL probe=wget-tls-lifecycle'
exit 1
