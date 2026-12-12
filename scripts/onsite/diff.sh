#!/usr/bin/env bash

# 直接填写区：每相邻两个路径是一组比较对象。相对路径以执行脚本时的目录为准。
COMPARE_LIST=(
    # "../old-kernel"
    # "../new-kernel"
)

# 只过滤构建缓存、运行产物和大镜像；源码、配置、文档与设备树均参与比较。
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

# 现场临时追加规则，例如 "vendor" 或 "docs/generated"。
CUSTOM_IGNORE_LIST=(
)

SHOW_FILE_LIST=1
SHOW_CODE_DIFF=1
IGNORE_ALL_SPACE=0
CONTEXT_LINES=3
COLOR_MODE=auto

set -u
set -o pipefail

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/diff.sh 路径A 路径B [路径C 路径D ...]
  scripts/onsite/diff.sh                 # 使用顶部 COMPARE_LIST

选项：
  --names-only             只列出不同文件
  --ignore-space           忽略全部空白差异
  --context N              每个差异块显示 N 行上下文
  --ignore PATTERN         临时追加过滤规则，可重复
  --no-default-ignore      比较包括构建产物在内的全部内容
  --list-ignores           显示过滤规则
  --color | --no-color     强制启用或关闭颜色
  -h, --help               显示帮助

返回值：0=完全相同，1=存在差异，2=参数或读取错误。
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 2
}

command -v git >/dev/null 2>&1 || die "缺少 git"
command -v python3 >/dev/null 2>&1 || die "缺少 python3"

paths=()
cli_ignores=()
default_ignore=1
list_only=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        -h|--help) usage; exit 0 ;;
        --names-only) SHOW_FILE_LIST=1; SHOW_CODE_DIFF=0; shift ;;
        --ignore-space) IGNORE_ALL_SPACE=1; shift ;;
        --color) COLOR_MODE=always; shift ;;
        --no-color) COLOR_MODE=never; shift ;;
        --context)
            [ "$#" -ge 2 ] || die "--context 后需要非负整数"
            CONTEXT_LINES="$2"; shift 2 ;;
        --ignore)
            [ "$#" -ge 2 ] || die "--ignore 后需要规则"
            cli_ignores+=("$2"); shift 2 ;;
        --no-default-ignore) default_ignore=0; shift ;;
        --list-ignores) list_only=1; shift ;;
        --) shift; while [ "$#" -gt 0 ]; do paths+=("$1"); shift; done ;;
        --*) die "未知选项：$1" ;;
        *) paths+=("$1"); shift ;;
    esac
done

case "$CONTEXT_LINES" in ''|*[!0-9]*) die "上下文行数必须是非负整数" ;; esac
case "$COLOR_MODE" in auto|always|never) ;; *) die "COLOR_MODE 只能是 auto/always/never" ;; esac

active_ignores=()
set +u
[ "$default_ignore" = 0 ] || active_ignores+=("${DEFAULT_IGNORE_LIST[@]}")
active_ignores+=("${CUSTOM_IGNORE_LIST[@]}")
active_ignores+=("${cli_ignores[@]}")
set -u

if [ "$list_only" = 1 ]; then
    printf '过滤规则（%d 条）：\n' "${#active_ignores[@]}"
    set +u
    for rule in "${active_ignores[@]}"; do printf '  %s\n' "$rule"; done
    set -u
    exit 0
fi

if [ "${#paths[@]}" -eq 0 ]; then
    set +u
    paths=("${COMPARE_LIST[@]}")
    set -u
fi
[ "${#paths[@]}" -ge 2 ] || { usage >&2; die "请提供两个路径或填写 COMPARE_LIST"; }
[ $(( ${#paths[@]} % 2 )) -eq 0 ] || die "路径数量必须是偶数"

if [ "$COLOR_MODE" = auto ]; then
    [ -t 1 ] && COLOR_MODE=always || COLOR_MODE=never
fi

git_args=(
    --no-index --no-ext-diff --no-textconv
    --color="$COLOR_MODE" --src-prefix=a/ --dst-prefix=b/
)
[ "$IGNORE_ALL_SPACE" = 0 ] || git_args+=(--ignore-all-space)

temp_root=""
cleanup() {
    case "$temp_root" in
        "${TMPDIR:-/tmp}"/ryos-diff.*) [ ! -d "$temp_root" ] || rm -rf -- "$temp_root" ;;
    esac
}
trap cleanup EXIT HUP INT TERM

# 建立过滤后的硬链接视图。不会复制 IMG 内容，也不会修改原目录。
# Python 3 在指定竞赛 Docker 中可用，用它替代镜像中缺失的 rsync。
make_view() {
    local source_dir="$1" destination="$2"
    shift 2
    python3 - "$source_dir" "$destination" "$@" <<'PY'
import fnmatch
import os
import shutil
import sys

source = os.path.realpath(sys.argv[1])
destination = sys.argv[2]
patterns = [p.rstrip("/") for p in sys.argv[3:] if p.rstrip("/")]

def ignored(relative_path, name):
    relative_path = relative_path.replace(os.sep, "/")
    return any(fnmatch.fnmatchcase(name, p) or fnmatch.fnmatchcase(relative_path, p)
               for p in patterns)

os.makedirs(destination, exist_ok=True)
for current, directories, files in os.walk(source, topdown=True, followlinks=False):
    relative_dir = os.path.relpath(current, source)
    if relative_dir == ".":
        relative_dir = ""
    kept = []
    for name in directories:
        relative = f"{relative_dir}/{name}" if relative_dir else name
        if ignored(relative, name):
            continue
        src = os.path.join(current, name)
        dst = os.path.join(destination, relative)
        if os.path.islink(src):
            os.symlink(os.readlink(src), dst)
        else:
            os.makedirs(dst, exist_ok=True)
            kept.append(name)
    directories[:] = kept
    for name in files:
        relative = f"{relative_dir}/{name}" if relative_dir else name
        if ignored(relative, name):
            continue
        src = os.path.join(current, name)
        dst = os.path.join(destination, relative)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        if os.path.islink(src):
            os.symlink(os.readlink(src), dst)
        else:
            try:
                os.link(src, dst)
            except OSError:
                shutil.copy2(src, dst)
PY
}

rewrite_paths=0
original_left=""
original_right=""
view_left=""
view_right=""

run_diff() {
    if [ "$rewrite_paths" = 1 ]; then
        GIT_PAGER=cat git -c core.quotePath=false diff "${git_args[@]}" "$@" \
            | python3 -c 'import sys
data = sys.stdin.read()
for source, target in ((sys.argv[1], sys.argv[2]), (sys.argv[3], sys.argv[4])):
    data = data.replace(source, target)
    data = data.replace(source.lstrip("/"), target.lstrip("/"))
sys.stdout.write(data)' "$view_left" "$original_left" "$view_right" "$original_right"
        return "${PIPESTATUS[0]}"
    fi
    GIT_PAGER=cat git -c core.quotePath=false diff "${git_args[@]}" "$@"
}

different=0
errors=0
pair=0
index=0
while [ "$index" -lt "${#paths[@]}" ]; do
    pair=$((pair + 1))
    left="${paths[$index]}"
    right="${paths[$((index + 1))]}"
    index=$((index + 2))

    { [ -e "$left" ] || [ -L "$left" ]; } || die "路径不存在：$left"
    { [ -e "$right" ] || [ -L "$right" ]; } || die "路径不存在：$right"
    if { [ -d "$left" ] && [ ! -d "$right" ]; } || { [ ! -d "$left" ] && [ -d "$right" ]; }; then
        die "第 $pair 组不能混合比较文件和目录"
    fi

    compare_left="$left"
    compare_right="$right"
    rewrite_paths=0
    if [ -d "$left" ] && [ "${#active_ignores[@]}" -gt 0 ]; then
        [ -n "$temp_root" ] || temp_root="$(mktemp -d "${TMPDIR:-/tmp}/ryos-diff.XXXXXX")"
        compare_left="$temp_root/pair-$pair/A"
        compare_right="$temp_root/pair-$pair/B"
        make_view "$left" "$compare_left" "${active_ignores[@]}" || die "无法过滤：$left"
        make_view "$right" "$compare_right" "${active_ignores[@]}" || die "无法过滤：$right"
        original_left="$left"
        original_right="$right"
        view_left="$compare_left"
        view_right="$compare_right"
        rewrite_paths=1
    fi

    printf '\n=== 第 %d 组：%s  <->  %s ===\n' "$pair" "$left" "$right"
    pair_diff=0
    if [ "$SHOW_FILE_LIST" = 1 ]; then
        printf '\n[文件变化]\n'
        run_diff --name-status -- "$compare_left" "$compare_right"
        rc=$?
        case "$rc" in 0) ;; 1) pair_diff=1 ;; *) errors=$((errors + 1)) ;; esac
    fi
    if [ "$SHOW_CODE_DIFF" = 1 ]; then
        printf '\n[内容变化]\n'
        run_diff --histogram --find-renames --find-copies "--unified=$CONTEXT_LINES" -- "$compare_left" "$compare_right"
        rc=$?
        case "$rc" in 0) ;; 1) pair_diff=1 ;; *) errors=$((errors + 1)) ;; esac
    fi
    if [ "$pair_diff" = 0 ]; then
        printf '\n[结果] 相同\n'
    else
        different=$((different + 1))
        printf '\n[结果] 不同\n'
    fi
done

printf '\n汇总：共 %d 组，不同 %d 组，错误 %d 组\n' "$pair" "$different" "$errors"
[ "$errors" -eq 0 ] || exit 2
[ "$different" -eq 0 ] || exit 1
