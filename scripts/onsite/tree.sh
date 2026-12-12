#!/usr/bin/env bash

# 直接填写区：无命令行路径时依次显示这些对象。相对路径以当前目录为准。
TREE_TARGETS=(
    "."
)

DEFAULT_DEPTH=3
ENTRY_LIMIT=10000

# 默认隐藏构建/运行产物，避免 target、IMG 等淹没源码结构。
DEFAULT_IGNORE_LIST=(
    ".git"
    ".cargo"
    "target"
    "vendor"
    "testcase"
    "mnt"
    "runtime"
    "artifacts"
    "测试产物"
    "node_modules"
    "__pycache__"
    ".pytest_cache"
    ".mypy_cache"
    ".DS_Store"
    "kernel-rv"
    "kernel-la"
    "disk*.img"
    "sdcard*.img"
    "*.img"
    "*.img.xz"
    "*.img.gz"
    "*.o"
    "*.d"
    "*.rlib"
    "*.rmeta"
    "*.pcap"
    "*.trace"
    "*.log"
    "*.pyc"
)

CUSTOM_IGNORE_LIST=(
)

set -u

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/tree.sh [层数] [路径 ...]
  scripts/onsite/tree.sh                    # 使用顶部默认值

选项：
  -L, --depth N          显示 N 层子项
  --limit N              最多显示 N 个子项
  --ignore PATTERN       临时追加过滤规则，可重复
  -a, --all              不过滤构建产物和隐藏缓存
  -d, --dirs-only        只显示目录
  -h, --help             显示帮助

示例：
  scripts/onsite/tree.sh 2
  scripts/onsite/tree.sh 4 ./kernel ./mk
  scripts/onsite/tree.sh -L 3 --ignore vendor .
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 2
}

depth="$DEFAULT_DEPTH"
limit="$ENTRY_LIMIT"
dirs_only=0
default_ignore=1
targets=()
cli_ignores=()

if [ "$#" -gt 0 ]; then
    case "$1" in
        ''|*[!0-9]*) ;;
        *) depth="$1"; shift ;;
    esac
fi

while [ "$#" -gt 0 ]; do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        -L|--depth) [ "$#" -ge 2 ] || die "$1 后需要整数"; depth="$2"; shift 2 ;;
        --limit) [ "$#" -ge 2 ] || die "--limit 后需要整数"; limit="$2"; shift 2 ;;
        --ignore) [ "$#" -ge 2 ] || die "--ignore 后需要规则"; cli_ignores+=("$2"); shift 2 ;;
        -a|--all) default_ignore=0; shift ;;
        -d|--dirs-only) dirs_only=1; shift ;;
        --) shift; while [ "$#" -gt 0 ]; do targets+=("$1"); shift; done ;;
        --*) die "未知选项：$1" ;;
        *) targets+=("$1"); shift ;;
    esac
done

case "$depth" in ''|*[!0-9]*) die "层数必须是非负整数" ;; esac
case "$limit" in ''|*[!0-9]*) die "显示上限必须是非负整数" ;; esac
[ "$depth" -le 64 ] || die "层数不能超过 64"
[ "$limit" -gt 0 ] || die "显示上限必须大于 0"

ignores=()
set +u
[ "$default_ignore" = 0 ] || ignores+=("${DEFAULT_IGNORE_LIST[@]}")
ignores+=("${CUSTOM_IGNORE_LIST[@]}")
ignores+=("${cli_ignores[@]}")
[ "${#targets[@]}" -gt 0 ] || targets=("${TREE_TARGETS[@]}")
set -u

shopt -s nullglob dotglob
shown=0
directories=0
files=0
truncated=0

is_ignored() {
    local relative="$1" base="$2" rule
    set +u
    for rule in "${ignores[@]}"; do
        rule="${rule%/}"
        if [[ "$base" == $rule || "$relative" == $rule ]]; then
            set -u
            return 0
        fi
    done
    set -u
    return 1
}

walk() {
    local root="$1" relative_dir="$2" prefix="$3" level="$4"
    [ "$level" -lt "$depth" ] || return 0
    [ "$truncated" = 0 ] || return 0

    local full_dir="$root"
    [ -z "$relative_dir" ] || full_dir="$root/$relative_dir"
    local entries=("$full_dir"/*)
    local visible=() entry base relative
    for entry in "${entries[@]}"; do
        base="${entry##*/}"
        relative="$base"
        [ -z "$relative_dir" ] || relative="$relative_dir/$base"
        is_ignored "$relative" "$base" && continue
        [ "$dirs_only" = 0 ] || [ -d "$entry" ] || continue
        visible+=("$entry")
    done

    local count="${#visible[@]}" index=0 connector child_prefix
    for entry in "${visible[@]}"; do
        if [ "$shown" -ge "$limit" ]; then
            printf '%s`-- [达到 %d 项上限]\n' "$prefix" "$limit"
            truncated=1
            return 0
        fi
        index=$((index + 1))
        base="${entry##*/}"
        relative="$base"
        [ -z "$relative_dir" ] || relative="$relative_dir/$base"
        if [ "$index" -eq "$count" ]; then connector='`-- '; child_prefix="$prefix    ";
        else connector='|-- '; child_prefix="$prefix|   "; fi

        if [ -L "$entry" ]; then
            printf '%s%s%s -> %s\n' "$prefix" "$connector" "$base" "$(readlink "$entry")"
            files=$((files + 1))
        elif [ -d "$entry" ]; then
            printf '%s%s%s/\n' "$prefix" "$connector" "$base"
            directories=$((directories + 1))
            shown=$((shown + 1))
            walk "$root" "$relative" "$child_prefix" $((level + 1))
            continue
        else
            printf '%s%s%s\n' "$prefix" "$connector" "$base"
            files=$((files + 1))
        fi
        shown=$((shown + 1))
    done
}

first=1
for target in "${targets[@]}"; do
    { [ -e "$target" ] || [ -L "$target" ]; } || die "路径不存在：$target"
    [ "$first" = 1 ] || printf '\n'
    first=0
    printf '%s\n' "$target"
    if [ -d "$target" ] && [ ! -L "$target" ]; then
        directories=$((directories + 1))
        walk "$target" "" "" 0
    else
        files=$((files + 1))
    fi
    [ "$truncated" = 0 ] || break
done

printf '\n%d directories, %d files' "$directories" "$files"
[ "$truncated" = 0 ] || printf '（输出已截断）'
printf '\n'
