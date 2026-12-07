/* Single-process, read-only firmware-ABI native startup and portrait helper. */
#define _GNU_SOURCE
#include "kindle_dbus.h"
#include "kindle_evdev_probe.h"
#include "kindle_native_query.h"
#include "kindle_startup_snapshot.h"

#include <ctype.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/types.h>
#include <unistd.h>

#define MAX_EVENTS KINDLE_EVDEV_MAX_EVENTS
#define MAX_WM_PIDS 32
#define NAME_BYTES KINDLE_EVDEV_NAME_BYTES
#define MAX_LIPC_REPLY 128
#define MAX_BLANKET_REPLY 1024
#define EVENT_KEY 1U
#define EVENT_RELATIVE 2U
#define EVENT_ABSOLUTE 3U
#define PRESSURE_AXIS KINDLE_EVDEV_ABS_PRESSURE

typedef void Connection;
struct LipcApi {
    Connection *(*open)(void);
    void (*close)(Connection *);
    int (*get)(Connection *, const char *, const char *, char **);
    void (*free_value)(char *);
};

struct SensorHandle {
    int fd;
    int has_sensor;
    int used_fast_path;
    uint64_t fs_dev;
    uint64_t inode;
    dev_t rdev;
    struct kindle_evdev_snapshot snapshot;
};

#ifdef WEREAD_QUERY_TEST_FIXTURE
static void fixture_trace(const char *event) {
    const char *path = getenv("WEREAD_TEST_SENSOR_TRACE");
    if (!path || !*path) return;
    FILE *file = fopen(path, "a");
    if (file) {
        (void)fprintf(file, "%s\n", event);
        (void)fclose(file);
    }
}
#else
static void fixture_trace(const char *event) { (void)event; }
#endif

static int write_all(const void *data, size_t remaining) {
    const unsigned char *cursor = data;
    while (remaining) {
        ssize_t count = write(STDOUT_FILENO, cursor, remaining);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return -1;
        cursor += count;
        remaining -= (size_t)count;
    }
    return 0;
}

#define DBUS_DEADLINE_MS 4000U

struct LipcSession {
    int use_dbus;
    struct kindle_dbus_client dbus;
    struct LipcApi api;
    void *library;
    Connection *connection;
};

static uint64_t dbus_deadline_from_now(void) {
    uint64_t now = kindle_dbus_monotonic_ms();
    return (now == UINT64_MAX) ? UINT64_MAX : (now + DBUS_DEADLINE_MS);
}

static void *load_lipc(struct LipcApi *api) {
#ifdef WEREAD_QUERY_TEST_LIBRARY
    void *library = dlopen(WEREAD_QUERY_TEST_LIBRARY, RTLD_NOW | RTLD_LOCAL);
#else
    void *library = dlopen("/usr/lib/liblipc.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!library) library = dlopen("/usr/lib/liblipc.so.1.0", RTLD_NOW | RTLD_LOCAL);
#endif
    if (!library) return NULL;
    api->open = (Connection *(*)(void))dlsym(library, "LipcOpenNoName");
    api->close = (void (*)(Connection *))dlsym(library, "LipcClose");
    api->get = (int (*)(Connection *, const char *, const char *, char **))dlsym(library, "LipcGetStringProperty");
    api->free_value = (void (*)(char *))dlsym(library, "LipcFreeString");
    if (api->open && api->close && api->get && api->free_value) return library;
    dlclose(library);
    return NULL;
}

static int open_lipc_session(struct LipcSession *session) {
    memset(session, 0, sizeof(*session));
    session->dbus.fd = -1;
#ifdef WEREAD_QUERY_TEST_FIXTURE
    const char *test_dbus = getenv("WEREAD_TEST_DBUS_SOCKET");
    if (test_dbus && *test_dbus) {
        if (kindle_dbus_connect(&session->dbus, test_dbus, dbus_deadline_from_now())) {
            session->use_dbus = 1;
            return 0;
        }
        return -1;
    }
#endif
#ifndef WEREAD_QUERY_TEST_LIBRARY
    if (kindle_dbus_connect(&session->dbus, KINDLE_DBUS_DEFAULT_SOCKET, dbus_deadline_from_now())) {
        session->use_dbus = 1;
        return 0;
    }
#endif
    session->library = load_lipc(&session->api);
    if (!session->library) return -1;
    session->connection = session->api.open();
    if (!session->connection) {
        dlclose(session->library);
        session->library = NULL;
        return -1;
    }
    return 0;
}

static void close_lipc_session(struct LipcSession *session) {
    if (session->use_dbus) {
        kindle_dbus_close(&session->dbus);
        session->use_dbus = 0;
    }
    if (session->connection) {
        session->api.close(session->connection);
        session->connection = NULL;
    }
    if (session->library) {
        dlclose(session->library);
        session->library = NULL;
    }
}

static int query_lipc_bounded(struct LipcSession *session,
                              const char *service, const char *property,
                              char *out, size_t max_len) {
    if (session->use_dbus) {
        size_t out_len = 0;
        if (!kindle_dbus_lipc_get_string(&session->dbus, service, property, false,
                                         dbus_deadline_from_now(), out, max_len + 1U, &out_len)) {
            return -1;
        }
        return (out_len > 0 && out_len <= max_len) ? 0 : -1;
    }
    char *value = NULL;
    int status = session->api.get(session->connection, service, property, &value);
    size_t length = value ? strnlen(value, max_len + 1) : 0;
    int ok = (status == 0 && value != NULL && length > 0 && length <= max_len);
    if (ok) {
        memcpy(out, value, length);
        out[length] = '\0';
    }
    if (value) session->api.free_value(value);
    return ok ? 0 : -1;
}

static int query_lipc(struct LipcSession *session,
                      const char *service, const char *property,
                      char out[MAX_LIPC_REPLY + 1]) {
    return query_lipc_bounded(session, service, property, out, MAX_LIPC_REPLY);
}

static int parse_u64_strict(const char *start, size_t len, uint64_t *value) {
    if (len == 0) return -1;
    uint64_t acc = 0;
    for (size_t i = 0; i < len; ++i) {
        if (start[i] < '0' || start[i] > '9') return -1;
        uint64_t digit = (uint64_t)(start[i] - '0');
        if (acc > (UINT64_MAX - digit) / 10U) return -1;
        acc = acc * 10U + digit;
    }
    *value = acc;
    return 0;
}

static int trusted_name(const char *name) {
    size_t len = strnlen(name, NAME_BYTES);
    return (kindle_evdev_name_equals_ci(name, len, "bma4xy_feature") ||
            kindle_evdev_name_has_token_ci(name, len, "kx132"))
        ? 1
        : 0;
}

static const char *dev_input_root(void) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    const char *override = getenv("WEREAD_TEST_DEV_INPUT");
    if (override && *override) return override;
#endif
    return "/dev/input";
}

static const char *sysfs_input_root(void) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    const char *override = getenv("WEREAD_TEST_SYSFS_INPUT");
    if (override && *override) return override;
#endif
    return "/sys/class/input";
}

static bool evdev_mock_enabled(void) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    return getenv("WEREAD_TEST_EVDEV_MOCK") != NULL;
#else
    return false;
#endif
}

static int is_valid_node_stat(const struct stat *st) {
    if (evdev_mock_enabled()) {
        return S_ISREG(st->st_mode);
    }
    return S_ISCHR(st->st_mode);
}

static int capture_snapshot(struct kindle_evdev_snapshot *snap) {
    struct kindle_evdev_probe_opts opts = {
        .dev_input_root = dev_input_root(),
        .sysfs_input_root = sysfs_input_root(),
        .allow_regular_nodes = evdev_mock_enabled(),
    };
    return kindle_evdev_capture_snapshot(&opts, snap) ? 0 : -1;
}

/* Returns 1 if fd is a trusted pressure-only sensor, 0 if not, -1 on I/O error. */
static int inspect_sensor_fd(int fd, char name_out[NAME_BYTES]) {
    struct stat st;
    if (fstat(fd, &st) != 0) return -1;
    if (!is_valid_node_stat(&st)) return 0;

#ifdef WEREAD_QUERY_TEST_FIXTURE
    if (evdev_mock_enabled()) {
        /* Mock file format: "<ev_hex> <abs_hex> <name>\n" */
        char buf[256];
        ssize_t n = pread(fd, buf, sizeof(buf) - 1, 0);
        if (n <= 0) return -1;
        buf[n] = '\0';
        char *nl = strchr(buf, '\n');
        if (nl) *nl = '\0';
        unsigned long long ev_val = 0, abs_val = 0;
        char *sp1 = strchr(buf, ' ');
        if (!sp1) return 0;
        *sp1 = '\0';
        char *sp2 = strchr(sp1 + 1, ' ');
        if (!sp2) return 0;
        *sp2 = '\0';
        ev_val = strtoull(buf, NULL, 16);
        abs_val = strtoull(sp1 + 1, NULL, 16);
        if (!(ev_val & (1ULL << EVENT_ABSOLUTE)) ||
            (ev_val & (1ULL << EVENT_KEY)) ||
            (ev_val & (1ULL << EVENT_RELATIVE)) ||
            abs_val != (1ULL << PRESSURE_AXIS)) {
            return 0;
        }
        const char *mname = sp2 + 1;
        size_t mlen = strnlen(mname, NAME_BYTES - 1);
        memcpy(name_out, mname, mlen);
        name_out[mlen] = '\0';
        return trusted_name(name_out) ? 1 : 0;
    }
#endif

    struct kindle_evdev_caps caps;
    if (!kindle_evdev_probe_caps(fd, &caps)) return -1;
    if (!kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, EVENT_ABSOLUTE) ||
        kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, EVENT_KEY) ||
        kindle_evdev_has_bit(caps.ev_bits, KINDLE_EVDEV_EV_WORDS, EVENT_RELATIVE) ||
        !kindle_evdev_pressure_only_axes(caps.abs_bits, KINDLE_EVDEV_ABS_WORDS)) {
        return 0;
    }
    memcpy(name_out, caps.name, caps.name_len);
    name_out[caps.name_len] = '\0';
    return trusted_name(name_out) ? 1 : 0;
}

static int open_event_node(int index) {
    char path[256];
    if (snprintf(path, sizeof(path), "%s/event%d", dev_input_root(), index) >= (int)sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
    if (fd >= 0) fixture_trace("open_event");
    return fd;
}

static void close_event_fd(int fd) {
    if (fd >= 0) {
        fixture_trace("close_event");
        close(fd);
    }
}

static void release_sensor(struct SensorHandle *handle) {
    if (handle->fd >= 0) {
        close_event_fd(handle->fd);
        handle->fd = -1;
    }
}

static int acquire_sensor(struct SensorHandle *handle) {
    memset(handle, 0, sizeof(*handle));
    handle->fd = -1;

    struct kindle_evdev_snapshot snap;
    int snap_ok = (capture_snapshot(&snap) == 0);
    if (snap_ok) {
        int found_fd = -1;
        struct stat found_st;
        memset(&found_st, 0, sizeof(found_st));
        int current = 1;
        for (size_t i = 0; i < snap.count; ++i) {
            if (!trusted_name(snap.entries[i].name)) continue;
            int fd = open_event_node((int)snap.entries[i].index);
            if (fd < 0) {
                current = 0;
                break;
            }
            struct stat st;
            char name[NAME_BYTES];
            if (fstat(fd, &st) != 0 ||
                !is_valid_node_stat(&st) ||
                (uint64_t)st.st_dev != snap.entries[i].fs_dev ||
                (uint64_t)st.st_ino != snap.entries[i].inode ||
                st.st_rdev != snap.entries[i].rdev ||
                inspect_sensor_fd(fd, name) != 1 ||
                strcmp(name, snap.entries[i].name) != 0) {
                close_event_fd(fd);
                current = 0;
                break;
            }
            if (found_fd >= 0) {
                /* Multiple trusted sensors are ambiguous: hard error. */
                close_event_fd(fd);
                close_event_fd(found_fd);
                return -1;
            }
            found_fd = fd;
            found_st = st;
        }
        if (current && found_fd >= 0) {
            struct kindle_evdev_snapshot recheck;
            if (capture_snapshot(&recheck) == 0 && kindle_evdev_snapshots_equal(&snap, &recheck)) {
                handle->fd = found_fd;
                handle->has_sensor = 1;
                handle->used_fast_path = 1;
                handle->fs_dev = (uint64_t)found_st.st_dev;
                handle->inode = (uint64_t)found_st.st_ino;
                handle->rdev = found_st.st_rdev;
                handle->snapshot = snap;
                fixture_trace("fast_path_accepted");
                return 0;
            }
        }
        close_event_fd(found_fd);
    }

    /* Authoritative descriptor scan fallback. */
    fixture_trace("descriptor_fallback");
    int found_fd = -1;
    struct stat found_st;
    memset(&found_st, 0, sizeof(found_st));
    for (int index = 0; index < (int)MAX_EVENTS; ++index) {
        int fd = open_event_node(index);
        if (fd < 0) {
            if (errno == ENOENT) continue;
            close_event_fd(found_fd);
            return -1;
        }
        char name[NAME_BYTES];
        int match = inspect_sensor_fd(fd, name);
        if (match < 0) {
            close_event_fd(fd);
            close_event_fd(found_fd);
            return -1;
        }
        if (match == 1) {
            if (found_fd >= 0) {
                close_event_fd(fd);
                close_event_fd(found_fd);
                return -1;
            }
            if (fstat(fd, &found_st) != 0) {
                close_event_fd(fd);
                return -1;
            }
            found_fd = fd;
        } else {
            close_event_fd(fd);
        }
    }
    handle->fd = found_fd;
    handle->has_sensor = (found_fd >= 0);
    handle->used_fast_path = (found_fd < 0 && snap_ok);
    if (found_fd >= 0) {
        handle->fs_dev = (uint64_t)found_st.st_dev;
        handle->inode = (uint64_t)found_st.st_ino;
        handle->rdev = found_st.st_rdev;
    } else if (snap_ok) {
        handle->snapshot = snap;
    }
    return 0;
}

static int reverify_sensor(const struct SensorHandle *handle) {
    if (handle->has_sensor) {
        struct stat st;
        if (handle->fd < 0 || fstat(handle->fd, &st) != 0 ||
            !is_valid_node_stat(&st) ||
            (uint64_t)st.st_dev != handle->fs_dev ||
            (uint64_t)st.st_ino != handle->inode ||
            st.st_rdev != handle->rdev) {
            return -1;
        }
        if (handle->used_fast_path) {
            struct kindle_evdev_snapshot current;
            if (capture_snapshot(&current) != 0 || !kindle_evdev_snapshots_equal(&handle->snapshot, &current)) {
                return -1;
            }
            fixture_trace("reverify_fast_path_ok");
            return 0;
        }
        /* Fallback recheck without closing the already-verified descriptor. */
        int saw_pinned = 0;
        for (int index = 0; index < (int)MAX_EVENTS; ++index) {
            char path[256];
            if (snprintf(path, sizeof(path), "%s/event%d", dev_input_root(), index) >= (int)sizeof(path)) {
                return -1;
            }
            struct stat node_st;
            if (lstat(path, &node_st) != 0) {
                if (errno == ENOENT) continue;
                return -1;
            }
            if ((uint64_t)node_st.st_dev == handle->fs_dev &&
                (uint64_t)node_st.st_ino == handle->inode &&
                node_st.st_rdev == handle->rdev) {
                saw_pinned = 1;
                continue;
            }
            int fd = open_event_node(index);
            if (fd < 0) {
                if (errno == ENOENT) continue;
                return -1;
            }
            char name[NAME_BYTES];
            int match = inspect_sensor_fd(fd, name);
            close_event_fd(fd);
            if (match != 0) return -1;
        }
        return saw_pinned ? 0 : -1;
    }

    if (handle->used_fast_path) {
        struct kindle_evdev_snapshot current;
        if (capture_snapshot(&current) != 0 || !kindle_evdev_snapshots_equal(&handle->snapshot, &current)) {
            return -1;
        }
        return 0;
    }
    for (int index = 0; index < (int)MAX_EVENTS; ++index) {
        int fd = open_event_node(index);
        if (fd < 0) {
            if (errno == ENOENT) continue;
            return -1;
        }
        char name[NAME_BYTES];
        int match = inspect_sensor_fd(fd, name);
        close_event_fd(fd);
        if (match != 0) return -1;
    }
    return 0;
}

static int probe_framebuffer_rotation(uint32_t *rotation) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    const char *seq_file = getenv("WEREAD_TEST_FB_ROTATE_FILE");
    if (seq_file && *seq_file) {
        static int call_index = 0;
        FILE *f = fopen(seq_file, "r");
        if (!f) return -1;
        char line[64];
        int idx = 0;
        int found = 0;
        while (fgets(line, sizeof(line), f)) {
            if (idx == call_index) {
                found = 1;
                break;
            }
            ++idx;
        }
        fclose(f);
        ++call_index;
        if (!found) return -1;
        uint64_t val = 0;
        size_t len = strcspn(line, "\r\n");
        if (parse_u64_strict(line, len, &val) != 0 || val > 3U) return -1;
        *rotation = (uint32_t)val;
        return 0;
    }
#endif
    struct kindle_nq_fb_info info;
    if (!kindle_nq_probe_framebuffer(NULL, &info) || info.rotate > 3U) return -1;
    *rotation = info.rotate;
    return 0;
}

static const char *map_direction(const char *raw, int is_scribe) {
    if (strcmp(raw, "U") == 0) return "U";
    if (strcmp(raw, "D") == 0) return "D";
    if (is_scribe && strcmp(raw, "L") == 0) return "U";
    if (is_scribe && strcmp(raw, "R") == 0) return "D";
    return NULL;
}

static int parse_device_profile(const char *arg, int *is_scribe) {
    if (strcmp(arg, "scribe") == 0) {
        *is_scribe = 1;
        return 0;
    }
    if (strcmp(arg, "pw5") == 0 || strcmp(arg, "pw6") == 0 || strcmp(arg, "scribe2025") == 0) {
        *is_scribe = 0;
        return 0;
    }
    return -1;
}

static const char *proc_root(void) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    const char *override = getenv("WEREAD_TEST_PROC_ROOT");
    if (override && *override) return override;
#endif
    return "/proc";
}

struct WmSnapshot {
    int any_running;
    int any_stopped;
    size_t count;
    unsigned long pids[MAX_WM_PIDS];
};

static int scan_awesome_processes(struct WmSnapshot *out) {
    memset(out, 0, sizeof(*out));
    const char *root = proc_root();
    DIR *dir = opendir(root);
    if (!dir) return -1;
    int proc_fd = dirfd(dir);

    struct dirent *entry;
    while ((entry = readdir(dir)) != NULL) {
        const char *name = entry->d_name;
        if (name[0] < '1' || name[0] > '9') continue;
        uint64_t pid_val = 0;
        if (parse_u64_strict(name, strlen(name), &pid_val) != 0 || pid_val > ULONG_MAX) {
            continue;
        }
        char rel[64];
        if (snprintf(rel, sizeof(rel), "%s/stat", name) >= (int)sizeof(rel)) {
            continue;
        }
        int fd = openat(proc_fd, rel, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
        if (fd < 0) continue;
        char buf[1024];
        ssize_t count = -1;
        do {
            count = read(fd, buf, sizeof(buf) - 1);
        } while (count < 0 && errno == EINTR);
        close(fd);
        if (count <= 0 || (size_t)count >= sizeof(buf) - 1) {
            continue;
        }
        buf[count] = '\0';
        char *open_paren = strchr(buf, '(');
        char *close_paren = strrchr(buf, ')');
        if (!open_paren || !close_paren || close_paren <= open_paren + 1) continue;
        size_t comm_len = (size_t)(close_paren - (open_paren + 1));
        if (comm_len != 7 || memcmp(open_paren + 1, "awesome", 7) != 0) continue;
        if (close_paren[1] != ' ' || close_paren[2] == '\0') continue;
        char state = close_paren[2];
        if (out->count >= MAX_WM_PIDS) {
            closedir(dir);
            return -1;
        }
        out->pids[out->count++] = (unsigned long)pid_val;
        if (state == 'T' || state == 't') {
            out->any_stopped = 1;
        } else if (state != 'Z' && state != 'X' && state != 'x') {
            out->any_running = 1;
        }
    }
    closedir(dir);
    return 0;
}

static int parse_cover_sleep_reply(const char *reply) {
    if (strstr(reply, "ad_screensaver") != NULL) {
        return 0;
    }
    for (const char *cursor = reply; *cursor; ++cursor) {
        if (!isspace((unsigned char)*cursor)) {
            return 1;
        }
    }
    return 0;
}

static const char *parse_epdc_mode_reply(const char *reply) {
    int mode = kindle_nq_parse_epdc_mode(reply);
    if (mode == 0) return "Y8";
    if (mode == 1) return "Y8INV";
    return "unknown";
}

static int query_cover_sleep(struct LipcSession *session) {
    char reply[MAX_BLANKET_REPLY + 1];
    if (query_lipc_bounded(session, "com.lab126.blanket", "load", reply, MAX_BLANKET_REPLY) != 0) {
        return 0;
    }
    return parse_cover_sleep_reply(reply);
}

static const char *query_epdc_mode(struct LipcSession *session) {
    char reply[MAX_LIPC_REPLY + 1];
    if (query_lipc(session, "com.lab126.winmgr", "epdcMode", reply) != 0) {
        return "unavailable";
    }
    return parse_epdc_mode_reply(reply);
}

static int calibrate_portrait_with_session(struct LipcSession *session,
                                           int is_scribe,
                                           int has_prefetched_power,
                                           const char *prefetched_power,
                                           char out[16]) {
    int ok = 0;
    struct SensorHandle sensor;
    memset(&sensor, 0, sizeof(sensor));
    sensor.fd = -1;

    char reply[MAX_LIPC_REPLY + 1];
    uint32_t rot_before = 0, rot_after = 0;
    const char *first_dir = NULL;
    const char *second_dir = NULL;

    /* 1. Require active power before sampling. */
    if (has_prefetched_power) {
        if (!prefetched_power || strcmp(prefetched_power, "active") != 0) {
            goto cleanup;
        }
    } else if (query_lipc(session, "com.lab126.powerd", "state", reply) != 0 ||
               strcmp(reply, "active") != 0) {
        goto cleanup;
    }

    /* 2. First sensor identity & framebuffer rotation sample (keep sensor fd open). */
    if (acquire_sensor(&sensor) != 0 || probe_framebuffer_rotation(&rot_before) != 0) {
        goto cleanup;
    }

    /* 3. First native direction read when a trusted sensor exists. */
    if (sensor.has_sensor) {
        if (query_lipc(session, "com.lab126.winmgr", "accelerometer", reply) != 0) {
            goto cleanup;
        }
        first_dir = map_direction(reply, is_scribe);
        if (!first_dir) goto cleanup;
    } else {
        first_dir = "FIXED";
    }

    /* 4. Reverify sensor stability (reusing the open fd) and framebuffer rotation. */
    if (reverify_sensor(&sensor) != 0 ||
        probe_framebuffer_rotation(&rot_after) != 0 ||
        rot_after != rot_before) {
        goto cleanup;
    }

    /* 5. Second native direction read when applicable. */
    if (sensor.has_sensor) {
        if (query_lipc(session, "com.lab126.winmgr", "accelerometer", reply) != 0) {
            goto cleanup;
        }
        second_dir = map_direction(reply, is_scribe);
        if (!second_dir || strcmp(second_dir, first_dir) != 0) goto cleanup;
    }

    /* 6. Require active power after sampling. */
    if (query_lipc(session, "com.lab126.powerd", "state", reply) != 0 ||
        strcmp(reply, "active") != 0) {
        goto cleanup;
    }

    int n = snprintf(out, 16, "%s:%u", first_dir, (unsigned int)rot_before);
    if (n > 0 && n < 16) {
        ok = 1;
    }

cleanup:
    release_sensor(&sensor);
    return ok ? 0 : -1;
}

static int run_startup_snapshot(struct LipcSession *session,
                                int is_scribe, int with_cover_sleep, int with_native_theme) {
    struct WmSnapshot wm;
    if (scan_awesome_processes(&wm) != 0) {
        return 1;
    }
    const char *wm_state = wm.any_stopped ? "stopped" : (wm.any_running ? "running" : "none");

    char pids_buf[MAX_WM_PIDS * 12 + 8];
    if (wm.count == 0) {
        strcpy(pids_buf, "none");
    } else {
        size_t pos = 0;
        for (size_t i = 0; i < wm.count; ++i) {
            int written = snprintf(pids_buf + pos, sizeof(pids_buf) - pos,
                                   "%s%lu", i ? " " : "", wm.pids[i]);
            if (written <= 0 || (size_t)written >= sizeof(pids_buf) - pos) return 1;
            pos += (size_t)written;
        }
    }

    const char *cover_sleep = "skipped";
    const char *epdc = "skipped";
    char portrait[16];
    strcpy(portrait, "skipped");
    int need_theme = (with_native_theme && strcmp(wm_state, "running") == 0);

    if (session->use_dbus && (with_cover_sleep || need_theme)) {
        struct kindle_lipc_query batch[KINDLE_DBUS_MAX_BATCH];
        memset(batch, 0, sizeof(batch));
        size_t batch_count = 0;
        int idx_cover = -1, idx_epdc = -1, idx_power = -1;

        if (with_cover_sleep) {
            idx_cover = (int)batch_count;
            batch[batch_count++] = (struct kindle_lipc_query){
                .service = "com.lab126.blanket",
                .property = "load",
                .optional = true,
                .max_len = MAX_BLANKET_REPLY,
            };
        }
        if (need_theme) {
            idx_epdc = (int)batch_count;
            batch[batch_count++] = (struct kindle_lipc_query){
                .service = "com.lab126.winmgr",
                .property = "epdcMode",
                .optional = true,
                .max_len = MAX_LIPC_REPLY,
            };
            idx_power = (int)batch_count;
            batch[batch_count++] = (struct kindle_lipc_query){
                .service = "com.lab126.powerd",
                .property = "state",
                .optional = true,
                .max_len = MAX_LIPC_REPLY,
            };
        }

        int batch_ok = kindle_dbus_lipc_query_batch(
            &session->dbus, batch, batch_count, dbus_deadline_from_now()) ? 1 : 0;
        if (with_cover_sleep) {
            cover_sleep = (batch_ok && idx_cover >= 0 && batch[idx_cover].ok &&
                           batch[idx_cover].value_len > 0 &&
                           parse_cover_sleep_reply(batch[idx_cover].value)) ? "1" : "0";
        }
        if (need_theme) {
            epdc = (batch_ok && idx_epdc >= 0 && batch[idx_epdc].ok &&
                    batch[idx_epdc].value_len > 0)
                       ? parse_epdc_mode_reply(batch[idx_epdc].value)
                       : "unavailable";
            const char *prefetched_power = (batch_ok && idx_power >= 0 && batch[idx_power].ok &&
                                            batch[idx_power].value_len > 0)
                                               ? batch[idx_power].value
                                               : NULL;
            if (calibrate_portrait_with_session(session, is_scribe, 1, prefetched_power, portrait) != 0) {
                strcpy(portrait, "unavailable");
            }
        }
    } else {
        if (with_cover_sleep) {
            cover_sleep = query_cover_sleep(session) ? "1" : "0";
        }
        if (need_theme) {
            epdc = query_epdc_mode(session);
            if (calibrate_portrait_with_session(session, is_scribe, 0, NULL, portrait) != 0) {
                strcpy(portrait, "unavailable");
            }
        }
    }

    char output[512];
    int n = snprintf(output, sizeof(output),
                     "wm_state=%s\nwm_pids=%s\ncover_sleep=%s\nepdc=%s\nportrait=%s\n",
                     wm_state, pids_buf, cover_sleep, epdc, portrait);
    if (n <= 0 || (size_t)n >= sizeof(output)) return 74;
    return write_all(output, (size_t)n) == 0 ? 0 : 74;
}

#ifndef WEREAD_QUERY_TEST_FIXTURE
static int run_startup_snapshot_shared(struct LipcSession *session,
                                       const char *profile,
                                       int with_cover_sleep,
                                       int with_native_theme) {
    struct kindle_startup_snapshot_opts opts;
    memset(&opts, 0, sizeof(opts));
    opts.profile = profile;
    opts.with_cover_sleep = (with_cover_sleep != 0);
    opts.with_native_theme = (with_native_theme != 0);
    opts.fb_rotate_override = -1;

    struct kindle_startup_snapshot_result res;
    if (!kindle_startup_snapshot_run(&session->dbus, &opts, dbus_deadline_from_now(), &res)) {
        return 1;
    }

    char pids_buf[KINDLE_SS_MAX_WM_PIDS * 12 + 8];
    if (res.wm_count == 0) {
        strcpy(pids_buf, "none");
    } else {
        size_t pos = 0;
        for (size_t i = 0; i < res.wm_count; ++i) {
            int written = snprintf(pids_buf + pos, sizeof(pids_buf) - pos,
                                   "%s%lu", i ? " " : "", (unsigned long)res.wm_pids[i]);
            if (written <= 0 || (size_t)written >= sizeof(pids_buf) - pos) return 1;
            pos += (size_t)written;
        }
    }

    int need_theme = (with_native_theme && strcmp(res.wm_state, "running") == 0);
    const char *cover_sleep = !with_cover_sleep ? "skipped" : (res.cover_sleep == 1 ? "1" : "0");
    const char *epdc = !need_theme ? "skipped" : (res.epdc[0] ? res.epdc : "unavailable");
    const char *portrait = !need_theme ? "skipped" : (res.portrait[0] ? res.portrait : "unavailable");

    char output[512];
    int n = snprintf(output, sizeof(output),
                     "wm_state=%s\nwm_pids=%s\ncover_sleep=%s\nepdc=%s\nportrait=%s\n",
                     res.wm_state, pids_buf, cover_sleep, epdc, portrait);
    if (n <= 0 || (size_t)n >= sizeof(output)) return 74;
    return write_all(output, (size_t)n) == 0 ? 0 : 74;
}

static int calibrate_portrait_shared(struct LipcSession *session,
                                     const char *profile,
                                     char out[16]) {
    struct kindle_startup_snapshot_opts opts;
    memset(&opts, 0, sizeof(opts));
    opts.profile = profile;
    opts.with_native_theme = true;
    opts.skip_wm_scan = true;
    opts.fb_rotate_override = -1;

    struct kindle_startup_snapshot_result res;
    if (!kindle_startup_snapshot_run(&session->dbus, &opts, dbus_deadline_from_now(), &res) ||
        res.portrait[0] == '\0') {
        return -1;
    }
    size_t len = strnlen(res.portrait, 15);
    memcpy(out, res.portrait, len);
    out[len] = '\0';
    return 0;
}
#endif

int main(int argc, char **argv) {
    int mode_calibrate = 0;
    int mode_snapshot = 0;
    int with_cover_sleep = 0;
    int with_native_theme = 0;
    int is_scribe = 0;
    const char *profile = NULL;

    if (argc == 4 &&
        strcmp(argv[1], "--calibrate-portrait") == 0 &&
        strcmp(argv[2], "--device") == 0 &&
        parse_device_profile(argv[3], &is_scribe) == 0) {
        mode_calibrate = 1;
        profile = argv[3];
    } else if (argc >= 4 && argc <= 6 &&
               strcmp(argv[1], "--startup-snapshot") == 0 &&
               strcmp(argv[2], "--device") == 0 &&
               parse_device_profile(argv[3], &is_scribe) == 0) {
        mode_snapshot = 1;
        profile = argv[3];
        for (int i = 4; i < argc; ++i) {
            if (strcmp(argv[i], "--with-cover-sleep") == 0 && !with_cover_sleep) {
                with_cover_sleep = 1;
            } else if (strcmp(argv[i], "--with-native-theme") == 0 && !with_native_theme) {
                with_native_theme = 1;
            } else {
                return 64;
            }
        }
    } else {
        return 64;
    }

    signal(SIGPIPE, SIG_IGN);
    alarm(5);

    struct LipcSession session;
    if (open_lipc_session(&session) != 0) return 69;

    int exit_code = 1;
    if (mode_calibrate) {
        char portrait[16];
#ifndef WEREAD_QUERY_TEST_FIXTURE
        int cal_rc = session.use_dbus
                         ? calibrate_portrait_shared(&session, profile, portrait)
                         : calibrate_portrait_with_session(&session, is_scribe, 0, NULL, portrait);
#else
        (void)profile;
        int cal_rc = calibrate_portrait_with_session(&session, is_scribe, 0, NULL, portrait);
#endif
        if (cal_rc == 0) {
            char output[20];
            int n = snprintf(output, sizeof(output), "%s\n", portrait);
            if (n > 0 && (size_t)n < sizeof(output) && write_all(output, (size_t)n) == 0) {
                exit_code = 0;
            } else {
                exit_code = 74;
            }
        }
    } else if (mode_snapshot) {
#ifndef WEREAD_QUERY_TEST_FIXTURE
        exit_code = session.use_dbus
                        ? run_startup_snapshot_shared(&session, profile, with_cover_sleep, with_native_theme)
                        : run_startup_snapshot(&session, is_scribe, with_cover_sleep, with_native_theme);
#else
        exit_code = run_startup_snapshot(&session, is_scribe, with_cover_sleep, with_native_theme);
#endif
    }

    close_lipc_session(&session);
    return exit_code;
}
