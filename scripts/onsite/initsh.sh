#!/usr/bin/env bash

# 把本目录中的所有 .sh 工具安装为全局命令。
set -euo pipefail

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/initsh.sh [安装目录]

默认安装到 /usr/local/bin。完成后可在任意目录直接执行 find.sh、logcheck.sh 等命令。
EOF
}

case "${1:-}" in
    -h|--help) usage; exit 0 ;;
esac
[ "$#" -le 1 ] || { usage >&2; exit 2; }

install_dir=${1:-/usr/local/bin}
script_path=$0
while [ -L "$script_path" ]; do
    link_dir=$(CDPATH= cd -- "$(dirname -- "$script_path")" && pwd)
    link_target=$(readlink "$script_path")
    case "$link_target" in
        /*) script_path=$link_target ;;
        *) script_path=$link_dir/$link_target ;;
    esac
done
tool_dir=$(CDPATH= cd -- "$(dirname -- "$script_path")" && pwd)

mkdir -p "$install_dir" 2>/dev/null || {
    echo "错误：无法创建安装目录：$install_dir" >&2
    echo "提示：请使用 root，或改为你有权限的 PATH 目录。" >&2
    exit 2
}
[ -w "$install_dir" ] || {
    echo "错误：安装目录不可写：$install_dir" >&2
    exit 2
}

installed=0
conflicts=0
shopt -s nullglob
tools=("$tool_dir"/*.sh)
[ "${#tools[@]}" -gt 0 ] || {
    echo "错误：$tool_dir 中没有 .sh 工具" >&2
    exit 2
}

for tool in "${tools[@]}"; do
    chmod +x "$tool"
    name=$(basename -- "$tool")
    destination=$install_dir/$name

    if { [ -e "$destination" ] || [ -L "$destination" ]; } &&
            ! grep -Fqx '# RYOS_TOOL_WRAPPER' "$destination" 2>/dev/null; then
        echo "[INITSH CONFLICT] $destination 已存在，未覆盖" >&2
        conflicts=$((conflicts + 1))
        continue
    fi

    temporary=$(mktemp "$install_dir/.ryos-tool.XXXXXX")
    {
        printf '#!/usr/bin/env bash\n'
        printf '# RYOS_TOOL_WRAPPER\n'
        printf 'exec %q "$@"\n' "$tool"
    } >"$temporary"
    chmod 755 "$temporary"
    mv -f "$temporary" "$destination"
    echo "[INITSH] $name -> $tool"
    installed=$((installed + 1))
done

case ":${PATH:-}:" in
    *:"$install_dir":*) ;;
    *) echo "[INITSH NOTE] $install_dir 不在 PATH 中；请执行：export PATH=\"$install_dir:\$PATH\"" ;;
esac

echo "[INITSH SUMMARY] installed=$installed conflicts=$conflicts directory=$install_dir"
[ "$conflicts" -eq 0 ]
