#!/usr/bin/env bash
# Two-pass ARMv7l Kindle release build using rust-lld --symbol-ordering-file.
#
# Pass 1 links with an empty symbol ordering file and --Map to record exact
# post-LTO mangled symbol names (keeping all crate metadata hashes identical).
# Pass 2 generates the chronological startup hot-symbol order from Slint's
# generated app.rs + the pass-1 link map, touches src/main.rs, and relinks
# with --symbol-ordering-file so cold-startup functions pack contiguously at
# the front of `.text`.

set -euo pipefail

WORK_DIR="${1:-/work}"
FEATURES="${WEREAD_KINDLE_FEATURES:-kindle,bundled-font-preflight,startup-orientation-reconcile}"
TARGET="armv7-unknown-linux-musleabihf"
STUB_DIR="${WORK_DIR}/target/${TARGET}/musl-stubs"
MAP_FILE="${WORK_DIR}/target/${TARGET}/release/weread-lld.map"
ORDER_FILE="${WORK_DIR}/target/${TARGET}/release/startup-symbol-order.txt"

mkdir -p "${STUB_DIR}" "$(dirname "${ORDER_FILE}")"
if [ ! -f "${STUB_DIR}/libdl.a" ]; then
    zig ar rcs "${STUB_DIR}/libdl.a"
fi
: > "${ORDER_FILE}"

RODATA_SCRIPT="${WORK_DIR}/third_party/kindle-dev-kit/linker/kindle-rodata-buckets.ld"
export RUSTFLAGS="-C target-feature=+neon -C linker=rust-lld -C linker-flavor=ld.lld -C link-arg=-L${STUB_DIR} -C link-arg=-T${RODATA_SCRIPT} -C link-arg=--symbol-ordering-file=${ORDER_FILE} -C link-arg=--no-warn-symbol-ordering -C link-arg=--Map=${MAP_FILE}"

cd "${WORK_DIR}"
cargo zigbuild --offline --locked --release \
    --no-default-features --features "${FEATURES}" \
    --target "${TARGET}"

APP_RS="$(find "${WORK_DIR}/target/${TARGET}/release/build" -path '*/out/app.rs' | head -n 1)"
if [ -z "${APP_RS}" ]; then
    echo "error: could not locate generated app.rs" >&2
    exit 1
fi

python3 "${WORK_DIR}/packaging/kindle/generate-symbol-order.py" \
    --app-rs "${APP_RS}" \
    --map "${MAP_FILE}" \
    --output "${ORDER_FILE}"

touch "${WORK_DIR}/src/main.rs"
cargo zigbuild --offline --locked --release \
    --no-default-features --features "${FEATURES}" \
    --target "${TARGET}"

zig cc -target arm-linux-gnueabihf.2.17 -std=c11 -Wall -Wextra -Werror -O2 -s \
    "${WORK_DIR}/packaging/kindle/frame_guard.c" -ldl \
    -o "${WORK_DIR}/target/${TARGET}/release/weread-frame-guard"
zig cc -target arm-linux-gnueabihf.2.4 -mcpu=cortex_a8 -mfpu=vfpv3-d16 -mfloat-abi=hard \
    -std=c11 -O2 -Wall -Wextra -Werror -fstack-protector-strong -fPIE -pie \
    -Wl,-z,relro,-z,now -s \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc" \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query" \
    "${WORK_DIR}/packaging/kindle/native_query.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_native_query.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" -ldl \
    -o "${WORK_DIR}/target/${TARGET}/release/weread-native-query"
zig cc -target arm-linux-musleabihf -mcpu=cortex_a8 -mfpu=vfpv3-d16 -mfloat-abi=hard \
    -static -Os -std=c11 -Wall -Wextra -Werror -pthread -s \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/hot_pages" \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher" \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc" \
    -I "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query" \
    "${WORK_DIR}/packaging/kindle/weread_launcher.c" \
    "${WORK_DIR}/packaging/kindle/weread_supervisor.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/hot_pages/kindle_hot_pages.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_launcher.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_display_ctl.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_cover_sleep.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_power_observer.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_native_query.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c" \
    -o "${WORK_DIR}/target/${TARGET}/release/weread-launcher"
