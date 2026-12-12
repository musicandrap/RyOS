#!/bin/bash
set -euo pipefail

TOOL_DIR="$(cd "$(dirname "$0")" && pwd)"
ACTION="${1:-}"

usage() {
    echo "usage: $0 validate|build|preflight|run|analyze" >&2
}

static_check() {
    local script
    for script in "$TOOL_DIR"/*.sh; do
        bash -n "$script"
    done
    python3 -c 'import pathlib, sys; p=pathlib.Path(sys.argv[1]); compile(p.read_text(encoding="utf-8"), str(p), "exec")' \
        "$TOOL_DIR/analyze.py"
}

case "$ACTION" in
    validate)
        # shellcheck source=lib.sh
        source "$TOOL_DIR/lib.sh"
        static_check
        validate_cases
        require_command docker
        require_command git
        require_command make
        case "$RV_IMAGE_INPUT $LA_IMAGE_INPUT" in
            *.gz*) require_command gzip ;;
        esac
        case "$RV_IMAGE_INPUT $LA_IMAGE_INPUT" in
            *.xz*) require_command xz ;;
        esac
        case "$RV_IMAGE_INPUT $LA_IMAGE_INPUT" in
            *.zst*|*.zstd*) require_command zstd ;;
        esac
        require_file "$RV_IMAGE_INPUT"
        require_file "$LA_IMAGE_INPUT"
        mkdir -p "$LOG_ROOT"
        record_source_identity
        prepare_masters
        docker image inspect "$DOCKER_IMAGE" >/dev/null
        docker run --rm --platform linux/amd64 "$DOCKER_IMAGE" qemu-system-riscv64 --version
        docker run --rm --platform linux/amd64 "$DOCKER_IMAGE" qemu-system-loongarch64 --version
        echo "CORE_SCALING_VALIDATE_OK"
        ;;
    build)
        exec "$TOOL_DIR/build-kernels.sh"
        ;;
    preflight)
        exec "$TOOL_DIR/run-matrix.sh" preflight
        ;;
    run)
        exec "$TOOL_DIR/run-matrix.sh" run
        ;;
    analyze)
        # shellcheck source=lib.sh
        source "$TOOL_DIR/lib.sh"
        exec python3 "$TOOL_DIR/analyze.py" "$LOG_ROOT"
        ;;
    *)
        usage
        exit 2
        ;;
esac
