#!/bin/sh
# Run on the designated Linux verification/build environment.
# Delegates declarative cross-build, helper compilation, staging, and ELF checks
# to `third_party/kindle-dev-kit/tools/build_app.py` driven by `kindle-app.toml`.
set -eu

SCRIPT_DIR=$(CDPATH= cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd "$SCRIPT_DIR/.." && pwd)
# shellcheck source=third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh
. "$REPO_ROOT/third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh"

CARGO_PROFILE=${KINDLE_CARGO_PROFILE:-release}
while [ $# -gt 0 ]; do
    case "$1" in
        --release-fast)
            CARGO_PROFILE=release-fast
            shift
            ;;
        --profile)
            [ $# -ge 2 ] || { printf 'Usage: %s [--release-fast | --profile release|release-fast]\n' "$0" >&2; exit 64; }
            CARGO_PROFILE=$2
            shift 2
            ;;
        *)
            printf 'Usage: %s [--release-fast | --profile release|release-fast]\n' "$0" >&2
            exit 64
            ;;
    esac
done
if [ "$CARGO_PROFILE" = "release-fast" ]; then
    ulimit -n 65536 2>/dev/null || true
fi
CARGO_BUILD_JOBS=$(kindle_cargo_build_jobs)
export CARGO_BUILD_JOBS

exec python3 "$REPO_ROOT/third_party/kindle-dev-kit/tools/build_app.py" \
    --app-root "$REPO_ROOT" \
    --kdk-root "$REPO_ROOT/third_party/kindle-dev-kit" \
    --profile "$CARGO_PROFILE"
