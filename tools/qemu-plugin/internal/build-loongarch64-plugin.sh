#!/bin/bash
set -euo pipefail

if [ "$#" -lt 4 ] || [ "$#" -gt 5 ]; then
    echo "usage: $0 OUTPUT_DIR ARTIFACT_DIR PLUGIN_SOURCE FAULT_AROUND_EXPECT [RMETA_HELPER_ELF]" >&2
    exit 2
fi

OUT="$1"
ARTIFACTS="$2"
PLUGIN_SOURCE="$3"
FAULT_AROUND_EXPECT="$4"
RMETA_HELPER_ELF="${5:-}"
AUTOWRITE="${AUTOWRITE:-1}"
QEMU_PROFILE="${QEMU_PROFILE:-lite}"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"

sha256_list() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

case "$FAULT_AROUND_EXPECT" in
    op4|op5|none|single|published-none|optional) ;;
    *)
        echo "FAULT_AROUND_EXPECT must be op4, op5, none, single, published-none, or optional" >&2
        exit 2
        ;;
esac
case "$AUTOWRITE" in
    0|1) ;;
    *) echo "AUTOWRITE must be 0 or 1" >&2; exit 2 ;;
esac
case "$QEMU_PROFILE" in
    lite)
        PROFILE_CLASSES=0
        PROFILE_RETIRED=0
        PROFILE_DETAILS=0
        ;;
    summary|hotspot|lifecycle)
        PROFILE_CLASSES=0
        PROFILE_RETIRED=0
        PROFILE_DETAILS=1
        ;;
    instructions|full)
        PROFILE_CLASSES=1
        PROFILE_RETIRED=1
        PROFILE_DETAILS=1
        ;;
    *)
        echo "QEMU_PROFILE must be lite, summary, hotspot, lifecycle, instructions, or full" >&2
        exit 2
        ;;
esac

if [ -e "$OUT" ]; then
    test -d "$OUT"
else
    mkdir "$OUT"
fi
for output in kernel-la os-la.elf la_phase.c la_phase.so plugin.args \
              plugin-build.log plugin-symbols.all plugin-symbols.demangled plugin-symbols.sizes \
              fault-around-disasm.txt fault-around-static.meta; do
    test ! -e "$OUT/$output"
done
test -x "$ARTIFACTS/kernel-la"
test -s "$ARTIFACTS/os-la.elf"
test -s "$PLUGIN_SOURCE"

cp "$ARTIFACTS/kernel-la" "$OUT/kernel-la"
cp "$ARTIFACTS/os-la.elf" "$OUT/os-la.elf"
cmp -s "$OUT/kernel-la" "$OUT/os-la.elf" || {
    echo "kernel-la and os-la.elf are not the same build artifact" >&2
    exit 1
}
cp "$PLUGIN_SOURCE" "$OUT/la_phase.c"
if [ -n "$RMETA_HELPER_ELF" ]; then
    test -x "$RMETA_HELPER_ELF"
    cp "$RMETA_HELPER_ELF" "$OUT/rmeta-mmap-compare"
fi

docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    cc -O2 -Wall -Wextra -Werror -fPIC -shared \
        -I/opt/qemu-bin-10.0.2/include \
        $(pkg-config --cflags --libs glib-2.0) \
        /workspace/la_phase.c -o /workspace/la_phase.so
    llvm-nm -n /workspace/os-la.elf > /workspace/plugin-symbols.all
    llvm-nm -n -C /workspace/os-la.elf > /workspace/plugin-symbols.demangled
    llvm-nm -S -n /workspace/os-la.elf > /workspace/plugin-symbols.sizes
    if [ -x /workspace/rmeta-mmap-compare ]; then
        llvm-nm -S -n /workspace/rmeta-mmap-compare \
            > /workspace/rmeta-helper-symbols.sizes
        llvm-objdump -d --disassemble-symbols=rmeta_touch_begin,rmeta_touch_end \
            /workspace/rmeta-mmap-compare \
            > /workspace/rmeta-helper-touch-disasm.txt
    fi
    GET_TRAP=$(sed -n "/get_trap_type/{s/.* //;p;q;}" /workspace/plugin-symbols.all)
    GET_DEBUG=$(sed -n "/get_debug/{s/.* //;p;q;}" /workspace/plugin-symbols.all)
    FA_MATCHES=$(awk '"'"'$3 ~ /^[tT]$/ && $4 ~ /fault_around_cached_file/ {print}'"'"' \
        /workspace/plugin-symbols.sizes)
    FA_COUNT=$(printf "%s\n" "$FA_MATCHES" | awk '"'"'NF {++count} END {print count+0}'"'"')
    test "$FA_COUNT" -le 1
    FA_SYMBOL=$(printf "%s\n" "$FA_MATCHES" | awk '"'"'{print $4}'"'"')
    FA_SIZE=$(printf "%s\n" "$FA_MATCHES" | awk '"'"'{print $2}'"'"')
    test -n "$GET_TRAP"
    test -n "$GET_DEBUG"
    if [ "$FA_COUNT" -eq 1 ]; then
        test -n "$FA_SYMBOL"
        test "$FA_SIZE" != 0000000000000000
    fi
    llvm-objdump -d --disassemble-symbols="kernel_trap_handler,$GET_DEBUG,$GET_TRAP" \
        /workspace/os-la.elf > /workspace/kernel-trap-pipeline-disasm.txt
    llvm-objdump -d --no-show-raw-insn --disassembler-options=numeric \
        --disassemble-symbols="$GET_TRAP" \
        /workspace/os-la.elf > /workspace/estat-disasm.txt
    llvm-objdump -d --disassemble-symbols=__trap_common,__trap_from_user,__restore,__trap_from_kernel,__user_rw_exception_entry,_tlb_fill,_tlb_break_entry \
        /workspace/os-la.elf > /workspace/dedicated-traps-disasm.txt
    if [ "$FA_COUNT" -eq 1 ]; then
        llvm-objdump -d --no-show-raw-insn --disassemble-symbols="$FA_SYMBOL" \
            /workspace/os-la.elf > /workspace/fault-around-disasm.txt
    else
        : > /workspace/fault-around-disasm.txt
    fi
    file /workspace/kernel-la /workspace/os-la.elf /workspace/la_phase.so
' > "$OUT/plugin-build.log" 2>&1

symbol_addr() {
    local symbol="$1"
    awk -v symbol="$symbol" '$3 == symbol {value=$1} END {print value}' \
        "$OUT/plugin-symbols.all"
}

TC="0x$(symbol_addr __trap_common)"
TCE="0x$(symbol_addr __trap_common_end)"
TU="0x$(symbol_addr __trap_from_user)"
TUC="0x$(symbol_addr __trap_from_user_context_ready)"
TK="0x$(symbol_addr __trap_from_kernel)"
TKE="0x$(symbol_addr __trap_from_kernel_end)"
TKS="0x$(symbol_addr __trap_from_kernel_csrs_ready)"
TKR="0x$(symbol_addr __trap_from_kernel_frame_ready)"
KH="0x$(symbol_addr kernel_trap_handler)"
GD="0x$(sed -n '/get_debug/{s/ .*//;p;q;}' "$OUT/plugin-symbols.all")"
GT="0x$(sed -n '/get_trap_type/{s/ .*//;p;q;}' "$OUT/plugin-symbols.all")"
TR="0x$(symbol_addr __restore)"
URW="0x$(symbol_addr __user_rw_exception_entry)"
URWE="0x$(symbol_addr __user_rw_estat_ready)"
URWR="0x$(symbol_addr __user_rw_return)"
TLBFILL="0x$(symbol_addr _tlb_fill)"
TLBFILLEND="0x$(symbol_addr _tlb_fill_end)"
TLBBREAK="0x$(symbol_addr _tlb_break_entry)"
TLBBREAKEND="0x$(symbol_addr _tlb_break_end)"
KBASE="0x$(symbol_addr skernel)"
CPY="0x$(symbol_addr memcpy)"
SET="0x$(symbol_addr memset)"
MOV="0x$(symbol_addr memmove)"
FA_MATCH_COUNT=$(awk '
    $3 ~ /^[tT]$/ && $4 ~ /fault_around_cached_file/ {++count}
    END {print count+0}
' "$OUT/plugin-symbols.sizes")
if [ "$FA_MATCH_COUNT" -gt 1 ] ||
   { [ "$FA_MATCH_COUNT" -eq 0 ] && [ "$FAULT_AROUND_EXPECT" != optional ]; }; then
    echo "expected one text fault_around_cached_file symbol (or none in optional mode), found $FA_MATCH_COUNT" >&2
    exit 1
fi
if [ "$FA_MATCH_COUNT" -eq 1 ]; then
    FA_RECORD=$(awk '
        $3 ~ /^[tT]$/ && $4 ~ /fault_around_cached_file/ {print}
    ' "$OUT/plugin-symbols.sizes")
    FA_RAW=$(awk '{print $1}' <<<"$FA_RECORD")
    FA_SIZE_RAW=$(awk '{print $2}' <<<"$FA_RECORD")
    if ! [[ "$FA_RAW" =~ ^[0-9a-fA-F]+$ ]] ||
       ! [[ "$FA_SIZE_RAW" =~ ^[0-9a-fA-F]+$ ]]; then
        echo "failed to resolve fault_around_cached_file address and size" >&2
        exit 1
    fi
    FA="0x$FA_RAW"
    printf -v FA_END '0x%x' "$((16#$FA_RAW + 16#$FA_SIZE_RAW))"
    FA_RETURN_MATCHES=$(awk '
        $2 == "ret" {
            value = $1
            sub(/:$/, "", value)
            print value
        }
    ' "$OUT/fault-around-disasm.txt")
    FA_RETURN_COUNT=$(printf '%s\n' "$FA_RETURN_MATCHES" |
        awk 'NF {++count} END {print count+0}')
    if [ "$FA_RETURN_COUNT" -ne 1 ] ||
       ! [[ "$FA_RETURN_MATCHES" =~ ^[0-9a-fA-F]+$ ]]; then
        echo "expected one fault_around_cached_file return, found $FA_RETURN_COUNT" >&2
        exit 1
    fi
    FA_RETURN="0x$FA_RETURN_MATCHES"
else
    FA=0x0
    FA_END=0x0
    FA_RETURN=0x0
fi
PA_WIDTH=48
PA_MASK=0x0000ffffffffffff
printf -v TLBFILL_PHYS '0x%x' "$(( TLBFILL & PA_MASK ))"
printf -v TLBFILLEND_PHYS '0x%x' "$(( TLBFILLEND & PA_MASK ))"
printf -v TLBBREAK_PHYS '0x%x' "$(( TLBBREAK & PA_MASK ))"
printf -v TLBBREAKEND_PHYS '0x%x' "$(( TLBBREAKEND & PA_MASK ))"
ESTAT_PATTERN='[[:space:]]csrrd[[:space:]]+\$r[0-9]+,[[:space:]]*5[[:space:]]*$'
ESTAT_MATCHES=$(grep -Ec "$ESTAT_PATTERN" "$OUT/estat-disasm.txt" || true)
if [ "$ESTAT_MATCHES" -ne 1 ]; then
    echo "expected exactly one get_trap_type ESTAT read, found $ESTAT_MATCHES" >&2
    exit 1
fi
ESTAT_CSR_LINE=$(grep -nE "$ESTAT_PATTERN" "$OUT/estat-disasm.txt" | cut -d: -f1)
ESTAT_NEXT_LINE=$((ESTAT_CSR_LINE + 1))
ESTAT_HOOK_RAW=$(awk -v line="$ESTAT_NEXT_LINE" '
    NR == line {
        value = $1
        sub(/:$/, "", value)
        print value
    }
' "$OUT/estat-disasm.txt")
ESTAT_REG=$(sed -nE \
    's/.*[[:space:]]csrrd[[:space:]]+\$r([0-9]+),[[:space:]]*5[[:space:]]*$/\1/p' \
    "$OUT/estat-disasm.txt")
if ! [[ "$ESTAT_HOOK_RAW" =~ ^[0-9a-fA-F]+$ ]] ||
   ! [[ "$ESTAT_REG" =~ ^[0-9]+$ ]] ||
   [ "$ESTAT_REG" -gt 31 ]; then
    echo "failed to derive the post-ESTAT hook and destination GPR" >&2
    exit 1
fi
ESTAT_HOOK="0x$ESTAT_HOOK_RAW"
RMETA_ARGS=
if [ -n "$RMETA_HELPER_ELF" ]; then
    RMETA_TOUCH_MATCHES=$(awk '
        $3 ~ /^[tT]$/ && $4 == "rmeta_touch_begin" {print}
    ' "$OUT/rmeta-helper-symbols.sizes")
    test "$(printf '%s\n' "$RMETA_TOUCH_MATCHES" |
        awk 'NF {++count} END {print count+0}')" -eq 1
    RMETA_TOUCH_RAW=$(awk '{print $1}' <<<"$RMETA_TOUCH_MATCHES")
    RMETA_TOUCH_SIZE_RAW=$(awk '{print $2}' <<<"$RMETA_TOUCH_MATCHES")
    [[ "$RMETA_TOUCH_RAW" =~ ^[0-9a-fA-F]+$ ]]
    [[ "$RMETA_TOUCH_SIZE_RAW" =~ ^[0-9a-fA-F]+$ ]]
    RMETA_TOUCH="0x$RMETA_TOUCH_RAW"
    printf -v RMETA_TOUCH_END '0x%x' \
        "$((16#$RMETA_TOUCH_RAW + 16#$RMETA_TOUCH_SIZE_RAW))"
    test "$((RMETA_TOUCH_END - RMETA_TOUCH))" -gt 0
    test "$((RMETA_TOUCH_END - RMETA_TOUCH))" -le 4096
    RMETA_TOUCH_LOADS=$(grep -Ec \
        '[[:space:]]ld\.[a-z0-9]+[[:space:]]+' \
        "$OUT/rmeta-helper-touch-disasm.txt" || true)
    RMETA_TOUCH_STORES=$(grep -Ec \
        '[[:space:]]st\.[a-z0-9]+[[:space:]]+' \
        "$OUT/rmeta-helper-touch-disasm.txt" || true)
    test "$RMETA_TOUCH_LOADS" -eq 1
    test "$RMETA_TOUCH_STORES" -eq 0
    RMETA_ARGS=",rtouch=$RMETA_TOUCH,rtouchend=$RMETA_TOUCH_END"
fi

for value in "$TC" "$TCE" "$TU" "$TUC" "$TK" "$TKE" "$TKS" "$TKR" \
             "$KH" "$GD" "$GT" "$TR" "$URW" "$URWE" "$URWR" \
             "$TLBFILL" "$TLBFILLEND" "$TLBBREAK" "$TLBBREAKEND" "$KBASE" \
             "$CPY" "$SET" "$MOV" "$FA" "$FA_END" "$FA_RETURN" "$ESTAT_HOOK"; do
    if [ "$value" = 0x ]; then
        echo "failed to resolve a required LA plugin address" >&2
        exit 1
    fi
done

validate_instruction_span() {
    local start="$1"
    local end="$2"
    local capacity="$3"
    local bytes=$((end - start))
    test "$bytes" -gt 0
    test "$((bytes % 4))" -eq 0
    test "$((bytes / 4))" -le "$capacity"
}

validate_instruction_span "$TC" "$TCE" 32
validate_instruction_span "$TK" "$TKE" 128
test "$((TUC - TU))" -gt 0
test "$((TKS - TK))" -gt 0
test "$((TKR - TKS))" -gt 0
test "$((TKR - TK))" -gt 0
test "$((TKE - TKR))" -gt 0
test "$((URWE - URW))" -gt 0
test "$((URWR - URWE))" -gt 0
test "$((TLBFILLEND - TLBFILL))" -gt 0
test "$((TLBBREAKEND - TLBBREAK))" -gt 0
if [ "$FA_MATCH_COUNT" -eq 1 ]; then
test "$((FA_END - FA))" -gt 0
test "$((FA_END - FA))" -le 16384
test "$((FA_RETURN - FA))" -ge 0
test "$((FA_END - FA_RETURN))" -gt 0
FA_INVTLB_TOTAL=$(grep -Ec '[[:space:]]invtlb[[:space:]]+' \
    "$OUT/fault-around-disasm.txt" || true)
FA_INVTLB_OP0=$(grep -Ec '[[:space:]]invtlb[[:space:]]+0,' \
    "$OUT/fault-around-disasm.txt" || true)
FA_INVTLB_OP4=$(grep -Ec '[[:space:]]invtlb[[:space:]]+4,' \
    "$OUT/fault-around-disasm.txt" || true)
FA_INVTLB_OP5=$(grep -Ec '[[:space:]]invtlb[[:space:]]+5,' \
    "$OUT/fault-around-disasm.txt" || true)
if [ "$FAULT_AROUND_EXPECT" != single ] &&
   [ "$FAULT_AROUND_EXPECT" != published-none ] &&
   [ "$FAULT_AROUND_EXPECT" != optional ]; then
    test "$FA_INVTLB_TOTAL" -gt 0
fi
test "$FA_INVTLB_TOTAL" -eq \
    "$((FA_INVTLB_OP0 + FA_INVTLB_OP4 + FA_INVTLB_OP5))"
if [ "$FAULT_AROUND_EXPECT" = op4 ]; then
    test "$((FA_INVTLB_OP0 == 1 &&
             FA_INVTLB_OP4 == 1 &&
             FA_INVTLB_OP5 == 0))" -eq 1
elif [ "$FAULT_AROUND_EXPECT" = op5 ]; then
    test "$((FA_INVTLB_OP0 == 1 &&
             FA_INVTLB_OP4 == 0 &&
             FA_INVTLB_OP5 == 1))" -eq 1
elif [ "$FAULT_AROUND_EXPECT" = none ]; then
    # The remaining op0 belongs to an error/cleanup path in the inlined
    # mapper. The successful fault-around window itself must contain no
    # speculative op4/op5 invalidation.
    test "$((FA_INVTLB_OP0 == 1 &&
             FA_INVTLB_OP4 == 0 &&
             FA_INVTLB_OP5 == 0))" -eq 1
elif [ "$FAULT_AROUND_EXPECT" = single ]; then
    # True-single builds compile out remote TLB shootdown completely.  Their
    # successful and cleanup paths therefore contain no invtlb instruction.
    test "$FA_INVTLB_TOTAL" -eq 0
    test "$FA_INVTLB_OP0" -eq 0
    test "$FA_INVTLB_OP4" -eq 0
    test "$FA_INVTLB_OP5" -eq 0
elif [ "$FAULT_AROUND_EXPECT" = optional ]; then
    # Generic functional runners only need a self-consistent optional hook;
    # exact op0/op4/op5 policy belongs to the dedicated fault-around gate.
    :
else
    # SMP remains compiled and active, but this invalid->valid fault-around
    # path deliberately publishes only future sequential pages.  A stale
    # negative entry is repaired by the authoritative ValidRace path, so the
    # hot function itself contains neither local nor remote INVTLB.
    test "$FA_INVTLB_TOTAL" -eq 0
    test "$FA_INVTLB_OP0" -eq 0
    test "$FA_INVTLB_OP4" -eq 0
    test "$FA_INVTLB_OP5" -eq 0
fi
FA_DBAR_TOTAL=$(grep -Ec '[[:space:]]dbar[[:space:]]+' \
    "$OUT/fault-around-disasm.txt" || true)
FA_DBAR0=$(grep -Ec '[[:space:]]dbar[[:space:]]+0[[:space:]]*$' \
    "$OUT/fault-around-disasm.txt" || true)
FA_DBAR18=$(grep -Ec '[[:space:]]dbar[[:space:]]+18[[:space:]]*$' \
    "$OUT/fault-around-disasm.txt" || true)
FA_DBAR20=$(grep -Ec '[[:space:]]dbar[[:space:]]+20[[:space:]]*$' \
    "$OUT/fault-around-disasm.txt" || true)
test "$FA_DBAR_TOTAL" -eq "$((FA_DBAR0 + FA_DBAR18 + FA_DBAR20))"
if [ "$FAULT_AROUND_EXPECT" = none ]; then
    test "$FA_DBAR0" -eq 1
    test "$FA_DBAR18" -eq 0
elif [ "$FAULT_AROUND_EXPECT" = single ] ||
     [ "$FAULT_AROUND_EXPECT" = published-none ]; then
    # Local page-table publication still needs the ordering barrier.  A true
    # single build has no remote invalidation; published-none is an SMP build
    # whose invalid->valid fault-around path intentionally performs none.
    test "$FA_DBAR0" -eq 0
    test "$FA_DBAR18" -eq 1
elif [ "$FAULT_AROUND_EXPECT" = optional ]; then
    :
else
    test "$FA_DBAR0" -eq 2
    test "$FA_DBAR18" -eq 1
fi
test "$FA_DBAR20" -gt 0
else
    FA_INVTLB_TOTAL=0
    FA_INVTLB_OP0=0
    FA_INVTLB_OP4=0
    FA_INVTLB_OP5=0
    FA_DBAR_TOTAL=0
    FA_DBAR0=0
    FA_DBAR18=0
    FA_DBAR20=0
fi
{
    echo "expected=$FAULT_AROUND_EXPECT"
    echo "symbol_present=$FA_MATCH_COUNT"
    echo "invtlb_total=$FA_INVTLB_TOTAL"
    echo "invtlb_op0=$FA_INVTLB_OP0"
    echo "invtlb_op4=$FA_INVTLB_OP4"
    echo "invtlb_op5=$FA_INVTLB_OP5"
    echo "dbar_total=$FA_DBAR_TOTAL"
    echo "dbar0=$FA_DBAR0"
    echo "dbar18=$FA_DBAR18"
    echo "dbar20=$FA_DBAR20"
} > "$OUT/fault-around-static.meta"

{
    echo "trap_common=$TC"
    echo "trap_common_end=$TCE"
    echo "tu=$TU"
    echo "tu_context_ready=$TUC"
    echo "tk=$TK"
    echo "tk_end=$TKE"
    echo "tk_csrs_ready=$TKS"
    echo "tk_frame_ready=$TKR"
    echo "kernel_handler=$KH"
    echo "get_debug=$GD"
    echo "get_trap_type=$GT"
    echo "tr=$TR"
    echo "user_rw=$URW"
    echo "user_rw_estat_ready=$URWE"
    echo "user_rw_return=$URWR"
    echo "tlb_fill=$TLBFILL"
    echo "tlb_fill_end=$TLBFILLEND"
    echo "tlb_break=$TLBBREAK"
    echo "tlb_break_end=$TLBBREAKEND"
    echo "tlb_fill_phys=$TLBFILL_PHYS"
    echo "tlb_fill_end_phys=$TLBFILLEND_PHYS"
    echo "tlb_break_phys=$TLBBREAK_PHYS"
    echo "tlb_break_end_phys=$TLBBREAKEND_PHYS"
    echo "pa_width=$PA_WIDTH"
    echo "pa_mask=$PA_MASK"
    echo "estat_hook=$ESTAT_HOOK"
    echo "estat_reg=$ESTAT_REG"
    echo "memcpy=$CPY"
    echo "memset=$SET"
    echo "memmove=$MOV"
    echo "kbase=$KBASE"
    echo "fault_around=$FA"
    echo "fault_around_end=$FA_END"
    echo "fault_around_return=$FA_RETURN"
    if [ -n "$RMETA_HELPER_ELF" ]; then
        echo "rmeta_touch=$RMETA_TOUCH"
        echo "rmeta_touch_end=$RMETA_TOUCH_END"
    fi
} > "$OUT/plugin-addresses.meta"

printf '%s\n' \
    "tc=$TC,tce=$TCE,tu=$TU,tuc=$TUC,tk=$TK,tke=$TKE,tks=$TKS,tkr=$TKR,tr=$TR,estat=$ESTAT_HOOK,estatreg=$ESTAT_REG,urw=$URW,urwe=$URWE,urwr=$URWR,tlbfill=$TLBFILL,tlbfillend=$TLBFILLEND,tlbbreak=$TLBBREAK,tlbbreakend=$TLBBREAKEND,pamask=$PA_MASK,kbase=$KBASE,cpy=$CPY,set=$SET,mov=$MOV,fa=$FA,faend=$FA_END,faret=$FA_RETURN,classes=$PROFILE_CLASSES,retired=$PROFILE_RETIRED,details=$PROFILE_DETAILS,autowrite=$AUTOWRITE$RMETA_ARGS" \
    > "$OUT/plugin.args"

PLUGIN_LEDGER_FILES=(
    "$OUT/kernel-la"
    "$OUT/os-la.elf"
    "$OUT/la_phase.c"
    "$OUT/la_phase.so"
    "$OUT/plugin.args"
    "$OUT/plugin-addresses.meta"
    "$OUT/plugin-build.log"
    "$OUT/plugin-symbols.all"
    "$OUT/plugin-symbols.demangled"
    "$OUT/plugin-symbols.sizes"
    "$OUT/dedicated-traps-disasm.txt"
    "$OUT/estat-disasm.txt"
    "$OUT/fault-around-disasm.txt"
    "$OUT/fault-around-static.meta"
    "$OUT/kernel-trap-pipeline-disasm.txt"
)
if [ -n "$RMETA_HELPER_ELF" ]; then
    PLUGIN_LEDGER_FILES+=(
        "$OUT/rmeta-mmap-compare"
        "$OUT/rmeta-helper-symbols.sizes"
        "$OUT/rmeta-helper-touch-disasm.txt"
    )
fi
sha256_list "${PLUGIN_LEDGER_FILES[@]}" > "$OUT/SHA256SUMS.plugin"
echo "LA_PHASE_PLUGIN_BUILD_OK out=$OUT fault_around=$FAULT_AROUND_EXPECT"
