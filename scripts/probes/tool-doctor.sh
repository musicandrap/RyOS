#!/bin/sh

# 现场盘只读依赖诊断：区分 PATH、文件、ELF 解释器、动态库和运行环境问题。
# 除 /tmp 中的短暂探测文件外不修改客户机；可通过 inject-image.sh 注入后执行。

set -u

strict=0
search_depth=4
commands="git wget curl ssh scp gcc make cargo rustc python3 bash sh"

usage() {
    cat <<'EOF'
用法：tool-doctor.sh [--strict] [--depth N] [COMMAND ...]

不指定 COMMAND 时检查常见现场工具。输出中的状态含义：
  PATH_OK       PATH 中可解析且目标存在
  PATH_MISS     PATH 中找不到，但会继续在常见目录限深搜索
  FILE_FOUND    磁盘中存在同名文件，通常是 PATH 配置问题
  INTERP_MISS   ELF 的 PT_INTERP 动态加载器不存在
  NEEDED        ELF 声明的动态库；是否可解析由 ldd/ldconfig 辅助判断
  EXEC_OK/NONZERO  真实执行 --version 的结果（单项最多 5 秒）

--strict 会在任一指定工具不可执行时返回非零；默认只报告，不影响后续脚本。
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --strict) strict=1; shift ;;
        --depth)
            [ "$#" -ge 2 ] || { echo "tool-doctor: --depth 缺少数字" >&2; exit 2; }
            search_depth="$2"
            shift 2
            ;;
        -h|--help) usage; exit 0 ;;
        --*) echo "tool-doctor: 未知选项 $1" >&2; exit 2 ;;
        *) commands="$*"; break ;;
    esac
done

case "$search_depth" in
    ''|*[!0-9]*) echo "tool-doctor: --depth 必须是非负整数" >&2; exit 2 ;;
esac
[ "$search_depth" -le 8 ] || { echo "tool-doctor: --depth 最大为 8" >&2; exit 2; }

failures=0
tmp="/tmp/ryos-tool-doctor.$$"
trap 'rm -f "$tmp" "$tmp.err"' EXIT HUP INT TERM

line() { printf '[TOOL_DOCTOR] %s\n' "$*"; }

real_path() {
    if command -v readlink >/dev/null 2>&1; then
        readlink -f "$1" 2>/dev/null || printf '%s\n' "$1"
    else
        printf '%s\n' "$1"
    fi
}

elf_interpreter() {
    target="$1"
    command -v readelf >/dev/null 2>&1 || return 0
    readelf -l "$target" 2>/dev/null |
        sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p' | head -n 1
}

print_needed() {
    target="$1"
    command -v readelf >/dev/null 2>&1 || return 0
    needed="$(readelf -d "$target" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' | tr '\n' ',' | sed 's/,$//')"
    [ -z "$needed" ] || line "NEEDED path=$target libs=$needed"
}

run_version() {
    tool="$1"
    path="$2"
    : >"$tmp"
    : >"$tmp.err"
    if command -v timeout >/dev/null 2>&1; then
        timeout 5 "$path" --version >"$tmp" 2>"$tmp.err"
        rc=$?
    else
        "$path" --version >"$tmp" 2>"$tmp.err"
        rc=$?
    fi
    first="$(sed -n '1p' "$tmp" 2>/dev/null)"
    [ -n "$first" ] || first="$(sed -n '1p' "$tmp.err" 2>/dev/null)"
    if [ "$rc" -eq 0 ]; then
        line "EXEC_OK command=$tool rc=0 version=$first"
        return 0
    fi
    # BusyBox applet/少数工具不用 --version；能被装载且只是不接受参数时，
    # 保留真实返回值，由调用者判断，而不是误报为动态链接失败。
    line "EXEC_PROBE_NONZERO command=$tool rc=$rc first_line=$first"
    return 0
}

line "BEGIN uname=$(uname -a 2>/dev/null || echo unavailable)"
line "IDENTITY uid=$(id -u 2>/dev/null || echo '?') gid=$(id -g 2>/dev/null || echo '?') pwd=$(pwd -P)"
line "ENV PATH=${PATH-}"
line "ENV HOME=${HOME-} TMPDIR=${TMPDIR-} SHELL=${SHELL-}"
line "ENV LD_LIBRARY_PATH=${LD_LIBRARY_PATH-} SSL_CERT_FILE=${SSL_CERT_FILE-} SSL_CERT_DIR=${SSL_CERT_DIR-} GIT_EXEC_PATH=${GIT_EXEC_PATH-}"

for path in /etc/resolv.conf /etc/hosts /etc/nsswitch.conf; do
    if [ -r "$path" ]; then
        line "CONFIG path=$path status=readable"
        sed -n '1,40p' "$path"
    else
        line "CONFIG path=$path status=missing"
    fi
done

for path in /etc/ssl/certs/ca-certificates.crt /etc/ssl/cert.pem /etc/pki/tls/certs/ca-bundle.crt; do
    [ -r "$path" ] && line "CA_BUNDLE path=$path bytes=$(wc -c <"$path" | tr -d ' ')"
done

for tool in $commands; do
    line "COMMAND_BEGIN name=$tool"
    resolved="$(command -v "$tool" 2>/dev/null || true)"
    case "$resolved" in
        /*)
            target="$(real_path "$resolved")"
            line "PATH_OK command=$tool path=$resolved target=$target"
            ;;
        '')
            line "PATH_MISS command=$tool"
            target=""
            for root in /bin /sbin /usr/bin /usr/sbin /usr/local/bin /usr/local/sbin /opt; do
                [ -d "$root" ] || continue
                found="$(find "$root" -maxdepth "$search_depth" \( -type f -o -type l \) -name "$tool" 2>/dev/null | head -n 1)"
                if [ -n "$found" ]; then
                    target="$(real_path "$found")"
                    line "FILE_FOUND command=$tool path=$found target=$target"
                    break
                fi
            done
            ;;
        *)
            # shell builtin/alias；这里不把它误当作磁盘 ELF。
            target=""
            line "SHELL_COMMAND command=$tool resolution=$resolved"
            ;;
    esac

    if [ -n "$target" ] && [ -e "$target" ]; then
        if [ ! -x "$target" ]; then
            line "EXEC_PERMISSION_MISS command=$tool path=$target"
            failures=$((failures + 1))
        fi
        if command -v file >/dev/null 2>&1; then
            line "FILE_TYPE command=$tool value=$(file -b "$target" 2>/dev/null)"
        fi
        interp="$(elf_interpreter "$target")"
        if [ -n "$interp" ]; then
            if [ -e "$interp" ]; then
                line "INTERP_OK command=$tool path=$interp"
            else
                line "INTERP_MISS command=$tool path=$interp"
                failures=$((failures + 1))
            fi
        fi
        print_needed "$target"
        if command -v ldd >/dev/null 2>&1; then
            ldd_output="$(ldd "$target" 2>&1 || true)"
            printf '%s\n' "$ldd_output" | sed 's/^/[TOOL_DOCTOR] LDD /'
            if printf '%s\n' "$ldd_output" | grep -q 'not found'; then
                line "LIBRARY_MISS command=$tool"
                failures=$((failures + 1))
            fi
        fi
        run_version "$tool" "$target"
    elif [ -z "$resolved" ]; then
        failures=$((failures + 1))
    fi
    line "COMMAND_END name=$tool"
done

if command -v getent >/dev/null 2>&1; then
    getent hosts localhost >"$tmp" 2>"$tmp.err"
    line "RESOLVER localhost_rc=$? result=$(tr '\n' ';' <"$tmp")"
else
    line "RESOLVER getent=missing"
fi

line "SUMMARY failures=$failures strict=$strict"
if [ "$strict" -eq 1 ] && [ "$failures" -ne 0 ]; then
    exit 1
fi
exit 0
