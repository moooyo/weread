#!/usr/bin/env bash
# Two-pass ARMv7l Kindle release build using rust-lld --symbol-ordering-file.
#
# Delegates the two-pass symbol-ordered Cargo build to
# `third_party/kindle-dev-kit/linker/build-ordered.sh`, then builds the three
# C helper binaries (weread-frame-guard, weread-native-query, weread-launcher).

set -euo pipefail

WORK_DIR="${1:-/work}"
FEATURES="${WEREAD_KINDLE_FEATURES:-kindle,bundled-font-preflight,startup-orientation-reconcile}"
TARGET="armv7-unknown-linux-musleabihf"

KINDLE_WORK_DIR="${WORK_DIR}" \
KINDLE_TARGET="${TARGET}" \
KINDLE_APP_FEATURES="${FEATURES}" \
KINDLE_ORDER_SCRIPT="${WORK_DIR}/packaging/kindle/generate-symbol-order.py" \
    bash "${WORK_DIR}/third_party/kindle-dev-kit/linker/build-ordered.sh" "${WORK_DIR}"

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
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c" -ldl \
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
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_supervisor.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_supervisor_runner.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_ipc_sock.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_display_ctl.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/launcher/kindle_cover_sleep.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_dbus.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_upstart_dbus.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/dbus_lipc/kindle_power_observer.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_native_query.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_evdev_probe.c" \
    "${WORK_DIR}/third_party/kindle-dev-kit/c/native_query/kindle_startup_snapshot.c" \
    -o "${WORK_DIR}/target/${TARGET}/release/weread-launcher"
