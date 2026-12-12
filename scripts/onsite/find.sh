#!/usr/bin/env bash

# RyOS 离线源码查找。只依赖系统自带的 find、grep 和 awk。
set -u
set -o pipefail

RESULT_LIMIT=${FIND_RESULT_LIMIT:-1000}
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)

COLOR_ENABLED=0
if [ -t 1 ] && [ "${TERM:-dumb}" != dumb ] && [ -z "${NO_COLOR:-}" ]; then
    COLOR_ENABLED=1
fi

if [ -d "$SCRIPT_DIR/../内核源码" ]; then
    DEFAULT_PATH=$(cd "$SCRIPT_DIR/../内核源码" && pwd)
elif repo_root=$(git -C "$SCRIPT_DIR" rev-parse --show-toplevel 2>/dev/null); then
    DEFAULT_PATH=$repo_root
else
    DEFAULT_PATH=$(pwd)
fi

usage() {
    cat <<'EOF'
用法：
  ./find.sh <文本> [路径]
  ./find.sh async [路径]
  ./find.sh async-all [路径]
  ./find.sh 动作 名称 [路径]

动作：def refs flow impl syscall wake lock cfg unsafe text
不写路径时自动搜索与脚本同属的内核源码；路径可写绝对路径、当前目录相对路径，
也可直接写源码根目录下的 os/src、os/src/fs 等路径。

示例：
  ./find.sh '[MEM]' os/src
  ./find.sh async
  ./find.sh async os/src/fs
  ./find.sh def TaskBlock
  ./find.sh flow execve os/src

输出会明确标注文件、行号和代码；终端中不同文件使用不同颜色。
重定向到文件时自动关闭颜色，也可使用 NO_COLOR=1 手动关闭。
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 2
}

for command in find grep awk; do
    command -v "$command" >/dev/null 2>&1 || die "缺少基础命令：$command"
done
case "$RESULT_LIMIT" in ''|*[!0-9]*) die "FIND_RESULT_LIMIT 必须是正整数" ;; esac
[ "$RESULT_LIMIT" -gt 0 ] || die "FIND_RESULT_LIMIT 必须大于 0"

resolve_path() {
    local requested=$1
    if [ -e "$requested" ]; then
        RESOLVED_PATH=$requested
    elif [ -e "$DEFAULT_PATH/$requested" ]; then
        RESOLVED_PATH=$DEFAULT_PATH/$requested
    else
        die "路径不存在：$requested"
    fi
}

accept_file() {
    local kind=$1 file=$2 base
    base=$(basename "$file")
    if [ "$kind" = rust ]; then
        case "$base" in *.rs) return 0 ;; *) return 1 ;; esac
    fi
    case "$base" in
        *.rs|*.S|*.s|*.ld|*.lds|*.dts|*.dtsi|*.mk|Makefile*|*.sh|*.toml|*.c|*.h) return 0 ;;
        *) return 1 ;;
    esac
}

collect_files() {
    local kind=$1 target file
    shift
    FILES=()
    for target in "$@"; do
        if [ -f "$target" ]; then
            accept_file "$kind" "$target" && FILES+=("$target")
            continue
        fi
        while IFS= read -r -d '' file; do
            accept_file "$kind" "$file" && FILES+=("$file")
        done < <(
            find "$target" \
                \( -type d \( \
                    -name .git -o -name .cargo -o -name target -o -name vendor -o \
                    -name testcase -o -name log -o -name 运行记录 -o -name node_modules \
                \) -prune \) -o \
                \( -type f -print0 \)
        )
    done
}

print_matches() {
    local category=$1
    awk -v category="$category" -v limit="$RESULT_LIMIT" -v use_color="$COLOR_ENABLED" '
        BEGIN {
            palette[1] = "36"
            palette[2] = "35"
            palette[3] = "33"
            palette[4] = "34"
            palette[5] = "32"
            palette[6] = "91"
            palette[7] = "96"
            palette[8] = "95"
            palette[9] = "93"
            palette[10] = "94"
            palette[11] = "92"
            palette[12] = "31"
        }
        {
            count++
            if (count > limit) next

            if (match($0, /:[0-9]+:/)) {
                file = substr($0, 1, RSTART - 1)
                line = substr($0, RSTART + 1, RLENGTH - 2)
                code = substr($0, RSTART + RLENGTH)
            } else {
                file = "无法解析"
                line = "?"
                code = $0
            }

            if (!(file in file_color)) {
                file_count++
                file_color[file] = palette[((file_count - 1) % 12) + 1]
            }

            if (use_color) {
                printf "\033[%sm[%s] 文件=%s | 行号=%s | 代码=%s\033[0m\n", \
                    file_color[file], category, file, line, code
            } else {
                printf "[%s] 文件=%s | 行号=%s | 代码=%s\n", \
                    category, file, line, code
            }
        }
        END {
            shown = count < limit ? count : limit
            printf "[%s_SUMMARY] matches=%d shown=%d\n", category, count, shown
        }
    '
}

run_regex() {
    local category=$1 regex=$2 kind=$3
    shift 3
    collect_files "$kind" "$@"
    if [ "${#FILES[@]}" -eq 0 ]; then
        printf '[%s_SUMMARY] matches=0 shown=0\n' "$category"
        return
    fi
    grep -nHE -- "$regex" "${FILES[@]}" | print_matches "$category"
    local grep_rc=${PIPESTATUS[0]}
    [ "$grep_rc" -eq 0 ] || [ "$grep_rc" -eq 1 ] || exit "$grep_rc"
}

run_fixed() {
    local category=$1 word=$2 kind=$3
    shift 3
    collect_files "$kind" "$@"
    if [ "${#FILES[@]}" -eq 0 ]; then
        printf '[%s_SUMMARY] matches=0 shown=0\n' "$category"
        return
    fi
    grep -nHF -- "$word" "${FILES[@]}" | print_matches "$category"
    local grep_rc=${PIPESTATUS[0]}
    [ "$grep_rc" -eq 0 ] || [ "$grep_rc" -eq 1 ] || exit "$grep_rc"
}

collect_related_files() {
    local symbol=$1 search_path=$2 file
    collect_files rust "$search_path"
    local -a candidates=("${FILES[@]}")
    RELATED_FILES=()
    [ "${#candidates[@]}" -gt 0 ] || return
    while IFS= read -r file; do
        [ -n "$file" ] && RELATED_FILES+=("$file")
    done < <(grep -lE -- "\\b${symbol}\\b" "${candidates[@]}" 2>/dev/null)
}

require_symbol() {
    case "$1" in
        ''|*[!A-Za-z0-9_]*) die "名称必须是 Rust/C 标识符；复杂文本请使用 text" ;;
        [0-9]*) die "名称不能以数字开头" ;;
    esac
}

case "${1:-}" in
    -h|--help|'') usage; exit 0 ;;
esac

case "$1" in
    async|async-all|def|refs|flow|impl|syscall|wake|lock|cfg|unsafe|text)
        action=$1
        shift
        ;;
    *)
        # 人类最常用的两参数形式：`find.sh '文本' [路径]`。
        # 未写动作时默认做固定文本查找，不再把文本误当作动作名。
        action=text
        ;;
esac

if [ "$action" = async ] || [ "$action" = async-all ]; then
    [ "$#" -le 1 ] || die "$action 最多接受一个路径"
    if [ "$#" -eq 0 ]; then
        search_path=$DEFAULT_PATH
    else
        resolve_path "$1"
        search_path=$RESOLVED_PATH
    fi
    printf '[FIND] action=%s path=%s backend=find+grep\n' "$action" "$search_path"
    run_regex ASYNC_FN '\basync[[:space:]]+(unsafe[[:space:]]+)?fn[[:space:]]+[A-Za-z_][A-Za-z0-9_]*' rust "$search_path"
    [ "$action" = async ] && exit 0
    run_regex ASYNC_BLOCK '\basync[[:space:]]*(move[[:space:]]*)?\{' rust "$search_path"
    run_regex SPAWN '\b(spawn|spawn_kernel_task|spawn_user_task|block_on)[[:space:]]*[!(]' rust "$search_path"
    run_regex AWAIT '\.await\b' rust "$search_path"
    run_regex FUTURE_IMPL '\bimpl\b[^\{;]*\bFuture\b' rust "$search_path"
    run_regex WAKER '\b(AtomicWaker|Waker|wake_by_ref|register_waker|set_waker)\b|\.wake\(' rust "$search_path"
    exit 0
fi

[ "$#" -ge 1 ] && [ "$#" -le 2 ] || { usage >&2; exit 2; }
name=$1
if [ "$#" -eq 1 ]; then
    search_path=$DEFAULT_PATH
else
    resolve_path "$2"
    search_path=$RESOLVED_PATH
fi

printf '[FIND] action=%s name=%s path=%s backend=find+grep\n' "$action" "$name" "$search_path"

case "$action" in
    def)
        require_symbol "$name"
        run_regex DEF "\\b(fn|struct|enum|trait|type|const|static|mod)[[:space:]]+${name}\\b|macro_rules![[:space:]]*${name}\\b" rust "$search_path"
        ;;
    refs)
        require_symbol "$name"
        run_regex REF_CANDIDATE "\\b${name}\\b" rust "$search_path"
        ;;
    flow)
        require_symbol "$name"
        base=${name#sys_}
        run_regex DEF "\\bfn[[:space:]]+(sys_)?${base}\\b|\\b(struct|enum|trait|type|const|static|mod)[[:space:]]+${name}\\b" rust "$search_path"
        run_regex CALL_CANDIDATE "\\b(sys_)?${base}[[:space:]]*\\(" rust "$search_path"
        run_regex AWAIT_CANDIDATE "((sys_)?${base}[^;]*\\.await|\\.await[^;]*(sys_)?${base})" rust "$search_path"
        ;;
    impl)
        require_symbol "$name"
        run_regex IMPL_CANDIDATE "\\bimpl\\b[^\{;]*\\b${name}\\b" rust "$search_path"
        ;;
    syscall)
        require_symbol "$name"
        base=${name#sys_}
        upper=$(printf '%s' "$base" | tr '[:lower:]' '[:upper:]')
        run_regex SYSCALL_DEF "\\bfn[[:space:]]+sys_${base}\\b|\\bfn[[:space:]]+${base}\\b" rust "$search_path"
        run_regex SYSCALL_MAP "\\b(sys_${base}|SYS_${upper}|${base})\\b" source "$search_path"
        ;;
    wake)
        require_symbol "$name"
        run_regex ANCHOR "\\b${name}\\b" rust "$search_path"
        collect_related_files "$name" "$search_path"
        if [ "${#RELATED_FILES[@]}" -eq 0 ]; then
            printf '[WAKE_CANDIDATE_SUMMARY] matches=0 shown=0\n'
        else
            run_regex WAKE_CANDIDATE '\b(AtomicWaker|Waker|wake_by_ref|register_waker|set_waker|Poll::Pending)\b|\.wake\(|\.await\b' rust "${RELATED_FILES[@]}"
        fi
        ;;
    lock)
        require_symbol "$name"
        run_regex ANCHOR "\\b${name}\\b" rust "$search_path"
        collect_related_files "$name" "$search_path"
        if [ "${#RELATED_FILES[@]}" -eq 0 ]; then
            printf '[LOCK_CANDIDATE_SUMMARY] matches=0 shown=0\n'
        else
            run_regex LOCK_CANDIDATE '\b(Mutex|RwLock|SpinLock|Ordering|compare_exchange|fetch_add|fetch_sub)\b|\.(try_)?lock\(' rust "${RELATED_FILES[@]}"
        fi
        ;;
    cfg)
        run_fixed CFG_CANDIDATE "$name" source "$search_path"
        ;;
    unsafe)
        require_symbol "$name"
        run_regex ANCHOR "\\b${name}\\b" rust "$search_path"
        collect_related_files "$name" "$search_path"
        if [ "${#RELATED_FILES[@]}" -eq 0 ]; then
            printf '[UNSAFE_CANDIDATE_SUMMARY] matches=0 shown=0\n'
        else
            run_regex UNSAFE_CANDIDATE '\bunsafe\b|\*const\b|\*mut\b|\b(NonNull|from_raw|into_raw|as_ptr|PhysAddr|VirtAddr)\b' rust "${RELATED_FILES[@]}"
        fi
        ;;
    text)
        run_fixed TEXT "$name" source "$search_path"
        ;;
    *) die "未知动作：$action" ;;
esac

printf '[NOTE] DEF 是文本可确认的定义；CANDIDATE 可能含注释、同名方法、trait 或宏，需人工复核。\n'
