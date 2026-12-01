/* Single-process, read-only firmware-ABI native startup and portrait helper. */
#define _GNU_SOURCE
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

#define MAX_EVENTS 32
#define MAX_WM_PIDS 32
#define NAME_BYTES 128
#define MAX_LIPC_REPLY 128
#define MAX_BLANKET_REPLY 1024
#define EVENT_KEY 1U
#define EVENT_RELATIVE 2U
#define EVENT_ABSOLUTE 3U
#define PRESSURE_AXIS 0x18U
#define FBIOGET_VSCREENINFO_REQ 0x4600UL

#define EVDEV_READ_REQ(num, bytes) \
    ((2UL << 30) | ((unsigned long)(bytes) << 16) | ((unsigned long)'E' << 8) | (unsigned long)(num))

_Static_assert(EVDEV_READ_REQ(0x20U, 4) == 0x80044520UL, "EVIOCGBIT(0, 4)");
_Static_assert(EVDEV_READ_REQ(0x20U + EVENT_ABSOLUTE, 8) == 0x80084523UL, "EVIOCGBIT(EV_ABS, 8)");
_Static_assert(EVDEV_READ_REQ(0x06U, NAME_BYTES) == 0x80804506UL, "EVIOCGNAME(128)");

typedef void Connection;
struct LipcApi {
    Connection *(*open)(void);
    void (*close)(Connection *);
    int (*get)(Connection *, const char *, const char *, char **);
    void (*free_value)(char *);
};

struct FbBitfieldAbi {
    uint32_t offset;
    uint32_t length;
    uint32_t msb_right;
};

struct FbVarScreeninfoAbi {
    uint32_t xres;
    uint32_t yres;
    uint32_t xres_virtual;
    uint32_t yres_virtual;
    uint32_t xoffset;
    uint32_t yoffset;
    uint32_t bits_per_pixel;
    uint32_t grayscale;
    struct FbBitfieldAbi red;
    struct FbBitfieldAbi green;
    struct FbBitfieldAbi blue;
    struct FbBitfieldAbi transp;
    uint32_t nonstd;
    uint32_t activate;
    uint32_t height;
    uint32_t width;
    uint32_t accel_flags;
    uint32_t pixclock;
    uint32_t left_margin;
    uint32_t right_margin;
    uint32_t upper_margin;
    uint32_t lower_margin;
    uint32_t hsync_len;
    uint32_t vsync_len;
    uint32_t sync;
    uint32_t vmode;
    uint32_t rotate;
    uint32_t colorspace;
    uint32_t reserved[4];
};

_Static_assert(sizeof(struct FbVarScreeninfoAbi) == 160, "fb_var_screeninfo ABI size");
_Static_assert(offsetof(struct FbVarScreeninfoAbi, rotate) == 136, "fb_var_screeninfo rotate offset");

struct EventEntry {
    int index;
    dev_t fs_dev;
    ino_t inode;
    dev_t rdev;
    char name[NAME_BYTES];
};

struct EventSnapshot {
    size_t count;
    struct EventEntry entries[MAX_EVENTS];
};

struct SensorHandle {
    int fd;
    int has_sensor;
    int used_fast_path;
    dev_t fs_dev;
    ino_t inode;
    dev_t rdev;
    struct EventSnapshot snapshot;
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

static int query_lipc_bounded(const struct LipcApi *api, Connection *connection,
                              const char *service, const char *property,
                              char *out, size_t max_len) {
    char *value = NULL;
    int status = api->get(connection, service, property, &value);
    size_t length = value ? strnlen(value, max_len + 1) : 0;
    int ok = (status == 0 && value != NULL && length > 0 && length <= max_len);
    if (ok) {
        memcpy(out, value, length);
        out[length] = '\0';
    }
    if (value) api->free_value(value);
    return ok ? 0 : -1;
}

static int query_lipc(const struct LipcApi *api, Connection *connection,
                      const char *service, const char *property,
                      char out[MAX_LIPC_REPLY + 1]) {
    return query_lipc_bounded(api, connection, service, property, out, MAX_LIPC_REPLY);
}

static int read_bounded_file(const char *path, char *buffer, size_t max_bytes, size_t *out_len) {
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return -1;
    size_t total = 0;
    while (total <= max_bytes) {
        ssize_t count = read(fd, buffer + total, max_bytes + 1 - total);
        if (count < 0 && errno == EINTR) continue;
        if (count < 0) {
            close(fd);
            return -1;
        }
        if (count == 0) break;
        total += (size_t)count;
    }
    close(fd);
    if (total > max_bytes) return -1;
    *out_len = total;
    return 0;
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

static int parse_device_number(const char *buf, size_t len, uint64_t *maj, uint64_t *min) {
    while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r' || buf[len - 1] == ' ' || buf[len - 1] == '\t')) {
        --len;
    }
    size_t offset = 0;
    while (offset < len && (buf[offset] == ' ' || buf[offset] == '\t')) {
        ++offset;
    }
    const char *s = buf + offset;
    len -= offset;
    const char *colon = memchr(s, ':', len);
    if (!colon) return -1;
    size_t left = (size_t)(colon - s);
    size_t right = len - left - 1;
    if (memchr(colon + 1, ':', right) != NULL) return -1;
    return (parse_u64_strict(s, left, maj) == 0 && parse_u64_strict(colon + 1, right, min) == 0) ? 0 : -1;
}

static int eq_ascii_ci(const char *a, size_t len, const char *b) {
    size_t blen = strlen(b);
    if (len != blen) return 0;
    for (size_t i = 0; i < len; ++i) {
        if (tolower((unsigned char)a[i]) != tolower((unsigned char)b[i])) return 0;
    }
    return 1;
}

static int trusted_name(const char *name) {
    size_t len = strnlen(name, NAME_BYTES);
    if (eq_ascii_ci(name, len, "bma4xy_feature")) return 1;
    size_t i = 0;
    while (i < len) {
        while (i < len && !isalnum((unsigned char)name[i])) ++i;
        size_t start = i;
        while (i < len && isalnum((unsigned char)name[i])) ++i;
        if (i > start && eq_ascii_ci(name + start, i - start, "kx132")) return 1;
    }
    return 0;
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

static int is_valid_node_stat(const struct stat *st) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    if (getenv("WEREAD_TEST_EVDEV_MOCK")) {
        return S_ISREG(st->st_mode);
    }
#endif
    return S_ISCHR(st->st_mode);
}

static int node_rdev_matches(const struct stat *st, uint64_t maj, uint64_t min) {
#ifdef WEREAD_QUERY_TEST_FIXTURE
    if (getenv("WEREAD_TEST_EVDEV_MOCK")) {
        return (maj == 13U && min >= 64U && min <= 95U);
    }
#endif
    return ((uint64_t)major(st->st_rdev) == maj && (uint64_t)minor(st->st_rdev) == min);
}

static int capture_snapshot(struct EventSnapshot *snap) {
    memset(snap, 0, sizeof(*snap));
    const char *dev_root = dev_input_root();
    const char *sys_root = sysfs_input_root();
    for (int index = 0; index < MAX_EVENTS; ++index) {
        char dev_path[256];
        if (snprintf(dev_path, sizeof(dev_path), "%s/event%d", dev_root, index) >= (int)sizeof(dev_path)) {
            return -1;
        }
        struct stat st;
        if (lstat(dev_path, &st) != 0) {
            if (errno == ENOENT) continue;
            return -1;
        }
        if (!is_valid_node_stat(&st)) return -1;

        char sys_dev[256], sys_name[256];
        if (snprintf(sys_dev, sizeof(sys_dev), "%s/event%d/dev", sys_root, index) >= (int)sizeof(sys_dev) ||
            snprintf(sys_name, sizeof(sys_name), "%s/event%d/device/name", sys_root, index) >= (int)sizeof(sys_name)) {
            return -1;
        }
        char raw_dev[65];
        size_t raw_dev_len = 0;
        if (read_bounded_file(sys_dev, raw_dev, 64, &raw_dev_len) != 0) return -1;
        uint64_t maj = 0, min = 0;
        if (parse_device_number(raw_dev, raw_dev_len, &maj, &min) != 0) return -1;
        if (!node_rdev_matches(&st, maj, min)) return -1;

        char raw_name[NAME_BYTES + 1];
        size_t raw_name_len = 0;
        if (read_bounded_file(sys_name, raw_name, NAME_BYTES, &raw_name_len) != 0) return -1;
        if (raw_name_len > 0 && raw_name[raw_name_len - 1] == '\n') {
            --raw_name_len;
        }
        if (raw_name_len >= NAME_BYTES) return -1;
        for (size_t i = 0; i < raw_name_len; ++i) {
            if (raw_name[i] == '\0' || raw_name[i] == '\n' || raw_name[i] == '\r') return -1;
        }
        struct EventEntry *entry = &snap->entries[snap->count++];
        entry->index = index;
        entry->fs_dev = st.st_dev;
        entry->inode = st.st_ino;
        entry->rdev = st.st_rdev;
        memcpy(entry->name, raw_name, raw_name_len);
        entry->name[raw_name_len] = '\0';
    }
    return 0;
}

static int snapshots_equal(const struct EventSnapshot *a, const struct EventSnapshot *b) {
    if (a->count != b->count) return 0;
    for (size_t i = 0; i < a->count; ++i) {
        if (a->entries[i].index != b->entries[i].index ||
            a->entries[i].fs_dev != b->entries[i].fs_dev ||
            a->entries[i].inode != b->entries[i].inode ||
            a->entries[i].rdev != b->entries[i].rdev ||
            strcmp(a->entries[i].name, b->entries[i].name) != 0) {
            return 0;
        }
    }
    return 1;
}

static int has_bit(const unsigned long *words, size_t nwords, unsigned int bit) {
    unsigned int bits_per_word = (unsigned int)(sizeof(unsigned long) * CHAR_BIT);
    size_t word = bit / bits_per_word;
    if (word >= nwords) return 0;
    return (words[word] & (1UL << (bit % bits_per_word))) != 0;
}

static int pressure_only(const unsigned long *words, size_t nwords) {
    unsigned int bits_per_word = (unsigned int)(sizeof(unsigned long) * CHAR_BIT);
    size_t target_word = PRESSURE_AXIS / bits_per_word;
    unsigned long target_mask = 1UL << (PRESSURE_AXIS % bits_per_word);
    if (target_word >= nwords) return 0;
    for (size_t i = 0; i < nwords; ++i) {
        unsigned long expected = (i == target_word) ? target_mask : 0UL;
        if (words[i] != expected) return 0;
    }
    return 1;
}

/* Returns 1 if fd is a trusted pressure-only sensor, 0 if not, -1 on I/O error. */
static int inspect_sensor_fd(int fd, char name_out[NAME_BYTES]) {
    struct stat st;
    if (fstat(fd, &st) != 0) return -1;
    if (!is_valid_node_stat(&st)) return 0;

#ifdef WEREAD_QUERY_TEST_FIXTURE
    if (getenv("WEREAD_TEST_EVDEV_MOCK")) {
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

    unsigned long ev_bits[1] = {0};
    if (ioctl(fd, EVDEV_READ_REQ(0x20U, sizeof(ev_bits)), ev_bits) < 0) return -1;
    if (!has_bit(ev_bits, 1, EVENT_ABSOLUTE) ||
        has_bit(ev_bits, 1, EVENT_KEY) ||
        has_bit(ev_bits, 1, EVENT_RELATIVE)) {
        return 0;
    }
    unsigned long abs_bits[(64U + (sizeof(unsigned long) * CHAR_BIT) - 1U) / (sizeof(unsigned long) * CHAR_BIT)];
    memset(abs_bits, 0, sizeof(abs_bits));
    if (ioctl(fd, EVDEV_READ_REQ(0x20U + EVENT_ABSOLUTE, sizeof(abs_bits)), abs_bits) < 0) return -1;
    if (!pressure_only(abs_bits, sizeof(abs_bits) / sizeof(abs_bits[0]))) return 0;

    memset(name_out, 0, NAME_BYTES);
    if (ioctl(fd, EVDEV_READ_REQ(0x06U, NAME_BYTES), name_out) < 0) return -1;
    name_out[NAME_BYTES - 1] = '\0';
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

    struct EventSnapshot snap;
    int snap_ok = (capture_snapshot(&snap) == 0);
    if (snap_ok) {
        int found_fd = -1;
        struct stat found_st;
        memset(&found_st, 0, sizeof(found_st));
        int current = 1;
        for (size_t i = 0; i < snap.count; ++i) {
            if (!trusted_name(snap.entries[i].name)) continue;
            int fd = open_event_node(snap.entries[i].index);
            if (fd < 0) {
                current = 0;
                break;
            }
            struct stat st;
            char name[NAME_BYTES];
            if (fstat(fd, &st) != 0 ||
                !is_valid_node_stat(&st) ||
                st.st_dev != snap.entries[i].fs_dev ||
                st.st_ino != snap.entries[i].inode ||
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
            struct EventSnapshot recheck;
            if (capture_snapshot(&recheck) == 0 && snapshots_equal(&snap, &recheck)) {
                handle->fd = found_fd;
                handle->has_sensor = 1;
                handle->used_fast_path = 1;
                handle->fs_dev = found_st.st_dev;
                handle->inode = found_st.st_ino;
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
    for (int index = 0; index < MAX_EVENTS; ++index) {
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
        handle->fs_dev = found_st.st_dev;
        handle->inode = found_st.st_ino;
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
            st.st_dev != handle->fs_dev ||
            st.st_ino != handle->inode ||
            st.st_rdev != handle->rdev) {
            return -1;
        }
        if (handle->used_fast_path) {
            struct EventSnapshot current;
            if (capture_snapshot(&current) != 0 || !snapshots_equal(&handle->snapshot, &current)) {
                return -1;
            }
            fixture_trace("reverify_fast_path_ok");
            return 0;
        }
        /* Fallback recheck without closing the already-verified descriptor. */
        int saw_pinned = 0;
        for (int index = 0; index < MAX_EVENTS; ++index) {
            char path[256];
            if (snprintf(path, sizeof(path), "%s/event%d", dev_input_root(), index) >= (int)sizeof(path)) {
                return -1;
            }
            struct stat node_st;
            if (lstat(path, &node_st) != 0) {
                if (errno == ENOENT) continue;
                return -1;
            }
            if (node_st.st_dev == handle->fs_dev &&
                node_st.st_ino == handle->inode &&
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
        struct EventSnapshot current;
        if (capture_snapshot(&current) != 0 || !snapshots_equal(&handle->snapshot, &current)) {
            return -1;
        }
        return 0;
    }
    for (int index = 0; index < MAX_EVENTS; ++index) {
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
    int fd = open("/dev/fb0", O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) return -1;
    struct FbVarScreeninfoAbi info;
    memset(&info, 0, sizeof(info));
    int rc = ioctl(fd, FBIOGET_VSCREENINFO_REQ, &info);
    close(fd);
    if (rc < 0 || info.rotate > 3U) return -1;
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

    struct dirent *entry;
    while ((entry = readdir(dir)) != NULL) {
        const char *name = entry->d_name;
        if (name[0] < '1' || name[0] > '9') continue;
        uint64_t pid_val = 0;
        if (parse_u64_strict(name, strlen(name), &pid_val) != 0 || pid_val > ULONG_MAX) {
            continue;
        }
        char path[256];
        if (snprintf(path, sizeof(path), "%s/%s/stat", root, name) >= (int)sizeof(path)) {
            continue;
        }
        char buf[4096];
        size_t len = 0;
        if (read_bounded_file(path, buf, sizeof(buf) - 1, &len) != 0 || len == 0) {
            continue;
        }
        buf[len] = '\0';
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

static int query_cover_sleep(const struct LipcApi *api, Connection *connection) {
    char reply[MAX_BLANKET_REPLY + 1];
    if (query_lipc_bounded(api, connection, "com.lab126.blanket", "load", reply, MAX_BLANKET_REPLY) != 0) {
        return 0;
    }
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

static const char *query_epdc_mode(const struct LipcApi *api, Connection *connection) {
    char reply[MAX_LIPC_REPLY + 1];
    if (query_lipc(api, connection, "com.lab126.winmgr", "epdcMode", reply) != 0) {
        return "unavailable";
    }
    if (strcmp(reply, "Y8") == 0) return "Y8";
    if (strcmp(reply, "Y8INV") == 0) return "Y8INV";
    return "unknown";
}

static int calibrate_portrait_with_connection(const struct LipcApi *api,
                                              Connection *connection,
                                              int is_scribe,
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
    if (query_lipc(api, connection, "com.lab126.powerd", "state", reply) != 0 ||
        strcmp(reply, "active") != 0) {
        goto cleanup;
    }

    /* 2. First sensor identity & framebuffer rotation sample (keep sensor fd open). */
    if (acquire_sensor(&sensor) != 0 || probe_framebuffer_rotation(&rot_before) != 0) {
        goto cleanup;
    }

    /* 3. First native direction read when a trusted sensor exists. */
    if (sensor.has_sensor) {
        if (query_lipc(api, connection, "com.lab126.winmgr", "accelerometer", reply) != 0) {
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
        if (query_lipc(api, connection, "com.lab126.winmgr", "accelerometer", reply) != 0) {
            goto cleanup;
        }
        second_dir = map_direction(reply, is_scribe);
        if (!second_dir || strcmp(second_dir, first_dir) != 0) goto cleanup;
    }

    /* 6. Require active power after sampling. */
    if (query_lipc(api, connection, "com.lab126.powerd", "state", reply) != 0 ||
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

static int run_startup_snapshot(const struct LipcApi *api, Connection *connection,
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
    if (with_cover_sleep) {
        cover_sleep = query_cover_sleep(api, connection) ? "1" : "0";
    }

    const char *epdc = "skipped";
    char portrait[16];
    strcpy(portrait, "skipped");
    if (with_native_theme && strcmp(wm_state, "running") == 0) {
        epdc = query_epdc_mode(api, connection);
        if (calibrate_portrait_with_connection(api, connection, is_scribe, portrait) != 0) {
            strcpy(portrait, "unavailable");
        }
    }

    char output[512];
    int n = snprintf(output, sizeof(output),
                     "wm_state=%s\nwm_pids=%s\ncover_sleep=%s\nepdc=%s\nportrait=%s\n",
                     wm_state, pids_buf, cover_sleep, epdc, portrait);
    if (n <= 0 || (size_t)n >= sizeof(output)) return 74;
    return write_all(output, (size_t)n) == 0 ? 0 : 74;
}

int main(int argc, char **argv) {
    int mode_calibrate = 0;
    int mode_snapshot = 0;
    int with_cover_sleep = 0;
    int with_native_theme = 0;
    int is_scribe = 0;

    if (argc == 4 &&
        strcmp(argv[1], "--calibrate-portrait") == 0 &&
        strcmp(argv[2], "--device") == 0 &&
        parse_device_profile(argv[3], &is_scribe) == 0) {
        mode_calibrate = 1;
    } else if (argc >= 4 && argc <= 6 &&
               strcmp(argv[1], "--startup-snapshot") == 0 &&
               strcmp(argv[2], "--device") == 0 &&
               parse_device_profile(argv[3], &is_scribe) == 0) {
        mode_snapshot = 1;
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

    struct LipcApi api = {0};
    void *library = load_lipc(&api);
    if (!library) return 69;
    Connection *connection = api.open();
    if (!connection) {
        dlclose(library);
        return 69;
    }

    int exit_code = 1;
    if (mode_calibrate) {
        char portrait[16];
        if (calibrate_portrait_with_connection(&api, connection, is_scribe, portrait) == 0) {
            char output[20];
            int n = snprintf(output, sizeof(output), "%s\n", portrait);
            if (n > 0 && (size_t)n < sizeof(output) && write_all(output, (size_t)n) == 0) {
                exit_code = 0;
            } else {
                exit_code = 74;
            }
        }
    } else if (mode_snapshot) {
        exit_code = run_startup_snapshot(&api, connection, is_scribe, with_cover_sleep, with_native_theme);
    }

    api.close(connection);
    dlclose(library);
    return exit_code;
}
