#!/bin/sh
set -e

echo "#### OS COMP TEST GROUP START buildstorm-glibc ####"
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true

export PATH=/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/sbin:/usr/sbin
export HOME=/root
export RUSTUP_HOME=/root/.rustup
export CARGO_HOME=/root/.cargo
export RUSTUP_TOOLCHAIN=nightly-2026-05-28
export CARGO_NET_OFFLINE=true
export CARGO_TERM_COLOR=never

case "$(uname -m 2>/dev/null)" in
  loongarch64) AXARCH=loongarch64; AXTGT=loongarch64-unknown-linux-musl ;;
  riscv64)     AXARCH=riscv64;     AXTGT=riscv64gc-unknown-linux-musl ;;
  *)           echo "unsupported architecture" >&2; exit 1 ;;
esac

cd /work/tgoskits
READY_MARKER=.ryos-phase2-host-ready

if [ ! -f "$READY_MARKER" ] || [ ! -x target/debug/tg-xtask ]; then
    echo "PHASE1_WARM_PREP_BEGIN arch=$AXARCH"
    rm -f "$READY_MARKER"
    rm -rf target
    cargo build -p tg-xtask
    test -x target/debug/tg-xtask
    {
        echo "RyOS Phase1 host tools ready"
        echo "arch=$AXARCH"
        echo "tg_xtask_bytes=$(wc -c < target/debug/tg-xtask)"
    } > "$READY_MARKER"
    sync
    sync
    sleep 3
    sync
    echo "PHASE1_WARM_READY arch=$AXARCH tg_xtask=$(wc -c < target/debug/tg-xtask)"
    while true; do
        sleep 3600
    done
fi

rm -rf "target/$AXTGT"
rm -rf tmp/axbuild
echo "PHASE1_WARM_REUSE compiling=0 arch=$AXARCH"
echo "PHASE2_TOOL_EXEC_CHECK_BEGIN"
rm -f /tmp/tg-xtask-help.rc /tmp/tg-xtask-help.out
set +e
cargo xtask --help > /tmp/tg-xtask-help.out 2>&1
TOOL_RC=$?
set -e
echo "$TOOL_RC" > /tmp/tg-xtask-help.rc
cat /tmp/tg-xtask-help.out
if [ "$TOOL_RC" -eq 0 ]; then
    echo "PHASE2_TOOL_EXEC_OK"
else
    echo "PHASE2_TOOL_EXEC_FAIL"
    exit "$TOOL_RC"
fi

echo "----- build arceos-helloworld (timed, arch=$AXARCH) -----"
echo "BUILDSTORM_BEGIN mode=multi"
echo "PHASE2_OFFICIAL_EXEC cargo xtask"
T0=$(cut -d' ' -f1 /proc/uptime 2>/dev/null)
{ timeout 14400 cargo xtask arceos build \
      -p arceos-helloworld --arch "$AXARCH" 2>&1; \
  echo $? > /work/.build.rc; } | tee /work/buildstorm.build.out
RC=$(cat /work/.build.rc 2>/dev/null || echo 1)
rm -f /work/.build.rc
T1=$(cut -d' ' -f1 /proc/uptime 2>/dev/null)
ELAPSED=$(awk "BEGIN{printf \"%.2f\", (\"$T1\"+0)-(\"$T0\"+0)}" 2>/dev/null)
[ -n "$ELAPSED" ] || ELAPSED=0

ART=$(find target -type f \( -name 'arceos-helloworld' -o -name 'helloworld' \) \
      2>/dev/null | head -1)
BYTES=0
[ -z "$ART" ] || BYTES=$(wc -c <"$ART")

if [ "$RC" -eq 0 ] && [ -n "$ART" ] && [ "$BYTES" -ge 500000 ]; then
    echo "BUILDSTORM_COMPILE mode=multi ok=true elapsed_s=$ELAPSED cores=$(nproc) bytes=$BYTES arch=$AXARCH"
else
    echo "BUILDSTORM_COMPILE mode=multi ok=false rc=$RC elapsed_s=$ELAPSED cores=$(nproc) bytes=$BYTES arch=$AXARCH"
    tail -25 /work/buildstorm.build.out 2>/dev/null || true
fi

echo "#### OS COMP TEST GROUP END buildstorm-glibc ####"
sync
