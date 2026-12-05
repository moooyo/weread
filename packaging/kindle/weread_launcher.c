/* Static ARMv7 musl startup accelerator for WeRead on Kindle.
 *
 * Delegates FAT32-tolerant ext3 mirroring, `KHOT0001` hot-pages decoding,
 * 32 KiB read-time coalescing, `IOPRIO_CLASS_RT/0` 512 KiB `pread(2)` bursts,
 * and auxiliary SQLite/glyph-cache preloading to `third_party/kindle-dev-kit`.
 */
#define _GNU_SOURCE
#include "kindle_hot_pages.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern char **environ;

#define DEFAULT_CACHE_DIR "/var/local/weread-app-cache"
#define MIRROR_MIN_FREE_BYTES (16ULL * 1024ULL * 1024ULL)
#define DB_MAIN_MAX_BYTES (4ULL * 1024ULL * 1024ULL)
#define DB_COVER_INDEX_MAX_BYTES (1ULL * 1024ULL * 1024ULL)
#define GLYPH_CACHE_MAX_BYTES (2ULL * 1024ULL * 1024ULL)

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

static void preload_data_file(const char *data_dir, const char *rel_path,
                              uint64_t max_bytes, const char *trace_label) {
    char path[PATH_MAX];
    if (snprintf(path, sizeof(path), "%s/%s", data_dir, rel_path) >= (int)sizeof(path)) {
        return;
    }
    uint64_t bytes = kindle_hp_prefetch_prefix(
        path, max_bytes, KINDLE_HP_DEFAULT_CHUNK_BYTES, false);
    if (bytes > 0 && g_trace_path && trace_label) {
        char msg[128];
        snprintf(msg, sizeof(msg), "db_preload:%s:%llu",
                 trace_label, (unsigned long long)bytes);
        trace_event(msg);
    }
}

static void *db_preload_worker(void *arg) {
    const struct DbPreloadArgs *args = (const struct DbPreloadArgs *)arg;
    if (!args || !args->data_dir || !*args->data_dir) return NULL;
    kindle_hp_set_ioprio(KINDLE_HP_IOPRIO_RT0);
    preload_data_file(args->data_dir, "library.sqlite",
                      DB_MAIN_MAX_BYTES, "library.sqlite");
    preload_data_file(args->data_dir, "covers/cache-index.sqlite3",
                      DB_COVER_INDEX_MAX_BYTES, "cache-index.sqlite3");
    preload_data_file(args->data_dir, "glyph-cache.bin",
                      GLYPH_CACHE_MAX_BYTES, "glyph-cache.bin");
    return NULL;
}

static void preload_hot_pages(const char *exec_path, const char *data_dir) {
    if (!exec_path || !data_dir || !*data_dir) return;

    struct kindle_hp_stamp exe_stamp;
    if (!kindle_hp_stat_file(exec_path, &exe_stamp) || exe_stamp.size == 0) {
        return;
    }

    char hp_path[PATH_MAX];
    if (snprintf(hp_path, sizeof(hp_path), "%s/hot-pages.v1", data_dir) >= (int)sizeof(hp_path)) {
        return;
    }
    struct stat hp_st;
    if (stat(hp_path, &hp_st) != 0 || !S_ISREG(hp_st.st_mode)) {
        return;
    }

    struct kindle_hp_run *runs = malloc(KINDLE_HP_MAX_RUNS * sizeof(*runs));
    if (!runs) return;

    struct kindle_hp_header header;
    size_t run_count = 0;
    if (!kindle_hp_load_file(hp_path, &exe_stamp, true, &header,
                             runs, KINDLE_HP_MAX_RUNS, &run_count)) {
        trace_event("hot_pages:stale");
        free(runs);
        return;
    }

    size_t merged = kindle_hp_coalesce_runs(
        runs, run_count, KINDLE_HP_DEFAULT_COALESCE_GAP, KINDLE_HP_DEFAULT_MAX_BYTES);
    if (merged > 0) {
        uint64_t total_read = kindle_hp_pread_runs(
            exec_path, runs, merged, KINDLE_HP_DEFAULT_CHUNK_BYTES);
        if (g_trace_path) {
            char msg[128];
            snprintf(msg, sizeof(msg), "hot_pages:loaded:%zu:%llu",
                     merged, (unsigned long long)total_read);
            trace_event(msg);
        }
    }
    free(runs);
}

static int mirror_executable(const char *src_path, const char *cache_dir,
                             char *out_path, size_t out_cap) {
    if (!kindle_hp_is_fuse_executable(src_path)) {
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
    if (snprintf(dst_path, sizeof(dst_path), "%s/weread", cache_dir) >= (int)sizeof(dst_path)) {
        return -1;
    }

    bool copied = false;
    if (!kindle_hp_mirror_file(src_path, dst_path, 0755,
                               MIRROR_MIN_FREE_BYTES, true, &copied)) {
        return -1;
    }
    if (!kindle_hp_is_fuse_executable(dst_path)) {
        return -1;
    }
    if (snprintf(out_path, out_cap, "%s", dst_path) >= (int)out_cap) {
        return -1;
    }
    trace_event(copied ? "mirror:copied" : "mirror:hit");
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
        kindle_hp_set_ioprio(KINDLE_HP_IOPRIO_RT0);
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
        kindle_hp_set_ioprio(KINDLE_HP_IOPRIO_NONE);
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
