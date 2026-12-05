/* Static ARMv7 musl startup accelerator for WeRead on Kindle.
 *
 * 1. Mirrors the application executable from FUSE-mounted `/mnt/us` into fast
 *    native ext3 storage (`/var/local/weread-app-cache`) with a zero-read
 *    `size:mtime_sec:mtime_nsec` stamp fast path.
 * 2. Performs concurrent `IOPRIO_CLASS_RT/0` sequential 512 KiB `pread(2)`
 *    readahead of learned `hot-pages.v1` extents (dynamically coalescing gaps
 *    <= 32 KiB in memory, capped at 12 MiB) alongside SQLite/glyph-cache files.
 * 3. `execve(2)`s the mirrored executable in the same PID while preserving
 *    `argv[0]` so `launch.sh` process-identity checks remain unchanged.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

#define DEFAULT_CACHE_DIR "/var/local/weread-app-cache"
#define HOT_PAGES_MAGIC "WRHP"
#define HOT_PAGES_VERSION 1U
#define HOT_PAGES_HEADER_BYTES 40U
#define HOT_PAGES_MAX_EXTENTS 8192U
#define HOT_PAGES_MAX_FILE_BYTES (HOT_PAGES_HEADER_BYTES + HOT_PAGES_MAX_EXTENTS * 8U)
#define HOT_PAGES_GAP_MERGE_BYTES (32U * 1024U)
#define HOT_PAGES_MAX_READ_BYTES (12U * 1024U * 1024U)
#define READAHEAD_CHUNK_BYTES (512U * 1024U)
#define DB_MAIN_MAX_BYTES (4U * 1024U * 1024U)
#define DB_COVER_INDEX_MAX_BYTES (1U * 1024U * 1024U)
#define GLYPH_CACHE_MAX_BYTES (2U * 1024U * 1024U)

#define IOPRIO_WHO_PROCESS 1
#define IOPRIO_CLASS_NONE 0
#define IOPRIO_CLASS_RT 1
#define IOPRIO_PRIO_VALUE(cls, data) (((cls) << 13) | (data))

struct Extent {
    uint32_t offset;
    uint32_t length;
};

struct DbPreloadArgs {
    const char *data_dir;
};

static const char *g_trace_path = NULL;
static pthread_mutex_t g_trace_lock = PTHREAD_MUTEX_INITIALIZER;

static void trace_event(const char *line) {
    if (!g_trace_path || !*g_trace_path) return;
    pthread_mutex_lock(&g_trace_lock);
    int fd = open(g_trace_path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (fd >= 0) {
        size_t len = strlen(line);
        ssize_t r1 = write(fd, line, len);
        ssize_t r2 = write(fd, "\n", 1);
        (void)r1;
        (void)r2;
        close(fd);
    }
    pthread_mutex_unlock(&g_trace_lock);
}

static uint32_t read_le32(const unsigned char *p) {
    return (uint32_t)p[0] |
           ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

static uint64_t read_le64(const unsigned char *p) {
    return (uint64_t)read_le32(p) | ((uint64_t)read_le32(p + 4) << 32);
}

static void set_ioprio_rt(void) {
#ifdef SYS_ioprio_set
    (void)syscall(SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0,
                  IOPRIO_PRIO_VALUE(IOPRIO_CLASS_RT, 0));
#endif
}

static void reset_ioprio(void) {
#ifdef SYS_ioprio_set
    (void)syscall(SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0,
                  IOPRIO_PRIO_VALUE(IOPRIO_CLASS_NONE, 0));
#endif
}

static int write_all_fd(int fd, const unsigned char *buf, size_t len) {
    while (len > 0) {
        ssize_t n = write(fd, buf, len);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        buf += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static void pread_range(int fd, uint64_t offset, uint64_t length,
                        unsigned char *buf, size_t buf_cap) {
    uint64_t remaining = length;
    uint64_t pos = offset;
    while (remaining > 0) {
        size_t chunk = remaining > (uint64_t)buf_cap ? buf_cap : (size_t)remaining;
        ssize_t n = pread(fd, buf, chunk, (off_t)pos);
        if (n < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break;
        pos += (uint64_t)n;
        remaining -= (uint64_t)n;
    }
}

static void preload_file_prefix(const char *path, uint64_t max_bytes,
                                unsigned char *buf, size_t buf_cap,
                                const char *trace_label) {
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return;
    struct stat st;
    if (fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0) {
        uint64_t to_read = (uint64_t)st.st_size;
        if (to_read > max_bytes) to_read = max_bytes;
        pread_range(fd, 0, to_read, buf, buf_cap);
        if (g_trace_path && trace_label) {
            char msg[128];
            snprintf(msg, sizeof(msg), "db_preload:%s:%llu",
                     trace_label, (unsigned long long)to_read);
            trace_event(msg);
        }
    }
    close(fd);
}

static void *db_preload_worker(void *arg) {
    const struct DbPreloadArgs *args = (const struct DbPreloadArgs *)arg;
    if (!args || !args->data_dir || !*args->data_dir) return NULL;
    set_ioprio_rt();
    unsigned char *buf = malloc(READAHEAD_CHUNK_BYTES);
    if (!buf) return NULL;

    char path[PATH_MAX];
    if (snprintf(path, sizeof(path), "%s/library.sqlite", args->data_dir) < (int)sizeof(path)) {
        preload_file_prefix(path, DB_MAIN_MAX_BYTES, buf, READAHEAD_CHUNK_BYTES, "library.sqlite");
    }
    if (snprintf(path, sizeof(path), "%s/covers/cache-index.sqlite3", args->data_dir) < (int)sizeof(path)) {
        preload_file_prefix(path, DB_COVER_INDEX_MAX_BYTES, buf, READAHEAD_CHUNK_BYTES, "cache-index.sqlite3");
    }
    if (snprintf(path, sizeof(path), "%s/glyph-cache.bin", args->data_dir) < (int)sizeof(path)) {
        preload_file_prefix(path, GLYPH_CACHE_MAX_BYTES, buf, READAHEAD_CHUNK_BYTES, "glyph-cache.bin");
    }
    free(buf);
    return NULL;
}

static void preload_hot_pages(const char *exec_path, const char *data_dir) {
    if (!exec_path || !data_dir || !*data_dir) return;

    struct stat exe_st;
    if (stat(exec_path, &exe_st) != 0 || !S_ISREG(exe_st.st_mode) || exe_st.st_size <= 0) {
        return;
    }

    char hp_path[PATH_MAX];
    if (snprintf(hp_path, sizeof(hp_path), "%s/hot-pages.v1", data_dir) >= (int)sizeof(hp_path)) {
        return;
    }

    int hp_fd = open(hp_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (hp_fd < 0) return;

    struct stat hp_st;
    if (fstat(hp_fd, &hp_st) != 0 || !S_ISREG(hp_st.st_mode) ||
        hp_st.st_size < (off_t)HOT_PAGES_HEADER_BYTES ||
        (uint64_t)hp_st.st_size > (uint64_t)HOT_PAGES_MAX_FILE_BYTES) {
        close(hp_fd);
        return;
    }

    size_t raw_len = (size_t)hp_st.st_size;
    unsigned char *raw = malloc(raw_len);
    if (!raw) {
        close(hp_fd);
        return;
    }

    size_t got = 0;
    while (got < raw_len) {
        ssize_t n = read(hp_fd, raw + got, raw_len - got);
        if (n < 0) {
            if (errno == EINTR) continue;
            free(raw);
            close(hp_fd);
            return;
        }
        if (n == 0) break;
        got += (size_t)n;
    }
    close(hp_fd);
    if (got != raw_len) {
        free(raw);
        return;
    }

    if (memcmp(raw, HOT_PAGES_MAGIC, 4) != 0 ||
        read_le32(raw + 4) != HOT_PAGES_VERSION) {
        free(raw);
        return;
    }

    uint64_t hp_size = read_le64(raw + 8);
    int64_t hp_sec = (int64_t)read_le64(raw + 16);
    int64_t hp_nsec = (int64_t)read_le64(raw + 24);
    uint32_t count = read_le32(raw + 32);

    if (hp_size != (uint64_t)exe_st.st_size ||
        hp_sec != (int64_t)exe_st.st_mtim.tv_sec ||
        hp_nsec != (int64_t)exe_st.st_mtim.tv_nsec ||
        count == 0 || count > HOT_PAGES_MAX_EXTENTS ||
        raw_len != (size_t)HOT_PAGES_HEADER_BYTES + (size_t)count * 8U) {
        trace_event("hot_pages:stale");
        free(raw);
        return;
    }

    struct Extent *merged = malloc((size_t)count * sizeof(struct Extent));
    unsigned char *io_buf = malloc(READAHEAD_CHUNK_BYTES);
    if (!merged || !io_buf) {
        free(merged);
        free(io_buf);
        free(raw);
        return;
    }

    /* Dynamically coalesce adjacent extents separated by <= 32 KiB gaps in memory
     * without inflating the on-disk hot-pages.v1 file, bounded by 12 MiB total. */
    size_t merged_count = 0;
    uint64_t total_read = 0;
    for (uint32_t i = 0; i < count; ++i) {
        const unsigned char *rec = raw + HOT_PAGES_HEADER_BYTES + (size_t)i * 8U;
        uint32_t off = read_le32(rec);
        uint32_t len = read_le32(rec + 4);
        if (len == 0 || (uint64_t)off >= (uint64_t)exe_st.st_size) continue;
        if ((uint64_t)off + (uint64_t)len > (uint64_t)exe_st.st_size) {
            len = (uint32_t)((uint64_t)exe_st.st_size - (uint64_t)off);
        }
        if (merged_count > 0) {
            struct Extent *prev = &merged[merged_count - 1];
            uint64_t prev_end = (uint64_t)prev->offset + (uint64_t)prev->length;
            if ((uint64_t)off <= prev_end) {
                uint64_t new_end = (uint64_t)off + (uint64_t)len;
                if (new_end > prev_end) {
                    uint64_t delta = new_end - prev_end;
                    if (total_read + delta > HOT_PAGES_MAX_READ_BYTES) {
                        delta = HOT_PAGES_MAX_READ_BYTES - total_read;
                    }
                    prev->length += (uint32_t)delta;
                    total_read += delta;
                }
                if (total_read >= HOT_PAGES_MAX_READ_BYTES) break;
                continue;
            }
            uint64_t gap = (uint64_t)off - prev_end;
            if (gap <= HOT_PAGES_GAP_MERGE_BYTES) {
                uint64_t extra = gap + (uint64_t)len;
                if (total_read + extra <= HOT_PAGES_MAX_READ_BYTES) {
                    prev->length += (uint32_t)extra;
                    total_read += extra;
                    continue;
                }
            }
        }
        if (total_read >= HOT_PAGES_MAX_READ_BYTES) break;
        if (total_read + (uint64_t)len > HOT_PAGES_MAX_READ_BYTES) {
            len = (uint32_t)(HOT_PAGES_MAX_READ_BYTES - total_read);
        }
        if (len == 0) break;
        merged[merged_count].offset = off;
        merged[merged_count].length = len;
        merged_count++;
        total_read += (uint64_t)len;
    }

    int exe_fd = open(exec_path, O_RDONLY | O_CLOEXEC);
    if (exe_fd >= 0) {
        for (size_t i = 0; i < merged_count; ++i) {
            pread_range(exe_fd, merged[i].offset, merged[i].length,
                        io_buf, READAHEAD_CHUNK_BYTES);
        }
        close(exe_fd);
        if (g_trace_path) {
            char msg[128];
            snprintf(msg, sizeof(msg), "hot_pages:loaded:%zu:%llu",
                     merged_count, (unsigned long long)total_read);
            trace_event(msg);
        }
    }

    free(merged);
    free(io_buf);
    free(raw);
}

static int mirror_executable(const char *src_path, const char *cache_dir,
                             char *out_path, size_t out_cap) {
    struct stat src_st;
    if (stat(src_path, &src_st) != 0 || !S_ISREG(src_st.st_mode) || src_st.st_size <= 0) {
        return -1;
    }
    if (mkdir(cache_dir, 0700) != 0 && errno != EEXIST) {
        return -1;
    }
    struct stat dir_st;
    if (lstat(cache_dir, &dir_st) != 0 || !S_ISDIR(dir_st.st_mode)) {
        return -1;
    }

    char dst_path[PATH_MAX];
    char stamp_path[PATH_MAX];
    if (snprintf(dst_path, sizeof(dst_path), "%s/weread", cache_dir) >= (int)sizeof(dst_path) ||
        snprintf(stamp_path, sizeof(stamp_path), "%s/weread.stamp", cache_dir) >= (int)sizeof(stamp_path)) {
        return -1;
    }

    char expected_stamp[96];
    int stamp_len = snprintf(expected_stamp, sizeof(expected_stamp), "%llu:%lld:%lld\n",
                             (unsigned long long)src_st.st_size,
                             (long long)src_st.st_mtim.tv_sec,
                             (long long)src_st.st_mtim.tv_nsec);
    if (stamp_len <= 0 || stamp_len >= (int)sizeof(expected_stamp)) {
        return -1;
    }

    /* Fast zero-read freshness check: compare stamp + cached executable stat. */
    int sfd = open(stamp_path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (sfd >= 0) {
        char existing[96];
        ssize_t n = read(sfd, existing, sizeof(existing) - 1);
        close(sfd);
        if (n == stamp_len) {
            existing[n] = '\0';
            struct stat dst_st;
            if (memcmp(existing, expected_stamp, (size_t)stamp_len) == 0 &&
                lstat(dst_path, &dst_st) == 0 &&
                S_ISREG(dst_st.st_mode) &&
                dst_st.st_size == src_st.st_size &&
                (dst_st.st_mode & 0111) != 0) {
                if (snprintf(out_path, out_cap, "%s", dst_path) < (int)out_cap) {
                    trace_event("mirror:hit");
                    return 0;
                }
            }
        }
    }

    char tmp_path[PATH_MAX];
    char stamp_tmp[PATH_MAX];
    pid_t pid = getpid();
    if (snprintf(tmp_path, sizeof(tmp_path), "%s/weread.tmp.%ld", cache_dir, (long)pid) >= (int)sizeof(tmp_path) ||
        snprintf(stamp_tmp, sizeof(stamp_tmp), "%s/weread.stamp.tmp.%ld", cache_dir, (long)pid) >= (int)sizeof(stamp_tmp)) {
        return -1;
    }

    int in_fd = open(src_path, O_RDONLY | O_CLOEXEC);
    if (in_fd < 0) return -1;
    int out_fd = open(tmp_path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, 0700);
    if (out_fd < 0) {
        close(in_fd);
        return -1;
    }

    unsigned char *buf = malloc(READAHEAD_CHUNK_BYTES);
    if (!buf) {
        close(in_fd);
        close(out_fd);
        unlink(tmp_path);
        return -1;
    }

    int copy_ok = 1;
    for (;;) {
        ssize_t n = read(in_fd, buf, READAHEAD_CHUNK_BYTES);
        if (n < 0) {
            if (errno == EINTR) continue;
            copy_ok = 0;
            break;
        }
        if (n == 0) break;
        if (write_all_fd(out_fd, buf, (size_t)n) != 0) {
            copy_ok = 0;
            break;
        }
    }
    free(buf);
    close(in_fd);

    if (!copy_ok || fchmod(out_fd, 0755) != 0 || fsync(out_fd) != 0) {
        close(out_fd);
        unlink(tmp_path);
        return -1;
    }

    /* Align cached executable mtime with source binary so hot-pages.v1 stays coherent. */
    struct timespec times[2];
    times[0] = src_st.st_atim;
    times[1] = src_st.st_mtim;
    (void)futimens(out_fd, times);
    close(out_fd);

    if (rename(tmp_path, dst_path) != 0) {
        unlink(tmp_path);
        return -1;
    }

    int stmp_fd = open(stamp_tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (stmp_fd >= 0) {
        if (write_all_fd(stmp_fd, (const unsigned char *)expected_stamp, (size_t)stamp_len) == 0) {
            (void)fsync(stmp_fd);
            close(stmp_fd);
            (void)rename(stamp_tmp, stamp_path);
        } else {
            close(stmp_fd);
            unlink(stamp_tmp);
        }
    }

    if (snprintf(out_path, out_cap, "%s", dst_path) >= (int)out_cap) {
        return -1;
    }
    trace_event("mirror:copied");
    return 0;
}

int main(int argc, char **argv) {
    const char *cache_dir = getenv("WEREAD_CACHE_DIR");
    if (!cache_dir || !*cache_dir) cache_dir = DEFAULT_CACHE_DIR;
    const char *data_dir = NULL;
    g_trace_path = getenv("WEREAD_LAUNCHER_TRACE");

    int target_index = -1;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--") == 0) {
            target_index = i + 1;
            break;
        }
        if (strcmp(argv[i], "--cache-dir") == 0 && i + 1 < argc) {
            cache_dir = argv[++i];
        } else if (strcmp(argv[i], "--data-dir") == 0 && i + 1 < argc) {
            data_dir = argv[++i];
        } else {
            fprintf(stderr, "weread-launcher: unsupported argument: %s\n", argv[i]);
            return 64;
        }
    }

    if (target_index < 0 || target_index >= argc) {
        fprintf(stderr, "weread-launcher: missing target executable after --\n");
        return 64;
    }

    const char *target_exe = argv[target_index];
    char mirrored_path[PATH_MAX];
    const char *exec_path = target_exe;

    if (mirror_executable(target_exe, cache_dir, mirrored_path, sizeof(mirrored_path)) == 0) {
        exec_path = mirrored_path;
    } else {
        trace_event("mirror:fallback");
    }

    const char *disable_ra = getenv("WEREAD_DISABLE_READAHEAD");
    if (!disable_ra || strcmp(disable_ra, "1") != 0) {
        set_ioprio_rt();
        pthread_t db_thread;
        int db_started = 0;
        struct DbPreloadArgs db_args = { data_dir };
        if (data_dir && *data_dir) {
            db_started = (pthread_create(&db_thread, NULL, db_preload_worker, &db_args) == 0);
        }
        preload_hot_pages(exec_path, data_dir);
        if (db_started) {
            (void)pthread_join(db_thread, NULL);
        }
        reset_ioprio();
    }

    /* Preserve argv[0] as the original target path so launch.sh identity checks stay valid. */
    execve(exec_path, &argv[target_index], environ);
    int saved_errno = errno;
    if (exec_path != target_exe) {
        trace_event("exec:fallback");
        execve(target_exe, &argv[target_index], environ);
        saved_errno = errno;
    }
    fprintf(stderr, "weread-launcher: execve(%s) failed: %s\n", exec_path, strerror(saved_errno));
    return 127;
}
