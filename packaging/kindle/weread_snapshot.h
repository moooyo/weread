#ifndef WEREAD_SNAPSHOT_H
#define WEREAD_SNAPSHOT_H

#include "kindle_dbus.h"
#include "kindle_launcher.h"

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

struct weread_snapshot_result {
    char wm_state[16];
    pid_t wm_pids[KINDLE_LAUNCHER_MAX_PAUSED_WM];
    size_t wm_count;
    int cover_sleep; /* -1 skipped, 0 unsupported/ads, 1 supported */
    char epdc[16];
    char portrait[16];
};

/* Run the complete read-only Kindle startup snapshot in-process over an
 * already-authenticated system D-Bus connection:
 * - `/proc` scan for `awesome` window-manager processes
 * - Single pipelined D-Bus batch for `blanket/load`, `winmgr/epdcMode`, `powerd/state`
 * - Trusted evdev portrait sensor + `/dev/fb0` rotation + double-checked
 *   `winmgr/accelerometer` calibration (matching `weread-native-query` policy).
 *
 * Returns true if the snapshot completed cleanly (optional theme/portrait
 * fields remain empty when unavailable rather than failing startup). */
bool weread_run_inprocess_snapshot(struct kindle_dbus_client *dbus,
                                   const char *profile,
                                   bool with_cover,
                                   bool with_theme,
                                   uint64_t deadline_ms,
                                   struct weread_snapshot_result *out);

#ifdef __cplusplus
}
#endif

#endif /* WEREAD_SNAPSHOT_H */
