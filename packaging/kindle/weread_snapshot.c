/* In-process static C11 Kindle startup snapshot for WeRead native launcher.
 *
 * Mirrors the exact read-only trust & calibration policy of `native_query.c`
 * while reusing the supervisor's open `kindle_dbus_client` connection,
 * eliminating the `weread-native-query` fork/exec, dynamic linker startup,
 * and second D-Bus handshake on every cold start and wake.
 */
#define _GNU_SOURCE

#include "weread_snapshot.h"
#include "kindle_evdev_probe.h"
#include "kindle_native_query.h"

#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define SNAP_EVENT_KEY 1U
#define SNAP_EVENT_REL 2U
#define SNAP_EVENT_ABS 3U
#define SNAP_MAX_LIPC_REPLY 128U
#define SNAP_MAX_BLANKET_REPLY 1024U

struct sensor_handle {
    int fd;
    bool has_sensor;
    bool used_fast_path;
    uint64_t fs_dev;
    uint64_t inode;
    dev_t rdev;
    struct kindle_evdev_snapshot snapshot;
};

static void snap_copy_str(char *dst, size_t cap, const char *src) {
    if (!dst || cap == 0) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strnlen(src, cap - 1);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static const char *snap_proc_root(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_PROC_ROOT");
    if (v && *v) return v;
#endif
    return "/proc";
}

static const char *snap_dev_input_root(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_DEV_INPUT");
    if (v && *v) return v;
#endif
    return "/dev/input";
}

static const char *snap_sysfs_input_root(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_SYSFS_INPUT");
    if (v && *v) return v;
#endif
    return "/sys/class/input";
}

static bool snap_evdev_mock_enabled(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    return getenv("WEREAD_TEST_EVDEV_MOCK") != NULL;
#else
    return false;
#endif
}

static bool trusted_sensor_name(const char *name) {
    size_t len = strnlen(name, KINDLE_EVDEV_NAME_BYTES);
    return kindle_evdev_name_equals_ci(name, len, "bma4xy_feature") ||
           kindle_evdev_name_has_token_ci(name, len, "kx132");
}

static bool valid_node_stat(const struct stat *st) {
    return snap_evdev_mock_enabled() ? S_ISREG(st->st_mode) : S_ISCHR(st->st_mode);
}

static bool capture_evdev_snapshot(struct kindle_evdev_snapshot *snap) {
    struct kindle_evdev_probe_opts opts = {
        .dev_input_root = snap_dev_input_root(),
        .sysfs_input_root = snap_sysfs_input_root(),
        .allow_regular_nodes = snap_evdev_mock_enabled(),
    };
    return kindle_evdev_capture_snapshot(&opts, snap);
}

static int inspect_sensor_fd(int fd, char name_out[KINDLE_EVDEV_NAME_BYTES]) {
    struct stat st;
    if (fstat(fd, &st) != 0) return -1;
    if (!valid_node_stat(&st)) return 0;

#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    if (snap_evdev_mock_enabled()) {
        char buf[256];
        ssize_t n = pread(fd, buf, sizeof(buf) - 1, 0);
        if (n <= 0) return -1;
        buf[n] = '\0';
        char *nl = strchr(buf, '\n');
        if (nl) *nl = '\0';
        char *sp1 = strchr(buf, ' ');
        if (!sp1) return 0;
        *sp1 = '\0';
        char *sp2 = strchr(sp1 + 1, ' ');
        if (!sp2) return 0;
        *sp2 = '\0';
        unsigned long long ev_val = strtoull(buf, NULL, 16);
        unsigned long long abs_val = strtoull(sp1 + 1, NULL, 16);
        if (!(ev_val & (1ULL << SNAP_EVENT_ABS)) ||
            (ev_val & (1ULL << SNAP_EVENT_KEY)) ||
            (ev_val & (1ULL << SNAP_EVENT_REL)) ||
            abs_val != (1ULL << KINDLE_EVDEV_ABS_PRESSURE)) {
            return 0;
        }
        snap_copy_str(name_out, KINDLE_EVDEV_NAME_BYTES, sp2 + 1);
        return trusted_sensor_name(name_out) ? 1 : 0;
    }
#endif

    struct kindle_evdev_caps caps;
    if (!kindle_evdev_probe_caps(fd, &caps)) return -1;
    if (!kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, SNAP_EVENT_ABS) ||
        kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, SNAP_EVENT_KEY) ||
        kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, SNAP_EVENT_REL) ||
        !kindle_evdev_pressure_only_axes(caps.abs_bits, KINDLE_EVDEV_ABS_WORDS)) {
        return 0;
    }
    memcpy(name_out, caps.name, caps.name_len);
    name_out[caps.name_len] = '\0';
    return trusted_sensor_name(name_out) ? 1 : 0;
}

static int open_event_node(unsigned index) {
    char path[256];
    if (snprintf(path, sizeof(path), "%s/event%u", snap_dev_input_root(), index) >= (int)sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    return open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
}

static void release_sensor(struct sensor_handle *h) {
    if (h->fd >= 0) {
        close(h->fd);
        h->fd = -1;
    }
}

static bool acquire_sensor(struct sensor_handle *h) {
    memset(h, 0, sizeof(*h));
    h->fd = -1;

    struct kindle_evdev_snapshot snap;
    bool snap_ok = capture_evdev_snapshot(&snap);
    if (snap_ok) {
        int found_fd = -1;
        struct stat found_st;
        memset(&found_st, 0, sizeof(found_st));
        bool current = true;

        for (size_t i = 0; i < snap.count; ++i) {
            if (!trusted_sensor_name(snap.entries[i].name)) continue;
            int fd = open_event_node(snap.entries[i].index);
            if (fd < 0) {
                current = false;
                break;
            }
            struct stat st;
            char name[KINDLE_EVDEV_NAME_BYTES];
            if (fstat(fd, &st) != 0 ||
                !valid_node_stat(&st) ||
                (uint64_t)st.st_dev != snap.entries[i].fs_dev ||
                (uint64_t)st.st_ino != snap.entries[i].inode ||
                st.st_rdev != snap.entries[i].rdev ||
                inspect_sensor_fd(fd, name) != 1 ||
                strcmp(name, snap.entries[i].name) != 0) {
                close(fd);
                current = false;
                break;
            }
            if (found_fd >= 0) {
                close(fd);
                close(found_fd);
                return false;
            }
            found_fd = fd;
            found_st = st;
        }
        if (current && found_fd >= 0) {
            struct kindle_evdev_snapshot recheck;
            if (capture_evdev_snapshot(&recheck) &&
                kindle_evdev_snapshots_equal(&snap, &recheck)) {
                h->fd = found_fd;
                h->has_sensor = true;
                h->used_fast_path = true;
                h->fs_dev = (uint64_t)found_st.st_dev;
                h->inode = (uint64_t)found_st.st_ino;
                h->rdev = found_st.st_rdev;
                h->snapshot = snap;
                return true;
            }
        }
        if (found_fd >= 0) close(found_fd);
    }

    int found_fd = -1;
    struct stat found_st;
    memset(&found_st, 0, sizeof(found_st));
    for (unsigned idx = 0; idx < KINDLE_EVDEV_MAX_EVENTS; ++idx) {
        int fd = open_event_node(idx);
        if (fd < 0) {
            if (errno == ENOENT) continue;
            if (found_fd >= 0) close(found_fd);
            return false;
        }
        char name[KINDLE_EVDEV_NAME_BYTES];
        int match = inspect_sensor_fd(fd, name);
        if (match < 0) {
            close(fd);
            if (found_fd >= 0) close(found_fd);
            return false;
        }
        if (match == 1) {
            if (found_fd >= 0 || fstat(fd, &found_st) != 0) {
                close(fd);
                if (found_fd >= 0) close(found_fd);
                return false;
            }
            found_fd = fd;
        } else {
            close(fd);
        }
    }
    h->fd = found_fd;
    h->has_sensor = (found_fd >= 0);
    h->used_fast_path = (found_fd < 0 && snap_ok);
    if (found_fd >= 0) {
        h->fs_dev = (uint64_t)found_st.st_dev;
        h->inode = (uint64_t)found_st.st_ino;
        h->rdev = found_st.st_rdev;
    } else if (snap_ok) {
        h->snapshot = snap;
    }
    return true;
}

static bool reverify_sensor(const struct sensor_handle *h) {
    if (h->has_sensor) {
        struct stat st;
        if (h->fd < 0 || fstat(h->fd, &st) != 0 ||
            !valid_node_stat(&st) ||
            (uint64_t)st.st_dev != h->fs_dev ||
            (uint64_t)st.st_ino != h->inode ||
            st.st_rdev != h->rdev) {
            return false;
        }
        if (h->used_fast_path) {
            struct kindle_evdev_snapshot current;
            return capture_evdev_snapshot(&current) &&
                   kindle_evdev_snapshots_equal(&h->snapshot, &current);
        }
        bool saw_pinned = false;
        for (unsigned idx = 0; idx < KINDLE_EVDEV_MAX_EVENTS; ++idx) {
            char path[256];
            if (snprintf(path, sizeof(path), "%s/event%u", snap_dev_input_root(), idx) >= (int)sizeof(path)) {
                return false;
            }
            struct stat nst;
            if (lstat(path, &nst) != 0) {
                if (errno == ENOENT) continue;
                return false;
            }
            if ((uint64_t)nst.st_dev == h->fs_dev &&
                (uint64_t)nst.st_ino == h->inode &&
                nst.st_rdev == h->rdev) {
                saw_pinned = true;
                continue;
            }
            int fd = open_event_node(idx);
            if (fd < 0) {
                if (errno == ENOENT) continue;
                return false;
            }
            char name[KINDLE_EVDEV_NAME_BYTES];
            int match = inspect_sensor_fd(fd, name);
            close(fd);
            if (match != 0) return false;
        }
        return saw_pinned;
    }
    if (h->used_fast_path) {
        struct kindle_evdev_snapshot current;
        return capture_evdev_snapshot(&current) &&
               kindle_evdev_snapshots_equal(&h->snapshot, &current);
    }
    for (unsigned idx = 0; idx < KINDLE_EVDEV_MAX_EVENTS; ++idx) {
        int fd = open_event_node(idx);
        if (fd < 0) {
            if (errno == ENOENT) continue;
            return false;
        }
        char name[KINDLE_EVDEV_NAME_BYTES];
        int match = inspect_sensor_fd(fd, name);
        close(fd);
        if (match != 0) return false;
    }
    return true;
}

static bool probe_fb_rotation(uint32_t *rotation) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *override = getenv("WEREAD_TEST_FB_ROTATE");
    if (override && *override) {
        uint64_t v = 0;
        if (kindle_parse_u64_strict(override, strlen(override), &v) && v <= 3U) {
            *rotation = (uint32_t)v;
            return true;
        }
        return false;
    }
#endif
    struct kindle_nq_fb_info info;
    if (!kindle_nq_probe_framebuffer(NULL, &info) || info.rotate > 3U) return false;
    *rotation = info.rotate;
    return true;
}

static const char *map_accel_direction(const char *raw, bool is_scribe) {
    if (strcmp(raw, "U") == 0) return "U";
    if (strcmp(raw, "D") == 0) return "D";
    if (is_scribe && strcmp(raw, "L") == 0) return "U";
    if (is_scribe && strcmp(raw, "R") == 0) return "D";
    return NULL;
}

static bool parse_cover_sleep_value(const char *reply) {
    if (!reply || strstr(reply, "ad_screensaver") != NULL) return false;
    for (const char *c = reply; *c; ++c) {
        if (!isspace((unsigned char)*c)) return true;
    }
    return false;
}

static bool scan_awesome_proc(struct weread_snapshot_result *out) {
    DIR *dir = opendir(snap_proc_root());
    if (!dir) return false;
    int proc_fd = dirfd(dir);
    bool any_running = false;
    bool any_stopped = false;

    struct dirent *de;
    while ((de = readdir(dir)) != NULL) {
        const char *name = de->d_name;
        if (name[0] < '1' || name[0] > '9') continue;
        pid_t pid = 0;
        if (!kindle_parse_pid_strict(name, &pid)) continue;

        char rel[64];
        if (snprintf(rel, sizeof(rel), "%s/stat", name) >= (int)sizeof(rel)) continue;
        int fd = openat(proc_fd, rel, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
        if (fd < 0) continue;
        char buf[1024];
        ssize_t n = -1;
        do {
            n = read(fd, buf, sizeof(buf) - 1);
        } while (n < 0 && errno == EINTR);
        close(fd);
        if (n <= 0 || (size_t)n >= sizeof(buf) - 1) continue;
        buf[n] = '\0';

        char *lp = strchr(buf, '(');
        char *rp = strrchr(buf, ')');
        if (!lp || !rp || rp <= lp + 1) continue;
        if ((size_t)(rp - (lp + 1)) != 7 || memcmp(lp + 1, "awesome", 7) != 0) continue;
        if (rp[1] != ' ' || rp[2] == '\0') continue;

        char state = rp[2];
        if (out->wm_count >= KINDLE_LAUNCHER_MAX_PAUSED_WM) {
            closedir(dir);
            return false;
        }
        out->wm_pids[out->wm_count++] = pid;
        if (state == 'T' || state == 't') any_stopped = true;
        else if (state != 'Z' && state != 'X' && state != 'x') any_running = true;
    }
    closedir(dir);

    snap_copy_str(out->wm_state, sizeof(out->wm_state),
                  any_stopped ? "stopped" : (any_running ? "running" : "none"));
    return true;
}

static bool calibrate_portrait_dbus(struct kindle_dbus_client *dbus,
                                    bool is_scribe,
                                    const char *prefetched_power,
                                    uint64_t deadline_ms,
                                    char out[16]) {
    if (!prefetched_power || strcmp(prefetched_power, "active") != 0) {
        return false;
    }

    struct sensor_handle sensor;
    memset(&sensor, 0, sizeof(sensor));
    sensor.fd = -1;
    bool ok = false;

    uint32_t rot_before = 0, rot_after = 0;
    const char *first_dir = NULL;
    char reply[SNAP_MAX_LIPC_REPLY + 1];
    size_t rlen = 0;

    if (!acquire_sensor(&sensor) || !probe_fb_rotation(&rot_before)) {
        goto cleanup;
    }

    if (sensor.has_sensor) {
        if (!kindle_dbus_lipc_get_string(dbus, "com.lab126.winmgr", "accelerometer",
                                         true, deadline_ms, reply, sizeof(reply), &rlen)) {
            goto cleanup;
        }
        first_dir = map_accel_direction(reply, is_scribe);
        if (!first_dir) goto cleanup;
    } else {
        first_dir = "FIXED";
    }

    if (!reverify_sensor(&sensor) || !probe_fb_rotation(&rot_after) || rot_after != rot_before) {
        goto cleanup;
    }

    if (sensor.has_sensor) {
        /* Pipeline second accelerometer check + trailing powerd/state active check in 1 RTT. */
        struct kindle_lipc_query verify[2];
        memset(verify, 0, sizeof(verify));
        verify[0] = (struct kindle_lipc_query){
            .service = "com.lab126.winmgr",
            .property = "accelerometer",
            .trim = true,
            .optional = true,
            .max_len = SNAP_MAX_LIPC_REPLY,
        };
        verify[1] = (struct kindle_lipc_query){
            .service = "com.lab126.powerd",
            .property = "state",
            .trim = true,
            .optional = true,
            .max_len = SNAP_MAX_LIPC_REPLY,
        };
        if (!kindle_dbus_lipc_query_batch(dbus, verify, 2, deadline_ms) ||
            !verify[0].ok || !verify[1].ok) {
            goto cleanup;
        }
        const char *second_dir = map_accel_direction(verify[0].value, is_scribe);
        if (!second_dir || strcmp(second_dir, first_dir) != 0 ||
            strcmp(verify[1].value, "active") != 0) {
            goto cleanup;
        }
    } else {
        if (!kindle_dbus_lipc_get_string(dbus, "com.lab126.powerd", "state",
                                         true, deadline_ms, reply, sizeof(reply), &rlen) ||
            strcmp(reply, "active") != 0) {
            goto cleanup;
        }
    }

    int n = snprintf(out, 16, "%s:%u", first_dir, (unsigned int)rot_before);
    if (n > 0 && n < 16) ok = true;

cleanup:
    release_sensor(&sensor);
    return ok;
}

bool weread_run_inprocess_snapshot(struct kindle_dbus_client *dbus,
                                   const char *profile,
                                   bool with_cover,
                                   bool with_theme,
                                   uint64_t deadline_ms,
                                   struct weread_snapshot_result *out) {
    if (!dbus || dbus->fd < 0 || !profile || !out) return false;
    memset(out, 0, sizeof(*out));
    out->cover_sleep = with_cover ? 0 : -1;

    if (!scan_awesome_proc(out)) return false;

    bool is_scribe = (strcmp(profile, "scribe") == 0);
    bool need_theme = (with_theme && strcmp(out->wm_state, "running") == 0);
    if (!with_cover && !need_theme) return true;

    struct kindle_lipc_query batch[3];
    memset(batch, 0, sizeof(batch));
    size_t count = 0;
    int idx_cover = -1, idx_epdc = -1, idx_power = -1;

    if (with_cover) {
        idx_cover = (int)count;
        batch[count++] = (struct kindle_lipc_query){
            .service = "com.lab126.blanket",
            .property = "load",
            .trim = false,
            .optional = true,
            .max_len = SNAP_MAX_BLANKET_REPLY,
        };
    }
    if (need_theme) {
        idx_epdc = (int)count;
        batch[count++] = (struct kindle_lipc_query){
            .service = "com.lab126.winmgr",
            .property = "epdcMode",
            .trim = true,
            .optional = true,
            .max_len = SNAP_MAX_LIPC_REPLY,
        };
        idx_power = (int)count;
        batch[count++] = (struct kindle_lipc_query){
            .service = "com.lab126.powerd",
            .property = "state",
            .trim = true,
            .optional = true,
            .max_len = SNAP_MAX_LIPC_REPLY,
        };
    }

    bool batch_ok = kindle_dbus_lipc_query_batch(dbus, batch, count, deadline_ms);
    if (!batch_ok) return false;

    if (with_cover && idx_cover >= 0 && batch[idx_cover].ok && batch[idx_cover].value_len > 0) {
        out->cover_sleep = parse_cover_sleep_value(batch[idx_cover].value) ? 1 : 0;
    }
    if (need_theme) {
        if (idx_epdc >= 0 && batch[idx_epdc].ok &&
            (strcmp(batch[idx_epdc].value, "Y8") == 0 ||
             strcmp(batch[idx_epdc].value, "Y8INV") == 0)) {
            snap_copy_str(out->epdc, sizeof(out->epdc), batch[idx_epdc].value);
        }
        const char *power_state = (idx_power >= 0 && batch[idx_power].ok)
                                      ? batch[idx_power].value
                                      : NULL;
        char cal[16] = { 0 };
        if (calibrate_portrait_dbus(dbus, is_scribe, power_state, deadline_ms, cal)) {
            snap_copy_str(out->portrait, sizeof(out->portrait), cal);
        }
    }
    return true;
}
