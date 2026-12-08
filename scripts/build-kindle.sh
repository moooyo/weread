#!/bin/sh
# Run on the designated Linux verification/build environment.

set -eu

SCRIPT_DIR=$(CDPATH= cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd "$SCRIPT_DIR/.." && pwd)
# shellcheck source=third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh
. "$REPO_ROOT/third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh"

TARGET=$KINDLE_RUST_TARGET
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$REPO_ROOT/target}
CARGO_BUILD_JOBS=$(kindle_cargo_build_jobs)
CARGO_PROFILE=${KINDLE_CARGO_PROFILE:-release}
X11_HEADER_ROOT=${X11_HEADER_ROOT:-/usr/include}
STAGING_ROOT=$REPO_ROOT/dist/kindle
STAGED_APP=$STAGING_ROOT/weread/app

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
case "$CARGO_PROFILE" in
    release)
        STAGING_ROOT=$REPO_ROOT/dist/kindle
        ;;
    release-fast)
        if [ "${KINDLE_OFFICIAL_BUNDLE:-0}" = "1" ]; then
            printf '%s\n' 'error: official bundle cannot be built with profile release-fast' >&2
            exit 64
        fi
        ulimit -n 65536 2>/dev/null || true
        STAGING_ROOT=$REPO_ROOT/dist/kindle-fast
        printf 'note: building with Cargo profile %s (fast ThinLTO iteration; staging under %s, not for official packaging)\n' "$CARGO_PROFILE" "$STAGING_ROOT" >&2
        ;;
    *)
        printf 'error: unsupported Cargo profile: %s (expected release or release-fast)\n' "$CARGO_PROFILE" >&2
        exit 64
        ;;
esac
STAGED_APP=$STAGING_ROOT/weread/app
PROFILE_DIR=$CARGO_TARGET_DIR/$TARGET/$CARGO_PROFILE

kindle_require_cmd cargo 'Rust Cargo is required'
ZIG_BIN=$(kindle_find_zig)

export CARGO_TARGET_DIR CARGO_BUILD_JOBS
cd "$REPO_ROOT"
RODATA_BUCKETS_LD=$REPO_ROOT/third_party/kindle-dev-kit/linker/kindle-rodata-buckets.ld
WEREAD_EINK_NATIVE=${WEREAD_EINK_NATIVE:-0}
if [ "$WEREAD_EINK_NATIVE" = "1" ]; then
    APP_BIN_NAME="weread-eink"
    WEREAD_KINDLE_FEATURES=${WEREAD_KINDLE_FEATURES:-eink-native}
    USE_SYMBOL_ORDERING=0
    CARGO_EXTRA_ARGS="--bin weread-eink"
else
    APP_BIN_NAME="weread"
    WEREAD_KINDLE_FEATURES=${WEREAD_KINDLE_FEATURES:-kindle,bundled-font-preflight,startup-orientation-reconcile}
    if [ -z "${WEREAD_SYMBOL_ORDERING+x}" ]; then
        if [ "$CARGO_PROFILE" = "release-fast" ]; then
            WEREAD_SYMBOL_ORDERING=0
        else
            WEREAD_SYMBOL_ORDERING=1
        fi
    fi
    RUST_SYSROOT=$(rustc --print sysroot)
    HAS_RUST_LLD=0
    if command -v rust-lld >/dev/null 2>&1 || [ -n "$(find "$RUST_SYSROOT/lib/rustlib" -name rust-lld 2>/dev/null | head -n 1)" ]; then
        HAS_RUST_LLD=1
    fi
    USE_SYMBOL_ORDERING=0
    if [ "$WEREAD_SYMBOL_ORDERING" = "1" ] && [ "$HAS_RUST_LLD" = "1" ] && command -v python3 >/dev/null 2>&1; then
        USE_SYMBOL_ORDERING=1
    fi
    CARGO_EXTRA_ARGS="--bin weread"
fi
PATH="$(dirname "$ZIG_BIN"):$PATH" \
KINDLE_WORK_DIR="$REPO_ROOT" \
KINDLE_TARGET="$TARGET" \
KINDLE_APP_FEATURES="$WEREAD_KINDLE_FEATURES" \
KINDLE_CARGO_PROFILE="$CARGO_PROFILE" \
CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
KINDLE_CARGO_OFFLINE="${KINDLE_CARGO_OFFLINE:-0}" \
KINDLE_CARGO_EXTRA_ARGS="$CARGO_EXTRA_ARGS" \
KINDLE_SYMBOL_ORDERING="$USE_SYMBOL_ORDERING" \
KINDLE_ORDER_SCRIPT="$REPO_ROOT/packaging/kindle/generate-symbol-order.py" \
KINDLE_TRACE_SYMBOLS="$REPO_ROOT/packaging/kindle/startup-trace-symbols.txt" \
KINDLE_RODATA_SCRIPT="$RODATA_BUCKETS_LD" \
    sh "$REPO_ROOT/third_party/kindle-dev-kit/linker/build-ordered.sh" "$REPO_ROOT"
# The existing Kindle X11 runtime stays in an independent glibc process.
# The main application remains a static musl executable.
if [ -r "$X11_HEADER_ROOT/X11/Xlib.h" ] && [ -r "$X11_HEADER_ROOT/X11/Xutil.h" ]; then
    "$ZIG_BIN" cc -target arm-linux-gnueabihf.2.17 -std=c11 -Wall -Wextra -Werror -O2 -s \
        -idirafter "$X11_HEADER_ROOT" "$REPO_ROOT/packaging/kindle/frame_guard.c" -ldl \
        -o "$PROFILE_DIR/weread-frame-guard"
else
    "$ZIG_BIN" cc -target arm-linux-gnueabihf.2.17 -std=c11 -Wall -Wextra -Werror -O2 -s \
        "$REPO_ROOT/packaging/kindle/frame_guard.c" -ldl \
        -o "$PROFILE_DIR/weread-frame-guard"
fi
"$ZIG_BIN" cc -target arm-linux-gnueabihf.2.4 -mcpu=cortex_a8 -mfpu=vfpv3-d16 -mfloat-abi=hard \
    -std=c11 -O2 -Wall -Wextra -Werror -fstack-protector-strong -fPIE -pie \
    -Wl,-z,relro,-z,now -s \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc" \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query" \
    "$REPO_ROOT/packaging/kindle/native_query.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_native_query.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c" -ldl \
    -o "$PROFILE_DIR/weread-native-query"
"$ZIG_BIN" cc -target arm-linux-musleabihf -mcpu=cortex_a8 -mfpu=vfpv3-d16 -mfloat-abi=hard \
    -static -Os -std=c11 -Wall -Wextra -Werror -pthread -s \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/hot_pages" \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher" \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc" \
    -I "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query" \
    "$REPO_ROOT/packaging/kindle/weread_launcher.c" \
    "$REPO_ROOT/packaging/kindle/weread_supervisor.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/hot_pages/kindle_hot_pages.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_launcher.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_supervisor.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_supervisor_runner.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_ipc_sock.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_display_ctl.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/launcher/kindle_cover_sleep.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc/kindle_upstart_dbus.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/dbus_lipc/kindle_power_observer.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_native_query.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" \
    "$REPO_ROOT/third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c" \
    -o "$PROFILE_DIR/weread-launcher"

mkdir -p "$STAGED_APP/config" "$STAGED_APP/licenses/fonts" "$STAGED_APP/licenses/pinyin" "$STAGED_APP/licenses/backend" "$STAGED_APP/licenses/zip" "$STAGED_APP/licenses/core" "$STAGED_APP/licenses/renderer" "$STAGED_APP/licenses/swash" "$STAGED_APP/licenses/zeno" "$STAGED_APP/licenses/kindle-dev-kit" "$STAGING_ROOT/documents"
# Remove the retired helper if this build reuses an older staging directory.
rm -f -- "$STAGED_APP/weread-wifi-helper"
kindle_stage_binary "$PROFILE_DIR/$APP_BIN_NAME" "$STAGED_APP/$APP_BIN_NAME"
kindle_stage_binary "$PROFILE_DIR/weread-launcher" "$STAGED_APP/weread-launcher"
kindle_stage_binary "$PROFILE_DIR/weread-frame-guard" "$STAGED_APP/weread-frame-guard"
kindle_stage_binary "$PROFILE_DIR/weread-native-query" "$STAGED_APP/weread-native-query"
install -m 755 "$REPO_ROOT/packaging/kindle/launch.sh" "$STAGING_ROOT/weread/launch.sh"
install -m 755 "$REPO_ROOT/packaging/kindle/document-launcher.sh" "$STAGING_ROOT/documents/weread.sh"
install -m 644 "$REPO_ROOT/packaging/kindle/device-profile.example" "$STAGED_APP/config/device-profile.example"
install -m 644 "$REPO_ROOT/packaging/kindle/device-allowlist.example" "$STAGED_APP/config/device-allowlist.example"
install -m 644 "$REPO_ROOT/packaging/kindle/manifest.draft.json" "$STAGED_APP/manifest.draft.json"

install -m 644 "$REPO_ROOT/THIRD_PARTY_NOTICES.md" "$STAGED_APP/THIRD_PARTY_NOTICES.md"
install -m 644 "$REPO_ROOT/packaging/kindle/README.md" "$STAGED_APP/README.md"
for notice in OFL.txt NOTICES.txt manifest.json; do
    install -m 644 "$REPO_ROOT/assets/fonts/$notice" "$STAGED_APP/licenses/fonts/$notice"
done
for notice in NotoSansCJK-LICENSE.txt NotoSerifCJK-LICENSE.txt; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/assets/fonts/$notice" "$STAGED_APP/licenses/fonts/$notice"
done
install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/assets/pinyin/LICENSE-AOSP.txt" "$STAGED_APP/licenses/pinyin/LICENSE-AOSP.txt"
for notice in "$REPO_ROOT/assets/pinyin/"*; do
    case "$notice" in
        *.txt|*.md|*/NOTICE|*/LICENSE|*/COPYING)
            [ -f "$notice" ] && install -m 644 "$notice" "$STAGED_APP/licenses/pinyin/$(basename "$notice")"
            ;;
    esac
done
for notice in LICENSE-MIT LICENSE-APACHE UPSTREAM_REVISION PATCHES.md; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/crates/slint-backend-kindle/$notice" "$STAGED_APP/licenses/backend/$notice"
done
for notice in LICENSE UPSTREAM_REVISION PATCHES.md; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/vendor/zip/$notice" "$STAGED_APP/licenses/zip/$notice"
done
for notice in NOTICE.md UPSTREAM_REVISION PATCHES.md SOURCE_PROVENANCE.json; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/vendor/i-slint-core/$notice" "$STAGED_APP/licenses/core/$notice"
done
for notice in NOTICE.md UPSTREAM_REVISION PATCHES.md; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/vendor/i-slint-renderer-software/$notice" "$STAGED_APP/licenses/renderer/$notice"
done
for notice in LICENSE-MIT LICENSE-APACHE UPSTREAM_REVISION PATCHES.md SOURCE_PROVENANCE.json; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/vendor/swash/$notice" "$STAGED_APP/licenses/swash/$notice"
done
for notice in LICENSE-MIT LICENSE-APACHE UPSTREAM_REVISION PATCHES.md SOURCE_PROVENANCE.json; do
    install -m 644 "$REPO_ROOT/third_party/kindle-dev-kit/vendor/zeno/$notice" "$STAGED_APP/licenses/zeno/$notice"
done
kindle_stage_notices "$REPO_ROOT/third_party/kindle-dev-kit" "$STAGED_APP/licenses/kindle-dev-kit"
# Fonts, icons, dictionary and interface strings are embedded in the binary.
# Runtime account files and content directories are never package inputs.

if [ "$CARGO_PROFILE" = "release" ]; then
    rm -f -- "$STAGING_ROOT/.kindle-build-profile"
    python3 third_party/kindle-dev-kit/tools/package_dev_bundle.py --check-staging \
        --staging "$STAGING_ROOT" \
        --require-notices-dir weread/app/licenses/kindle-dev-kit \
        --static-arm "weread/app/$APP_BIN_NAME" \
        --static-arm weread/app/weread-launcher \
        --dynamic-arm weread/app/weread-frame-guard \
        --dynamic-arm weread/app/weread-native-query
    printf '%s\n' "Staged development bundle: $STAGING_ROOT"
    printf '%s\n' 'No KPM release archive was created. Device and license acceptance remain required.'
else
    printf '%s\n' "$CARGO_PROFILE" > "$STAGING_ROOT/.kindle-build-profile"
    printf '%s\n' "Staged ARM fast-iteration tree (non-release, not for official packaging): $STAGING_ROOT"
fi
