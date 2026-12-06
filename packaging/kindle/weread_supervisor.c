/* Stage 3 native C11 Kindle supervisor for WeRead.
 *
 * Replaces `launch.sh` cold-start shell overhead, `weread-native-query` startup
 * subprocess, and steady-state supervision using shared `kindle-dev-kit` static
 * C primitives (`c/launcher`, `c/dbus_lipc`, `c/hot_pages`, `c/native_query`)
 * while preserving WeRead's `/tmp/weread-launcher.lock`, process-ancestry
 * (`master -> runner -> weread`), display-ready handshake, frame-guard,
 * managed/cover/cold sleep, and native settings handoff contracts byte-for-byte.
 */
#define _GNU_SOURCE

#include "weread_supervisor.h"
#include "kindle_dbus.h"
#include "kindle_hot_pages.h"
#include "kindle_launcher.h"
#include "kindle_startup_snapshot.h"

#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

#define DEFAULT_WEREAD_HOME "/mnt/us/weread"
#define DEFAULT_CACHE_DIR "/var/local/weread-app-cache"
#define DEFAULT_LOCK_DIR "/tmp/weread-launcher.lock"
#define DEFAULT_PRETTYVERSION "/etc/prettyversion.txt"
#define DEFAULT_FB_PATH "/dev/fb0"
#define DEFAULT_DOCUMENT_PATH "/mnt/us/documents/weread.sh"
#define DEFAULT_CATALOG_ROOT "/var/local/kindle-catalog-entry"

#define LAUNCHER_LOG_LIMIT 65536ULL
#define MAX_CMD_OUTPUT 4096U
#define DBUS_OP_TIMEOUT_MS 4000ULL
#define FRAME_GUARD_READY_TIMEOUT_MS 5000ULL
#define SNAPSHOT_TIMEOUT_MS 5000ULL
#define CMD_TIMEOUT_MS 4000ULL
#define MANAGED_SLEEP_TIMEOUT_MS 8000ULL
#define MANAGED_STOP_TIMEOUT_MS 1000ULL
#define MANAGED_WAKE_TIMEOUT_MS 5000ULL
#define APP_STOP_TIMEOUT_MS 5000ULL
#define WAKE_FAST_INTERVAL_MS 2000ULL
#define WAKE_SLOW_INTERVAL_MS 10000ULL
#define NATIVE_POLL_INTERVAL_MS 100ULL
#define NATIVE_MAX_BASELINE_WIDS 128U
#define MAX_WINDOW_OUTPUT 65536U

enum app_phase {
    PHASE_NONE = 0,
    PHASE_PREWARMING,
    PHASE_RUNNING,
    PHASE_STOPPING,
    PHASE_SUSPENDED,
    PHASE_SLEEPING,
    PHASE_NATIVE,
};

struct runner_started_msg {
    pid_t app_pid;
    uint64_t app_birth;
};

struct sup_state {
    char home[PATH_MAX];
    char app_dir[PATH_MAX];
    char data_dir[PATH_MAX];
    char cache_dir[PATH_MAX];
    char lock_dir[PATH_MAX];
    char profile[32];
    char firmware[64];
    char experimental_display[64];
    bool has_experimental_display;
    bool timing_enabled;

    char catalog_helper[PATH_MAX];
    char catalog_sha256[65];
    bool catalog_notify_pending;

    bool managed_logs_active;
    bool managed_logs_disabled;
    char log_path[PATH_MAX];

    bool lock_owned;
    bool cleanup_running;
    bool cleanup_failed;

    pid_t master_pid;
    uint64_t master_birth;
    char nonce[33];

    uint64_t app_generation;
    enum app_phase phase;
    int app_status;
    int app_resume_intent;
    int app_native_return_intent;
    char app_native_return_result[16];
    int sleep_resume_intent;
    int sleep_native_return_intent;
    char sleep_native_return_result[16];

    pid_t runner_pid;
    uint64_t runner_birth;
    int runner_info_fd;
    pid_t app_pid;
    uint64_t app_birth;

    int display_ready_fd;

    /* Frame guard state */
    pid_t fg_pid;
    uint64_t fg_birth;
    int fg_cmd_fd;
    int fg_life_fd;
    uint32_t fg_sequence;
    char fg_window[32];

    /* Display ownership */
    struct kindle_wm_list wm_list;
    bool statusbar_stopped;
    bool statusbar_restore_required;
    bool display_owned;

    /* Native theme / cover sleep */
    bool cover_sleep_supported;
    bool app_sleep_cover;
    char native_epdc[16];
    char native_portrait[16];

    /* Power / sleep / wake state */
    bool use_dbus;
    struct kindle_dbus_client dbus;
    pid_t lipc_pid;
    uint64_t lipc_birth;
    int lipc_fd;
    char lipc_buf[512];
    size_t lipc_len;

    uint64_t sleep_generation;
    uint64_t power_interrupt_epoch;
    uint64_t managed_sleep_cycle;
    bool wake_pending;
    int wake_probes_remaining;
    uint64_t wake_next_probe_ms;

    /* Native settings handoff state (PHASE_NATIVE) */
    char native_kind[16];
    char native_baseline_app[128];
    char native_baseline_view[128];
    char native_baseline_wids[NATIVE_MAX_BASELINE_WIDS][20];
    size_t native_baseline_wid_count;
    bool native_sleeping;
    bool native_seen;
    int native_open_checks;
    int native_quiet_checks;
    int native_query_errors;
    int native_nav_errors;
    int native_power_failures;
    uint64_t native_next_poll_ms;
    char native_return_pending[16];
};

static int g_sig_pipe[2] = { -1, -1 };
static volatile sig_atomic_t g_term_signal = 0;
static volatile sig_atomic_t g_library_signal = 0;
static volatile sig_atomic_t g_runner_stop = 0;

/* -------------------------------------------------------------------------- */
/* Test-fixture path hooks (compiled in ONLY for offline unit tests)          */
/* -------------------------------------------------------------------------- */

static const char *cfg_lock_dir(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_LOCK_DIR");
    if (v && *v) return v;
#endif
    return DEFAULT_LOCK_DIR;
}

static const char *cfg_prettyversion(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_PRETTYVERSION");
    if (v && *v) return v;
#endif
    return DEFAULT_PRETTYVERSION;
}

static const char *cfg_fb_path(bool *allow_regular) {
    *allow_regular = false;
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_FB_PATH");
    if (v && *v) {
        *allow_regular = true;
        return v;
    }
#endif
    return DEFAULT_FB_PATH;
}

static const char *cfg_document_path(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_DOCUMENT_PATH");
    if (v && *v) return v;
#endif
    return DEFAULT_DOCUMENT_PATH;
}

static const char *cfg_catalog_root(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_CATALOG_ROOT");
    if (v && *v) return v;
#endif
    return DEFAULT_CATALOG_ROOT;
}

static const char *cfg_dbus_socket(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_DBUS_SOCKET");
    if (v && *v) return v;
#endif
    return NULL;
}

static uint64_t cfg_wake_poll_ms(bool fast) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_WAKE_POLL_MS");
    if (v && *v) {
        uint64_t ms = 0;
        if (kindle_parse_u64_strict(v, strlen(v), &ms) && ms >= 10 && ms <= 30000) {
            return ms;
        }
    }
#endif
    return fast ? WAKE_FAST_INTERVAL_MS : WAKE_SLOW_INTERVAL_MS;
}

static bool cfg_force_external_snapshot(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_EXTERNAL_SNAPSHOT");
    return v && strcmp(v, "1") == 0;
#else
    return false;
#endif
}

static uint64_t cfg_native_poll_ms(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_NATIVE_POLL_MS");
    if (v && *v) {
        uint64_t ms = 0;
        if (kindle_parse_u64_strict(v, strlen(v), &ms) && ms >= 10 && ms <= 5000) {
            return ms;
        }
    }
#endif
    return NATIVE_POLL_INTERVAL_MS;
}

static int cfg_native_quiet_checks(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_NATIVE_QUIET_CHECKS");
    if (v && *v) {
        uint64_t n = 0;
        if (kindle_parse_u64_strict(v, strlen(v), &n) && n >= 1 && n <= 20) {
            return (int)n;
        }
    }
#endif
    return 5;
}

/* -------------------------------------------------------------------------- */
/* Signal handlers & logging                                                  */
/* -------------------------------------------------------------------------- */

static void main_sig_handler(int signo) {
    if (signo == SIGTERM || signo == SIGINT || signo == SIGHUP) {
        if (g_term_signal == 0) g_term_signal = signo;
    }
    int fd = g_sig_pipe[1];
    if (fd >= 0) {
        unsigned char b = (unsigned char)signo;
        ssize_t unused = write(fd, &b, 1);
        (void)unused;
    }
}

static void library_sig_handler(int signo) {
    if (g_library_signal == 0) g_library_signal = signo;
}

static void runner_sig_handler(int signo) {
    (void)signo;
    g_runner_stop = 1;
}

static void launcher_log(struct sup_state *st, const char *fmt, ...) {
    if (st && st->managed_logs_active) {
        if (st->managed_logs_disabled) return;
        struct stat stbuf;
        if (stat(st->log_path, &stbuf) != 0) {
            st->managed_logs_disabled = true;
            return;
        }
        if ((uint64_t)stbuf.st_size >= LAUNCHER_LOG_LIMIT) {
            if (truncate(st->log_path, 0) != 0) {
                st->managed_logs_disabled = true;
                return;
            }
        }
    }
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fflush(stderr);
}

static void launcher_mark(struct sup_state *st, const char *stage) {
    if (!st || !st->timing_enabled || !stage) return;
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return;
    launcher_log(st, "WEREAD_LAUNCHER_STAGE %lld.%09ld %s\n",
                 (long long)ts.tv_sec, ts.tv_nsec, stage);
}

static void set_nonblock_cloexec(int fd) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags >= 0) (void)fcntl(fd, F_SETFL, flags | O_NONBLOCK);
    int fdflags = fcntl(fd, F_GETFD, 0);
    if (fdflags >= 0) (void)fcntl(fd, F_SETFD, fdflags | FD_CLOEXEC);
}

static bool make_pipe_cloexec(int fds[2], bool nonblock_rd, bool nonblock_wr) {
    if (pipe(fds) != 0) return false;
    for (int i = 0; i < 2; ++i) {
        int f = fcntl(fds[i], F_GETFD, 0);
        if (f < 0 || fcntl(fds[i], F_SETFD, f | FD_CLOEXEC) != 0) {
            close(fds[0]);
            close(fds[1]);
            return false;
        }
    }
    if (nonblock_rd) set_nonblock_cloexec(fds[0]);
    if (nonblock_wr) set_nonblock_cloexec(fds[1]);
    return true;
}

static void copy_str(char *dst, size_t cap, const char *src) {
    if (!dst || cap == 0) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strnlen(src, cap - 1);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static void close_fd_slot(int *fd) {
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

/* -------------------------------------------------------------------------- */
/* Minimal self-contained SHA-256 for verifying weread-catalog-client         */
/* -------------------------------------------------------------------------- */

static uint32_t rotr32(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32U - n));
}

struct sha256_ctx {
    uint32_t state[8];
    uint64_t count;
    uint8_t buf[64];
};

static const uint32_t SHA256_K[64] = {
    0x428a2f98U, 0x71374491U, 0xb5c0fbcfU, 0xe9b5dba5U, 0x3956c25bU, 0x59f111f1U, 0x923f82a4U, 0xab1c5ed5U,
    0xd807aa98U, 0x12835b01U, 0x243185beU, 0x550c7dc3U, 0x72be5d74U, 0x80deb1feU, 0x9bdc06a7U, 0xc19bf174U,
    0xe49b69c1U, 0xefbe4786U, 0x0fc19dc6U, 0x240ca1ccU, 0x2de92c6fU, 0x4a7484aaU, 0x5cb0a9dcU, 0x76f988daU,
    0x983e5152U, 0xa831c66dU, 0xb00327c8U, 0xbf597fc7U, 0xc6e00bf3U, 0xd5a79147U, 0x06ca6351U, 0x14292967U,
    0x27b70a85U, 0x2e1b2138U, 0x4d2c6dfcU, 0x53380d13U, 0x650a7354U, 0x766a0abbU, 0x81c2c92eU, 0x92722c85U,
    0xa2bfe8a1U, 0xa81a664bU, 0xc24b8b70U, 0xc76c51a3U, 0xd192e819U, 0xd6990624U, 0xf40e3585U, 0x106aa070U,
    0x19a4c116U, 0x1e376c08U, 0x2748774cU, 0x34b0bcb5U, 0x391c0cb3U, 0x4ed8aa4aU, 0x5b9cca4fU, 0x682e6ff3U,
    0x748f82eeU, 0x78a5636fU, 0x84c87814U, 0x8cc70208U, 0x90befffaU, 0xa4506cebU, 0xbef9a3f7U, 0xc67178f2U
};

static void sha256_block(struct sha256_ctx *c, const uint8_t b[64]) {
    uint32_t w[64];
    for (int i = 0; i < 16; ++i) {
        w[i] = ((uint32_t)b[i * 4] << 24) | ((uint32_t)b[i * 4 + 1] << 16) |
               ((uint32_t)b[i * 4 + 2] << 8) | (uint32_t)b[i * 4 + 3];
    }
    for (int i = 16; i < 64; ++i) {
        uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = c->state[0], b0 = c->state[1], c0 = c->state[2], d = c->state[3];
    uint32_t e = c->state[4], f = c->state[5], g = c->state[6], h = c->state[7];
    for (int i = 0; i < 64; ++i) {
        uint32_t S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + S1 + ch + SHA256_K[i] + w[i];
        uint32_t S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        uint32_t maj = (a & b0) ^ (a & c0) ^ (b0 & c0);
        uint32_t t2 = S0 + maj;
        h = g; g = f; f = e; e = d + t1;
        d = c0; c0 = b0; b0 = a; a = t1 + t2;
    }
    c->state[0] += a; c->state[1] += b0; c->state[2] += c0; c->state[3] += d;
    c->state[4] += e; c->state[5] += f; c->state[6] += g; c->state[7] += h;
}

static bool sha256_file_hex(const char *path, char out_hex[65]) {
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return false;
    struct sha256_ctx ctx = {
        .state = {
            0x6a09e667U, 0xbb67ae85U, 0x3c6ef372U, 0xa54ff53aU,
            0x510e527fU, 0x9b05688cU, 0x1f83d9abU, 0x5be0cd19U
        },
        .count = 0,
    };
    uint8_t chunk[4096];
    for (;;) {
        ssize_t n = read(fd, chunk, sizeof(chunk));
        if (n < 0) {
            if (errno == EINTR) continue;
            close(fd);
            return false;
        }
        if (n == 0) break;
        size_t pos = 0;
        while (pos < (size_t)n) {
            size_t idx = (size_t)(ctx.count & 63ULL);
            size_t take = 64U - idx;
            if (take > (size_t)n - pos) take = (size_t)n - pos;
            memcpy(ctx.buf + idx, chunk + pos, take);
            ctx.count += take;
            pos += take;
            if ((ctx.count & 63ULL) == 0) sha256_block(&ctx, ctx.buf);
        }
    }
    close(fd);
    uint64_t total_bits = ctx.count * 8ULL;
    size_t idx = (size_t)(ctx.count & 63ULL);
    ctx.buf[idx++] = 0x80U;
    if (idx > 56) {
        memset(ctx.buf + idx, 0, 64U - idx);
        sha256_block(&ctx, ctx.buf);
        idx = 0;
    }
    memset(ctx.buf + idx, 0, 56U - idx);
    for (int i = 0; i < 8; ++i) {
        ctx.buf[56 + i] = (uint8_t)(total_bits >> (56 - i * 8));
    }
    sha256_block(&ctx, ctx.buf);
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 8; ++i) {
        for (int j = 0; j < 8; ++j) {
            out_hex[i * 8 + j] = hex[(ctx.state[i] >> (28 - j * 4)) & 0xFU];
        }
    }
    out_hex[64] = '\0';
    return true;
}

/* -------------------------------------------------------------------------- */
/* Utility helpers: PATH lookup, bounded child execution, lock records        */
/* -------------------------------------------------------------------------- */

static bool find_in_path(const char *cmd, char out[PATH_MAX]) {
    if (!cmd || !*cmd) return false;
    if (strchr(cmd, '/') != NULL) {
        if (kindle_hp_is_fuse_executable(cmd)) {
            return snprintf(out, PATH_MAX, "%s", cmd) < PATH_MAX;
        }
        return false;
    }
    const char *path_env = getenv("PATH");
    if (!path_env || !*path_env) path_env = "/usr/sbin:/usr/bin:/sbin:/bin";
    const char *p = path_env;
    while (*p) {
        const char *colon = strchr(p, ':');
        size_t len = colon ? (size_t)(colon - p) : strlen(p);
        if (len > 0 && len + 1 + strlen(cmd) < PATH_MAX) {
            memcpy(out, p, len);
            out[len] = '/';
            strcpy(out + len + 1, cmd);
            if (kindle_hp_is_fuse_executable(out)) {
                return true;
            }
        }
        if (!colon) break;
        p = colon + 1;
    }
    return false;
}

/* Run an external helper with a strict monotonic deadline and bounded stdout capture.
 * Returns child exit code (0..255), or -1 on spawn/timeout/signal error. */
static int run_bounded_cmd(const char *const argv[],
                           uint64_t timeout_ms,
                           char *out_buf,
                           size_t out_cap,
                           size_t *out_len) {
    if (out_len) *out_len = 0;
    if (out_buf && out_cap > 0) out_buf[0] = '\0';

    char resolved[PATH_MAX];
    if (!find_in_path(argv[0], resolved)) return -1;

    int pfd[2] = { -1, -1 };
    if (out_buf && out_cap > 0) {
        if (!make_pipe_cloexec(pfd, true, false)) return -1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        close_fd_slot(&pfd[0]);
        close_fd_slot(&pfd[1]);
        return -1;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            if (pfd[1] < 0) (void)dup2(devnull, STDOUT_FILENO);
            (void)dup2(devnull, STDERR_FILENO);
            if (devnull > 2) close(devnull);
        }
        if (pfd[1] >= 0) {
            (void)dup2(pfd[1], STDOUT_FILENO);
            close(pfd[1]);
            close(pfd[0]);
        }
        (void)setpgid(0, 0);
        execv(resolved, (char *const *)argv);
        _exit(127);
    }

    close_fd_slot(&pfd[1]);
    uint64_t deadline = kindle_monotonic_ms() + timeout_ms;
    size_t captured = 0;
    bool eof = (pfd[0] < 0);
    int status = 0;
    bool reaped = false;
    bool overflow = false;

    for (;;) {
        if (!eof) {
            char tmp[256];
            for (;;) {
                ssize_t n = read(pfd[0], tmp, sizeof(tmp));
                if (n > 0) {
                    if (captured + (size_t)n < out_cap) {
                        memcpy(out_buf + captured, tmp, (size_t)n);
                        captured += (size_t)n;
                    } else {
                        overflow = true;
                        eof = true;
                        break;
                    }
                } else if (n == 0) {
                    eof = true;
                    break;
                } else if (errno == EINTR) {
                    continue;
                } else {
                    break;
                }
            }
        }

        if (!reaped) {
            pid_t w = waitpid(pid, &status, WNOHANG);
            if (w == pid) reaped = true;
        }
        if (reaped && eof) break;

        uint64_t now = kindle_monotonic_ms();
        if (overflow || now >= deadline) {
            if (!reaped) {
                (void)kill(-pid, SIGKILL);
                (void)kill(pid, SIGKILL);
                while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
            }
            close_fd_slot(&pfd[0]);
            return -1;
        }

        int wait_ms = (int)(deadline - now);
        if (wait_ms > 20) wait_ms = 20;
        if (!eof) {
            struct pollfd pf = { .fd = pfd[0], .events = POLLIN, .revents = 0 };
            (void)poll(&pf, 1, wait_ms);
        } else {
            kindle_sleep_ms(5);
        }
    }

    close_fd_slot(&pfd[0]);
    if (out_buf && out_cap > 0) out_buf[captured] = '\0';
    if (out_len) *out_len = captured;
    if (!WIFEXITED(status)) return -1;
    return WEXITSTATUS(status);
}

static bool is_lower_hex(const char *s, size_t expected_len) {
    if (!s || strlen(s) != expected_len) return false;
    for (size_t i = 0; i < expected_len; ++i) {
        char c = s[i];
        if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f'))) return false;
    }
    return true;
}

static bool generate_nonce(char out[33]) {
    uint8_t raw[16];
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    size_t got = 0;
    while (got < sizeof(raw)) {
        ssize_t n = read(fd, raw + got, sizeof(raw) - got);
        if (n < 0) {
            if (errno == EINTR) continue;
            close(fd);
            return false;
        }
        if (n == 0) {
            close(fd);
            return false;
        }
        got += (size_t)n;
    }
    close(fd);
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < 16; ++i) {
        out[i * 2] = hex[raw[i] >> 4];
        out[i * 2 + 1] = hex[raw[i] & 0xFU];
    }
    out[32] = '\0';
    return true;
}

static void unlink_lock_file(const struct sup_state *st, const char *name) {
    char p[PATH_MAX];
    if (kindle_join_path(p, st->lock_dir, name)) (void)unlink(p);
}

static bool lock_record_equals(const struct sup_state *st, const char *name, const char *expected) {
    char buf[256];
    if (!kindle_read_record_trimmed(st->lock_dir, name, buf, sizeof(buf))) return false;
    return strcmp(buf, expected) == 0;
}

static bool marker_matches_app(const struct sup_state *st, const char *name) {
    char expected[96];
    snprintf(expected, sizeof(expected), "%" PRIu64 ":%s", st->app_generation, st->nonce);
    return lock_record_equals(st, name, expected);
}

static bool managed_marker_matches(const struct sup_state *st, const char *name) {
    char expected[128];
    snprintf(expected, sizeof(expected), "%" PRIu64 ":%s:%" PRIu64,
             st->app_generation, st->nonce, st->managed_sleep_cycle);
    return lock_record_equals(st, name, expected);
}

static bool write_managed_record(const struct sup_state *st, const char *name) {
    char val[128];
    snprintf(val, sizeof(val), "%" PRIu64 ":%s:%" PRIu64,
             st->app_generation, st->nonce, st->managed_sleep_cycle);
    return kindle_write_record_atomic(st->lock_dir, name, val);
}

static bool valid_epdc(const char *s) {
    return s && (strcmp(s, "Y8") == 0 || strcmp(s, "Y8INV") == 0);
}

static bool valid_portrait(const char *s) {
    if (!s) return false;
    if ((s[0] == 'U' || s[0] == 'D') && s[1] == ':' && s[2] >= '0' && s[2] <= '3' && s[3] == '\0') {
        return true;
    }
    if (strncmp(s, "FIXED:", 6) == 0 && s[6] >= '0' && s[6] <= '3' && s[7] == '\0') {
        return true;
    }
    return false;
}

static bool publish_epdc_mode(const struct sup_state *st, const char *record_name, bool managed) {
    unlink_lock_file(st, record_name);
    if (!valid_epdc(st->native_epdc)) return true;
    char val[160];
    if (managed) {
        snprintf(val, sizeof(val), "%" PRIu64 ":%s:%" PRIu64 ":%s",
                 st->app_generation, st->nonce, st->managed_sleep_cycle, st->native_epdc);
    } else {
        snprintf(val, sizeof(val), "%" PRIu64 ":%s:%s",
                 st->app_generation, st->nonce, st->native_epdc);
    }
    return kindle_write_record_atomic(st->lock_dir, record_name, val);
}

static bool publish_portrait_cal(const struct sup_state *st, const char *record_name, bool managed) {
    unlink_lock_file(st, record_name);
    if (!valid_portrait(st->native_portrait)) return true;
    char val[160];
    if (managed) {
        snprintf(val, sizeof(val), "%" PRIu64 ":%s:%" PRIu64 ":%s",
                 st->app_generation, st->nonce, st->managed_sleep_cycle, st->native_portrait);
    } else {
        snprintf(val, sizeof(val), "%" PRIu64 ":%s:%s",
                 st->app_generation, st->nonce, st->native_portrait);
    }
    return kindle_write_record_atomic(st->lock_dir, record_name, val);
}

static void clear_generation_records(const struct sup_state *st) {
    static const char *const names[] = {
        "application-pid", "application-birth", "application-owned",
        "sleep-request", "resume-ready", "resume-ready.pending",
        "ordinary-exit", "ordinary-exit.pending",
        "state-open", "state-open.pending",
        "native-wifi-request", "native-quick-request", "native-return",
        "native-wifi-available", "native-quick-available",
        "managed-sleep-available", "managed-sleep-available.pending",
        "managed-sleep-request", "managed-sleep-request.pending",
        "managed-sleep-ready", "managed-sleep-ready.pending",
        "managed-cover-request", "managed-cover-request.pending",
        "managed-cover-ready", "managed-cover-ready.pending",
        "managed-wake-request", "managed-wake-request.pending",
        "managed-wake-ready", "managed-wake-ready.pending",
        "native-epdc-mode", "native-epdc-mode.pending",
        "native-portrait-calibration", "native-portrait-calibration.pending",
        "managed-native-epdc-mode", "managed-native-epdc-mode.pending",
        "managed-native-portrait-calibration", "managed-native-portrait-calibration.pending",
        "display-ready", "display-ready.pending", "display-ready-signal",
        "native-theme-available", "native-theme-request", "native-theme-result",
        "native-theme-ready", "native-theme-interrupt", "native-theme-portrait-calibration"
    };
    for (size_t i = 0; i < sizeof(names) / sizeof(*names); ++i) {
        unlink_lock_file(st, names[i]);
    }
}

/* -------------------------------------------------------------------------- */
/* Powerd D-Bus + lipc-wait-event fallback                                    */
/* -------------------------------------------------------------------------- */

static bool query_lipc_str(struct sup_state *st, const char *service, const char *prop,
                           char *out, size_t cap) {
    out[0] = '\0';
    if (st->use_dbus && st->dbus.fd >= 0) {
        uint64_t deadline = kindle_dbus_monotonic_ms();
        if (deadline != UINT64_MAX) deadline += DBUS_OP_TIMEOUT_MS;
        size_t len = 0;
        if (kindle_dbus_lipc_get_string(&st->dbus, service, prop, true, deadline,
                                        out, cap, &len)) {
            return true;
        }
    }
    const char *argv[] = { "lipc-get-prop", "-s", service, prop, NULL };
    size_t n = 0;
    if (run_bounded_cmd(argv, CMD_TIMEOUT_MS, out, cap, &n) == 0) {
        while (n > 0 && (out[n - 1] == '\n' || out[n - 1] == '\r' || out[n - 1] == ' ')) {
            out[--n] = '\0';
        }
        return true;
    }
    return false;
}

static bool set_lipc_int(struct sup_state *st, const char *service, const char *prop, int32_t val) {
    if (st->use_dbus && st->dbus.fd >= 0) {
        uint64_t deadline = kindle_dbus_monotonic_ms();
        if (deadline != UINT64_MAX) deadline += DBUS_OP_TIMEOUT_MS;
        if (kindle_dbus_lipc_set_int(&st->dbus, service, prop, val, deadline)) {
            return true;
        }
    }
    char num[32];
    snprintf(num, sizeof(num), "%" PRId32, val);
    const char *argv[] = { "lipc-set-prop", "-i", service, prop, num, NULL };
    return run_bounded_cmd(argv, CMD_TIMEOUT_MS, NULL, 0, NULL) == 0;
}

static bool start_power_observer(struct sup_state *st) {
    static const char *const rules[] = {
        "type='signal',interface='com.lab126.powerd',member='goingToScreenSaver'",
        "type='signal',interface='com.lab126.powerd',member='outOfScreenSaver'",
        "type='signal',interface='com.lab126.powerd',member='exitingScreenSaver'",
        "type='signal',interface='com.lab126.powerd',member='usbConfigured'",
    };

    uint64_t deadline = kindle_dbus_monotonic_ms();
    if (deadline != UINT64_MAX) deadline += DBUS_OP_TIMEOUT_MS;

    if (kindle_dbus_connect(&st->dbus, cfg_dbus_socket(), deadline) &&
        kindle_dbus_add_match_batch(&st->dbus, rules, 4, deadline)) {
        st->use_dbus = true;
        return true;
    }
    kindle_dbus_close(&st->dbus);
    st->use_dbus = false;

    /* Fallback: spawn lipc-wait-event into a nonblocking pipe. */
    char lipc_path[PATH_MAX];
    if (!find_in_path("lipc-wait-event", lipc_path)) return false;

    int pfd[2];
    if (!make_pipe_cloexec(pfd, true, false)) return false;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return false;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            (void)dup2(devnull, STDERR_FILENO);
            if (devnull > 2) close(devnull);
        }
        (void)dup2(pfd[1], STDOUT_FILENO);
        close(pfd[0]);
        close(pfd[1]);
        const char *argv[] = {
            lipc_path, "-m", "-s", "0", "com.lab126.powerd",
            "goingToScreenSaver,outOfScreenSaver,exitingScreenSaver,usbConfigured",
            NULL
        };
        execv(lipc_path, (char *const *)argv);
        _exit(127);
    }

    close(pfd[1]);
    st->lipc_fd = pfd[0];
    st->lipc_pid = pid;
    struct kindle_proc_info info;
    if (kindle_read_proc_info(pid, &info)) st->lipc_birth = info.birth;
    return true;
}

static void stop_power_observer(struct sup_state *st) {
    if (st->use_dbus) {
        kindle_dbus_close(&st->dbus);
        st->use_dbus = false;
    }
    close_fd_slot(&st->lipc_fd);
    if (st->lipc_pid > 1) {
        (void)kindle_signal_owned_child(st->lipc_pid, st->master_pid, SIGTERM);
        uint64_t deadline = kindle_monotonic_ms() + 1000ULL;
        int status = 0;
        bool reaped = false;
        while (kindle_monotonic_ms() < deadline) {
            if (waitpid(st->lipc_pid, &status, WNOHANG) == st->lipc_pid) {
                reaped = true;
                break;
            }
            kindle_sleep_ms(10);
        }
        if (!reaped) {
            (void)kindle_signal_owned_child(st->lipc_pid, st->master_pid, SIGKILL);
            while (waitpid(st->lipc_pid, &status, 0) < 0 && errno == EINTR) {}
        }
        st->lipc_pid = 0;
        st->lipc_birth = 0;
    }
}

/* -------------------------------------------------------------------------- */
/* Frame guard lifecycle                                                      */
/* -------------------------------------------------------------------------- */

static bool frame_guard_is_current(const struct sup_state *st) {
    if (st->fg_pid <= 1 || st->fg_birth == 0 || st->fg_cmd_fd < 0) return false;
    struct kindle_proc_info info;
    if (!kindle_read_proc_info(st->fg_pid, &info)) return false;
    if (info.birth != st->fg_birth || info.ppid != st->master_pid) return false;
    return info.state != 'T' && info.state != 't' && info.state != 'Z' && info.state != 'X';
}

static bool frame_guard_ready_matches(const struct sup_state *st, uint32_t seq, uint64_t gen) {
    char expected[160];
    snprintf(expected, sizeof(expected), "%" PRIu32 ":%" PRIu64 ":%s:%ld:%" PRIu64,
             seq, gen, st->nonce, (long)st->fg_pid, st->fg_birth);
    return lock_record_equals(st, "frame-guard-ready", expected);
}

static bool capture_frame_guard_window(struct sup_state *st) {
    char rec[160];
    if (!kindle_read_record_trimmed(st->lock_dir, "frame-guard-window", rec, sizeof(rec))) {
        return false;
    }
    char prefix[128];
    snprintf(prefix, sizeof(prefix), "%s:%ld:%" PRIu64 ":",
             st->nonce, (long)st->fg_pid, st->fg_birth);
    size_t plen = strlen(prefix);
    if (strncmp(rec, prefix, plen) != 0) return false;
    const char *wid = rec + plen;
    if (strncmp(wid, "0x", 2) != 0) return false;
    const char *hex = wid + 2;
    size_t hlen = strlen(hex);
    if (hlen == 0 || hlen > 8 || (hlen == 1 && hex[0] == '0')) return false;
    for (size_t i = 0; i < hlen; ++i) {
        if (!((hex[i] >= '0' && hex[i] <= '9') || (hex[i] >= 'a' && hex[i] <= 'f'))) return false;
    }
    copy_str(st->fg_window, sizeof(st->fg_window), wid);
    return true;
}

static bool launch_frame_guard(struct sup_state *st) {
    if (st->fg_pid > 1) return frame_guard_is_current(st);

    char fg_exe[PATH_MAX];
    if (!kindle_join_path(fg_exe, st->app_dir, "weread-frame-guard") ||
        !kindle_hp_is_fuse_executable(fg_exe)) {
        return false;
    }
    unlink_lock_file(st, "frame-guard-ready");
    unlink_lock_file(st, "frame-guard-ready.pending");
    unlink_lock_file(st, "frame-guard-window");
    unlink_lock_file(st, "frame-guard-window.pending");

    int cmd_pipe[2], life_pipe[2];
    if (!make_pipe_cloexec(cmd_pipe, false, false)) return false;
    if (!make_pipe_cloexec(life_pipe, true, false)) {
        close(cmd_pipe[0]);
        close(cmd_pipe[1]);
        return false;
    }

    char owner_str[32], birth_str[32], log_path[PATH_MAX];
    snprintf(owner_str, sizeof(owner_str), "%ld", (long)st->master_pid);
    snprintf(birth_str, sizeof(birth_str), "%" PRIu64, st->master_birth);
    if (!kindle_join_path(log_path, st->data_dir, "logs/frame-guard-bootstrap.log")) {
        close(cmd_pipe[0]); close(cmd_pipe[1]);
        close(life_pipe[0]); close(life_pipe[1]);
        return false;
    }

    pid_t pid = fork();
    if (pid < 0) {
        close(cmd_pipe[0]); close(cmd_pipe[1]);
        close(life_pipe[0]); close(life_pipe[1]);
        return false;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            if (devnull > 2) close(devnull);
        }
        (void)dup2(life_pipe[1], STDOUT_FILENO);
        int errfd = open(log_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (errfd >= 0) {
            (void)dup2(errfd, STDERR_FILENO);
            if (errfd > 2) close(errfd);
        }
        /* Frame guard requires --command-fd >= 3 without FD_CLOEXEC. */
        if (cmd_pipe[0] != 6) {
            if (dup2(cmd_pipe[0], 6) < 0) _exit(126);
        }
        int fl = fcntl(6, F_GETFD, 0);
        if (fl >= 0) (void)fcntl(6, F_SETFD, fl & ~FD_CLOEXEC);

        const char *argv[] = {
            fg_exe,
            "--context", st->lock_dir,
            "--token", st->nonce,
            "--owner", owner_str,
            "--owner-birth", birth_str,
            "--profile", st->profile,
            "--command-fd", "6",
            NULL
        };
        execv(fg_exe, (char *const *)argv);
        _exit(127);
    }

    close(cmd_pipe[0]);
    close(life_pipe[1]);
    st->fg_pid = pid;
    st->fg_cmd_fd = cmd_pipe[1];
    st->fg_life_fd = life_pipe[0];
    st->fg_sequence = 0;
    st->fg_window[0] = '\0';

    struct kindle_proc_info info;
    if (!kindle_read_proc_info(pid, &info) || info.ppid != st->master_pid) {
        return false;
    }
    st->fg_birth = info.birth;
    return true;
}

static bool await_frame_guard(struct sup_state *st) {
    if (st->fg_window[0] != '\0') return frame_guard_is_current(st);
    uint64_t deadline = kindle_monotonic_ms() + FRAME_GUARD_READY_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (!frame_guard_is_current(st)) return false;
        if (frame_guard_ready_matches(st, 0, 0) && capture_frame_guard_window(st)) {
            return true;
        }
        if (st->fg_life_fd >= 0) {
            struct pollfd pf = { .fd = st->fg_life_fd, .events = POLLIN, .revents = 0 };
            if (poll(&pf, 1, 2) > 0 && (pf.revents & (POLLHUP | POLLERR))) {
                return false;
            }
        } else {
            kindle_sleep_ms(2);
        }
    }
    launcher_log(st, "weread: Native frame guard admission was not acknowledged.\n");
    return false;
}

static bool request_frame_guard(struct sup_state *st, const char *action) {
    if (!frame_guard_is_current(st) || !st->display_owned) return false;
    if (st->fg_sequence >= 2147483647U) return false;
    st->fg_sequence += 1U;

    char cmd[256];
    int n = snprintf(cmd, sizeof(cmd), "%" PRIu32 ":%" PRIu64 ":%s:%ld:%" PRIu64 ":%ld:%s\n",
                     st->fg_sequence, st->app_generation, st->nonce,
                     (long)st->app_pid, st->app_birth, (long)st->runner_pid, action);
    if (n <= 0 || (size_t)n >= sizeof(cmd)) return false;
    if (!kindle_write_all_fd(st->fg_cmd_fd, cmd, (size_t)n)) return false;

    uint64_t deadline = kindle_monotonic_ms() + FRAME_GUARD_READY_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (!frame_guard_is_current(st)) return false;
        if (frame_guard_ready_matches(st, st->fg_sequence, st->app_generation)) return true;
        kindle_sleep_ms(10);
    }
    launcher_log(st, "weread: Native frame guard update was not acknowledged.\n");
    return false;
}

static bool stop_frame_guard(struct sup_state *st) {
    bool ok = true;
    close_fd_slot(&st->fg_cmd_fd);
    if (st->fg_pid > 1) {
        uint64_t deadline = kindle_monotonic_ms() + 2000ULL;
        int status = 0;
        bool reaped = false;
        while (kindle_monotonic_ms() < deadline) {
            if (waitpid(st->fg_pid, &status, WNOHANG) == st->fg_pid) {
                reaped = true;
                break;
            }
            kindle_sleep_ms(10);
        }
        if (!reaped) {
            (void)kindle_signal_owned_child(st->fg_pid, st->master_pid, SIGTERM);
            deadline = kindle_monotonic_ms() + 1000ULL;
            while (kindle_monotonic_ms() < deadline) {
                if (waitpid(st->fg_pid, &status, WNOHANG) == st->fg_pid) {
                    reaped = true;
                    break;
                }
                kindle_sleep_ms(10);
            }
        }
        if (!reaped) {
            (void)kindle_signal_owned_child(st->fg_pid, st->master_pid, SIGKILL);
            while (waitpid(st->fg_pid, &status, 0) < 0 && errno == EINTR) {}
            ok = false;
        }
        st->fg_pid = 0;
        st->fg_birth = 0;
        st->fg_sequence = 0;
        st->fg_window[0] = '\0';
    }
    close_fd_slot(&st->fg_life_fd);
    unlink_lock_file(st, "frame-guard-ready");
    unlink_lock_file(st, "frame-guard-ready.pending");
    unlink_lock_file(st, "frame-guard-window");
    unlink_lock_file(st, "frame-guard-window.pending");
    return ok;
}

/* -------------------------------------------------------------------------- */
/* Startup snapshot (parallel weread-native-query + in-process fallback)      */
/* -------------------------------------------------------------------------- */

static bool native_theme_supported(const struct sup_state *st) {
    return strcmp(st->profile, "scribe") == 0 &&
           (strcmp(st->firmware, "5.19.5") == 0 || strcmp(st->firmware, "5.20.1") == 0);
}

struct snapshot_job {
    pid_t pid;
    int fd;
    bool with_cover;
    bool with_theme;
    bool active;
};

static void start_snapshot_job(const struct sup_state *st, bool with_cover, struct snapshot_job *job) {
    memset(job, 0, sizeof(*job));
    job->fd = -1;
    job->with_cover = with_cover;
    job->with_theme = native_theme_supported(st);

    char nq_exe[PATH_MAX];
    if (!kindle_join_path(nq_exe, st->app_dir, "weread-native-query") ||
        !kindle_hp_is_fuse_executable(nq_exe)) {
        return;
    }

    int pfd[2];
    if (!make_pipe_cloexec(pfd, true, false)) return;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            (void)dup2(devnull, STDERR_FILENO);
            if (devnull > 2) close(devnull);
        }
        (void)dup2(pfd[1], STDOUT_FILENO);
        close(pfd[0]);
        close(pfd[1]);
        const char *argv[8];
        int argc = 0;
        argv[argc++] = nq_exe;
        argv[argc++] = "--startup-snapshot";
        argv[argc++] = "--device";
        argv[argc++] = st->profile;
        if (job->with_cover) argv[argc++] = "--with-cover-sleep";
        if (job->with_theme) argv[argc++] = "--with-native-theme";
        argv[argc] = NULL;
        execv(nq_exe, (char *const *)argv);
        _exit(127);
    }

    close(pfd[1]);
    job->pid = pid;
    job->fd = pfd[0];
    job->active = true;
}

static void abort_snapshot_job(struct snapshot_job *job) {
    if (!job->active) return;
    close_fd_slot(&job->fd);
    if (job->pid > 1) {
        (void)kill(job->pid, SIGKILL);
        int status = 0;
        while (waitpid(job->pid, &status, 0) < 0 && errno == EINTR) {}
    }
    job->pid = 0;
    job->active = false;
}

static bool parse_snapshot_output(const char *buf, bool with_cover, bool with_theme,
                                  struct kindle_startup_snapshot_result *out) {
    memset(out, 0, sizeof(*out));
    out->cover_sleep = -1;

    const char *p = buf;
    int line_no = 0;
    while (*p) {
        const char *nl = strchr(p, '\n');
        size_t len = nl ? (size_t)(nl - p) : strlen(p);
        char line[256];
        if (len >= sizeof(line)) return false;
        memcpy(line, p, len);
        line[len] = '\0';
        if (len > 0 && line[len - 1] == '\r') line[--len] = '\0';
        ++line_no;

        if (line_no == 1 && strncmp(line, "wm_state=", 9) == 0) {
            copy_str(out->wm_state, sizeof(out->wm_state), line + 9);
            if (strcmp(out->wm_state, "running") != 0 &&
                strcmp(out->wm_state, "stopped") != 0 &&
                strcmp(out->wm_state, "none") != 0) {
                return false;
            }
        } else if (line_no == 2 && strncmp(line, "wm_pids=", 8) == 0) {
            const char *v = line + 8;
            if (strcmp(v, "none") != 0) {
                while (*v) {
                    while (*v == ' ') ++v;
                    if (!*v) break;
                    const char *tok = v;
                    while (*v && *v != ' ') ++v;
                    char tmp[32];
                    size_t tlen = (size_t)(v - tok);
                    if (tlen >= sizeof(tmp)) return false;
                    memcpy(tmp, tok, tlen);
                    tmp[tlen] = '\0';
                    pid_t pid = 0;
                    if (!kindle_parse_pid_strict(tmp, &pid)) return false;
                    if (out->wm_count < KINDLE_LAUNCHER_MAX_PAUSED_WM) {
                        out->wm_pids[out->wm_count++] = pid;
                    }
                }
            }
        } else if (line_no == 3 && strncmp(line, "cover_sleep=", 12) == 0) {
            const char *v = line + 12;
            if (with_cover) {
                if (strcmp(v, "0") == 0) out->cover_sleep = 0;
                else if (strcmp(v, "1") == 0) out->cover_sleep = 1;
                else return false;
            } else if (strcmp(v, "skipped") != 0) {
                return false;
            }
        } else if (line_no == 4 && strncmp(line, "epdc=", 5) == 0) {
            if (with_theme && strcmp(out->wm_state, "running") == 0 && valid_epdc(line + 5)) {
                copy_str(out->epdc, sizeof(out->epdc), line + 5);
            }
        } else if (line_no == 5 && strncmp(line, "portrait=", 9) == 0) {
            if (with_theme && strcmp(out->wm_state, "running") == 0 && valid_portrait(line + 9)) {
                copy_str(out->portrait, sizeof(out->portrait), line + 9);
            }
        } else {
            return false;
        }

        if (!nl) break;
        p = nl + 1;
    }
    return line_no == 5;
}

/* Returns: 0 ok, 2 fallback-allowed, 1 hard error. */
static int finish_snapshot_job(struct snapshot_job *job, struct kindle_startup_snapshot_result *out) {
    if (!job->active) return 2;

    char buf[MAX_CMD_OUTPUT];
    size_t captured = 0;
    bool eof = false;
    bool reaped = false;
    int status = 0;
    uint64_t deadline = kindle_monotonic_ms() + SNAPSHOT_TIMEOUT_MS;

    for (;;) {
        if (!eof) {
            for (;;) {
                ssize_t n = read(job->fd, buf + captured, sizeof(buf) - 1 - captured);
                if (n > 0) {
                    captured += (size_t)n;
                    if (captured >= sizeof(buf) - 1) {
                        abort_snapshot_job(job);
                        return 1;
                    }
                } else if (n == 0) {
                    eof = true;
                    break;
                } else if (errno == EINTR) {
                    continue;
                } else {
                    break;
                }
            }
        }
        if (!reaped) {
            if (waitpid(job->pid, &status, WNOHANG) == job->pid) reaped = true;
        }
        if (reaped && eof) break;
        uint64_t now = kindle_monotonic_ms();
        if (now >= deadline) {
            abort_snapshot_job(job);
            return 1;
        }
        struct pollfd pf = { .fd = job->fd, .events = POLLIN, .revents = 0 };
        if (!eof) (void)poll(&pf, 1, 10);
        else kindle_sleep_ms(5);
    }

    close_fd_slot(&job->fd);
    job->pid = 0;
    job->active = false;
    buf[captured] = '\0';

    if (!WIFEXITED(status)) return 1;
    int rc = WEXITSTATUS(status);
    if (rc == 64 || rc == 69) return 2;
    if (rc != 0) return 1;
    return parse_snapshot_output(buf, job->with_cover, job->with_theme, out) ? 0 : 1;
}

static void fallback_scan_awesome_and_props(struct sup_state *st, bool with_cover,
                                            struct kindle_startup_snapshot_result *out) {
    memset(out, 0, sizeof(*out));
    out->cover_sleep = with_cover ? 0 : -1;
    snprintf(out->wm_state, sizeof(out->wm_state), "%s", "none");

    DIR *dir = opendir("/proc");
    if (dir) {
        struct dirent *de;
        while ((de = readdir(dir)) != NULL) {
            if (de->d_name[0] < '1' || de->d_name[0] > '9') continue;
            pid_t pid = 0;
            if (!kindle_parse_pid_strict(de->d_name, &pid)) continue;
            char spath[64];
            snprintf(spath, sizeof(spath), "/proc/%ld/stat", (long)pid);
            int fd = open(spath, O_RDONLY | O_CLOEXEC);
            if (fd < 0) continue;
            char sbuf[512];
            ssize_t n = read(fd, sbuf, sizeof(sbuf) - 1);
            close(fd);
            if (n <= 0) continue;
            sbuf[n] = '\0';
            char *lp = strchr(sbuf, '(');
            char *rp = strrchr(sbuf, ')');
            if (!lp || !rp || rp <= lp + 1) continue;
            if ((size_t)(rp - lp - 1) == 7 && memcmp(lp + 1, "awesome", 7) == 0) {
                if (out->wm_count < KINDLE_LAUNCHER_MAX_PAUSED_WM) {
                    out->wm_pids[out->wm_count++] = pid;
                }
                char state = (rp[1] == ' ') ? rp[2] : '?';
                if (state == 'T' || state == 't') {
                    if (strcmp(out->wm_state, "running") != 0) {
                        snprintf(out->wm_state, sizeof(out->wm_state), "%s", "stopped");
                    }
                } else if (state != 'Z' && state != 'X') {
                    snprintf(out->wm_state, sizeof(out->wm_state), "%s", "running");
                }
            }
        }
        closedir(dir);
    }

    if (with_cover) {
        char blanket[1024];
        if (query_lipc_str(st, "com.lab126.blanket", "load", blanket, sizeof(blanket))) {
            if (strstr(blanket, "ad_screensaver") == NULL) {
                for (const char *c = blanket; *c; ++c) {
                    if (!isspace((unsigned char)*c)) {
                        out->cover_sleep = 1;
                        break;
                    }
                }
            }
        }
    }
    if (native_theme_supported(st) && strcmp(out->wm_state, "running") == 0) {
        char epdc[64];
        if (query_lipc_str(st, "com.lab126.winmgr", "epdcMode", epdc, sizeof(epdc)) &&
            valid_epdc(epdc)) {
            copy_str(out->epdc, sizeof(out->epdc), epdc);
        }
    }
}

/* -------------------------------------------------------------------------- */
/* Display ownership (take_display / release_display)                         */
/* -------------------------------------------------------------------------- */

struct statusbar_probe_job {
    bool has_upstart;
    bool active;
    pid_t pid;
    int fd;
};

static void start_statusbar_status_probe(struct statusbar_probe_job *job) {
    memset(job, 0, sizeof(*job));
    job->fd = -1;
    char p1[PATH_MAX], p2[PATH_MAX], p3[PATH_MAX];
    if (!find_in_path("status", p1) || !find_in_path("stop", p2) || !find_in_path("start", p3)) {
        return;
    }
    job->has_upstart = true;
    int pfd[2];
    if (!make_pipe_cloexec(pfd, true, false)) return;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return;
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            (void)dup2(devnull, STDERR_FILENO);
            if (devnull > 2) close(devnull);
        }
        (void)dup2(pfd[1], STDOUT_FILENO);
        close(pfd[0]);
        close(pfd[1]);
        (void)setpgid(0, 0);
        const char *argv[] = { p1, "statusbar", NULL };
        execv(p1, (char *const *)argv);
        _exit(127);
    }
    close(pfd[1]);
    job->pid = pid;
    job->fd = pfd[0];
    job->active = true;
}

static void abort_statusbar_status_probe(struct statusbar_probe_job *job) {
    if (!job->active) return;
    close_fd_slot(&job->fd);
    if (job->pid > 1) {
        (void)kill(-job->pid, SIGKILL);
        (void)kill(job->pid, SIGKILL);
        int status = 0;
        while (waitpid(job->pid, &status, 0) < 0 && errno == EINTR) {}
    }
    job->pid = 0;
    job->active = false;
}

static bool finish_statusbar_stop(struct sup_state *st, struct statusbar_probe_job *job) {
    if (!job->has_upstart) return true;

    char out[MAX_CMD_OUTPUT];
    out[0] = '\0';
    int rc = -1;

    if (job->active) {
        size_t captured = 0;
        bool eof = false;
        bool reaped = false;
        int status = 0;
        uint64_t deadline = kindle_monotonic_ms() + CMD_TIMEOUT_MS;
        for (;;) {
            if (!eof) {
                for (;;) {
                    ssize_t n = read(job->fd, out + captured, sizeof(out) - 1 - captured);
                    if (n > 0) {
                        captured += (size_t)n;
                        if (captured >= sizeof(out) - 1) {
                            abort_statusbar_status_probe(job);
                            launcher_log(st, "weread: Display preparation failed because statusbar state is unavailable.\n");
                            return false;
                        }
                    } else if (n == 0) {
                        eof = true;
                        break;
                    } else if (errno == EINTR) {
                        continue;
                    } else {
                        break;
                    }
                }
            }
            if (!reaped) {
                if (waitpid(job->pid, &status, WNOHANG) == job->pid) reaped = true;
            }
            if (reaped && eof) break;
            if (kindle_monotonic_ms() >= deadline) {
                abort_statusbar_status_probe(job);
                launcher_log(st, "weread: Display preparation failed because statusbar state is unavailable.\n");
                return false;
            }
            if (!eof) {
                struct pollfd pf = { .fd = job->fd, .events = POLLIN, .revents = 0 };
                (void)poll(&pf, 1, 10);
            } else {
                kindle_sleep_ms(5);
            }
        }
        close_fd_slot(&job->fd);
        job->pid = 0;
        job->active = false;
        out[captured] = '\0';
        rc = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    } else {
        const char *status_argv[] = { "status", "statusbar", NULL };
        rc = run_bounded_cmd(status_argv, CMD_TIMEOUT_MS, out, sizeof(out), NULL);
    }

    if (rc != 0) {
        launcher_log(st, "weread: Display preparation failed because statusbar state is unavailable.\n");
        return false;
    }
    if (strstr(out, "start/running") != NULL) {
        st->statusbar_restore_required = true;
        const char *stop_argv[] = { "stop", "statusbar", NULL };
        if (run_bounded_cmd(stop_argv, CMD_TIMEOUT_MS, NULL, 0, NULL) != 0) {
            launcher_log(st, "weread: Display preparation failed because statusbar stop was not confirmed.\n");
            return false;
        }
        st->statusbar_stopped = true;
        return true;
    }
    if (strstr(out, "stop/waiting") != NULL) {
        return true;
    }
    launcher_log(st, "weread: Display preparation failed because statusbar state is unknown.\n");
    return false;
}

static bool take_display(struct sup_state *st, bool is_startup) {
    if (!launch_frame_guard(st)) return false;
    launcher_mark(st, "frame_guard_spawned");

    struct kindle_startup_snapshot_result snap;
    memset(&snap, 0, sizeof(snap));
    snap.cover_sleep = -1;
    bool snap_ready = false;
    struct snapshot_job snap_job;
    memset(&snap_job, 0, sizeof(snap_job));
    snap_job.fd = -1;

    /* Overlap read-only Upstart `status statusbar` with frame-guard X11 init.
     * Mutating `stop statusbar` never runs until `await_frame_guard()` succeeds. */
    struct statusbar_probe_job sb_probe;
    start_statusbar_status_probe(&sb_probe);

    /* Run the read-only startup snapshot in-process over our already-open D-Bus
     * socket WHILE weread-frame-guard initializes X11. Fall back to external
     * `weread-native-query` only when D-Bus is unavailable. */
    if (st->use_dbus && !cfg_force_external_snapshot()) {
        struct kindle_startup_snapshot_opts ss_opts;
        memset(&ss_opts, 0, sizeof(ss_opts));
        ss_opts.profile = st->profile;
        ss_opts.wm_comm = "awesome";
        ss_opts.with_cover_sleep = is_startup;
        ss_opts.with_native_theme = native_theme_supported(st);
        ss_opts.fb_rotate_override = -1;
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
        ss_opts.proc_root = getenv("WEREAD_TEST_PROC_ROOT");
        ss_opts.dev_input_root = getenv("WEREAD_TEST_DEV_INPUT");
        ss_opts.sysfs_input_root = getenv("WEREAD_TEST_SYSFS_INPUT");
        ss_opts.allow_mock_evdev = (getenv("WEREAD_TEST_EVDEV_MOCK") != NULL);
        const char *rot_env = getenv("WEREAD_TEST_FB_ROTATE");
        if (rot_env && *rot_env) {
            uint64_t r = 0;
            if (kindle_parse_u64_strict(rot_env, strlen(rot_env), &r) && r <= 3U) {
                ss_opts.fb_rotate_override = (int)r;
            }
        }
#endif
        uint64_t deadline = kindle_dbus_monotonic_ms();
        if (deadline != UINT64_MAX) deadline += SNAPSHOT_TIMEOUT_MS;
        if (kindle_startup_snapshot_run(&st->dbus, &ss_opts, deadline, &snap)) {
            snap_ready = true;
            launcher_mark(st, "snapshot_done");
        }
    }
    if (!snap_ready) {
        start_snapshot_job(st, is_startup, &snap_job);
    }

    if (!await_frame_guard(st)) {
        abort_statusbar_status_probe(&sb_probe);
        abort_snapshot_job(&snap_job);
        return false;
    }
    launcher_mark(st, "frame_guard_ready");

    if (!finish_statusbar_stop(st, &sb_probe)) {
        abort_snapshot_job(&snap_job);
        return false;
    }
    launcher_mark(st, "statusbar_stopped");

    if (!snap_ready) {
        int snap_rc = finish_snapshot_job(&snap_job, &snap);
        if (snap_rc == 2) {
            fallback_scan_awesome_and_props(st, is_startup, &snap);
        } else if (snap_rc != 0) {
            launcher_log(st, "weread: Display preparation failed because the startup snapshot is unavailable.\n");
            return false;
        }
        launcher_mark(st, "snapshot_done");
    }

    if (is_startup && snap.cover_sleep >= 0) {
        st->cover_sleep_supported = (snap.cover_sleep == 1);
    }
    copy_str(st->native_epdc, sizeof(st->native_epdc), snap.epdc);
    copy_str(st->native_portrait, sizeof(st->native_portrait), snap.portrait);

    for (size_t i = 0; i < snap.wm_count; ++i) {
        struct kindle_proc_info info;
        if (!kindle_read_proc_info(snap.wm_pids[i], &info)) continue;
        if (info.state != 'R' && info.state != 'S' && info.state != 'D' && info.state != 'I') {
            continue;
        }
        if (!kindle_wm_pause_pid(&st->wm_list, snap.wm_pids[i])) {
            launcher_log(st, "weread: Display preparation failed because window manager stop was not confirmed.\n");
            return false;
        }
    }
    launcher_mark(st, "wm_paused");

    st->display_owned = true;
    return true;
}

static bool release_display(struct sup_state *st, bool retain_frame) {
    bool ok = true;
    if (retain_frame) {
        if (!frame_guard_is_current(st)) return false;
    } else {
        if (!stop_frame_guard(st)) ok = false;
    }

    if (!st->display_owned && !st->statusbar_stopped &&
        !st->statusbar_restore_required && st->wm_list.count == 0) {
        return ok;
    }

    size_t wm_before = st->wm_list.count;
    size_t wm_resumed = kindle_wm_resume_all(&st->wm_list);
    if (wm_resumed != wm_before) {
        launcher_log(st, "weread: Native step failed step=window-manager-continue.\n");
        ok = false;
    }

    if (st->statusbar_stopped || st->statusbar_restore_required) {
        const char *start_argv[] = { "start", "statusbar", NULL };
        if (run_bounded_cmd(start_argv, CMD_TIMEOUT_MS, NULL, 0, NULL) == 0) {
            st->statusbar_stopped = false;
            st->statusbar_restore_required = false;
        } else {
            launcher_log(st, "weread: Native step failed step=statusbar-start.\n");
            ok = false;
        }
    }

    char xrefresh_path[PATH_MAX];
    if (find_in_path("xrefresh", xrefresh_path)) {
        const char *xr_argv[] = { "xrefresh", NULL };
        if (run_bounded_cmd(xr_argv, CMD_TIMEOUT_MS, NULL, 0, NULL) != 0) {
            launcher_log(st, "weread: Native step failed step=native-redraw.\n");
            ok = false;
        }
    }

    if (ok) st->display_owned = false;
    return ok;
}

/* -------------------------------------------------------------------------- */
/* Application runner (`master -> runner -> weread` 2-level ancestry)         */
/* -------------------------------------------------------------------------- */

static void run_application_runner(const struct sup_state *st,
                                   int info_write_fd,
                                   int resume_intent,
                                   int native_return_intent,
                                   const char *native_return_result,
                                   int display_ready_wait) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = runner_sig_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
    signal(SIGCHLD, SIG_DFL);
    signal(SIGPIPE, SIG_DFL);

    char target_exe[PATH_MAX];
    char exec_path[PATH_MAX];
    char boot_log[PATH_MAX];
    if (!kindle_join_path(target_exe, st->app_dir, "weread") ||
        !kindle_join_path(boot_log, st->data_dir, "logs/application-bootstrap.log")) {
        _exit(1);
    }

    /* Run ext3 mirror + KHOT0001 hot-pages + DB/glyph preload in-process before
     * spawning `weread`, eliminating an extra execve while keeping the exact
     * 2-level `master -> runner -> weread` ancestry verified by Rust. */
    weread_prepare_exec(target_exe, st->cache_dir, st->data_dir, exec_path);

    pid_t child = fork();
    if (child < 0) _exit(1);
    if (child == 0) {
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        signal(SIGPIPE, SIG_DFL);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            if (devnull > 2) close(devnull);
        }
        int logfd = open(boot_log, O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (logfd >= 0) {
            (void)dup2(logfd, STDOUT_FILENO);
            (void)dup2(logfd, STDERR_FILENO);
            if (logfd > 2) close(logfd);
        }
        close(info_write_fd);

        char gen_str[32];
        snprintf(gen_str, sizeof(gen_str), "%" PRIu64, st->app_generation);
        setenv("WEREAD_LAUNCH_CONTEXT_DIR", st->lock_dir, 1);
        setenv("WEREAD_LAUNCH_GENERATION", gen_str, 1);
        setenv("WEREAD_LAUNCH_TOKEN", st->nonce, 1);
        setenv("WEREAD_RESUME_SESSION", resume_intent ? "1" : "0", 1);
        setenv("WEREAD_NATIVE_RETURN", native_return_intent ? "1" : "0", 1);
        setenv("WEREAD_NATIVE_RETURN_RESULT",
               (native_return_result && *native_return_result) ? native_return_result : "closed", 1);
        setenv("WEREAD_DISPLAY_READY_WAIT", display_ready_wait ? "1" : "0", 1);

        const char *argv[] = {
            target_exe,
            "--kindle",
            "--device", st->profile,
            "--data-dir", st->data_dir,
            NULL
        };
        execve(exec_path, (char *const *)argv, environ);
        if (strcmp(exec_path, target_exe) != 0) {
            execve(target_exe, (char *const *)argv, environ);
        }
        _exit(127);
    }

    struct kindle_proc_info info;
    uint64_t child_birth = 0;
    if (kindle_read_proc_info(child, &info)) {
        child_birth = info.birth;
        char pid_buf[32], birth_buf[32];
        snprintf(pid_buf, sizeof(pid_buf), "%ld", (long)child);
        snprintf(birth_buf, sizeof(birth_buf), "%" PRIu64, child_birth);
        (void)kindle_write_record_atomic(st->lock_dir, "application-pid", pid_buf);
        (void)kindle_write_record_atomic(st->lock_dir, "application-birth", birth_buf);
        struct runner_started_msg msg = { .app_pid = child, .app_birth = child_birth };
        (void)kindle_write_all_fd(info_write_fd, &msg, sizeof(msg));
    }
    close(info_write_fd);

    bool term_sent = false;
    uint64_t kill_deadline = 0;
    int status = 0;
    for (;;) {
        if (g_runner_stop && !term_sent) {
            term_sent = true;
            if (child_birth == 0 || kindle_pid_alive_with_birth(child, child_birth)) {
                (void)kill(child, SIGTERM);
                (void)kill(child, SIGCONT);
            }
            kill_deadline = kindle_monotonic_ms() + APP_STOP_TIMEOUT_MS;
        }
        if (term_sent) {
            pid_t w = waitpid(child, &status, WNOHANG);
            if (w == child) break;
            if (w < 0 && errno != EINTR) _exit(1);
            if (kindle_monotonic_ms() >= kill_deadline) {
                if (child_birth == 0 || kindle_pid_alive_with_birth(child, child_birth)) {
                    (void)kill(child, SIGKILL);
                }
                while (waitpid(child, &status, 0) < 0 && errno == EINTR) {}
                break;
            }
            kindle_sleep_ms(20);
        } else {
            pid_t w = waitpid(child, &status, 0);
            if (w == child) break;
            if (w < 0 && errno == EINTR) continue;
            _exit(1);
        }
    }

    if (WIFEXITED(status)) _exit(WEXITSTATUS(status));
    if (WIFSIGNALED(status)) _exit(128 + WTERMSIG(status));
    _exit(1);
}

static bool spawn_application_runner(struct sup_state *st,
                                     int resume_intent,
                                     int native_return_intent,
                                     const char *native_return_result,
                                     int display_ready_wait) {
    close_fd_slot(&st->runner_info_fd);
    int info_pipe[2];
    if (!make_pipe_cloexec(info_pipe, true, false)) return false;

    pid_t pid = fork();
    if (pid < 0) {
        close(info_pipe[0]);
        close(info_pipe[1]);
        return false;
    }
    if (pid == 0) {
        close(info_pipe[0]);
        run_application_runner(st, info_pipe[1], resume_intent,
                               native_return_intent, native_return_result,
                               display_ready_wait);
        _exit(1);
    }

    close(info_pipe[1]);
    st->runner_pid = pid;
    st->runner_info_fd = info_pipe[0];
    st->app_pid = 0;
    st->app_birth = 0;
    struct kindle_proc_info info;
    st->runner_birth = kindle_read_proc_info(pid, &info) ? info.birth : 0;
    return true;
}

static bool prewarm_application(struct sup_state *st, int resume_intent) {
    st->app_generation += 1ULL;
    st->phase = PHASE_PREWARMING;
    st->app_resume_intent = resume_intent;
    st->app_native_return_intent = 0;
    copy_str(st->app_native_return_result, sizeof(st->app_native_return_result), "closed");
    st->app_pid = 0;
    st->app_birth = 0;
    st->managed_sleep_cycle = 0;
    st->app_sleep_cover = false;

    close_fd_slot(&st->display_ready_fd);
    clear_generation_records(st);

    char gen_rec[96];
    snprintf(gen_rec, sizeof(gen_rec), "%" PRIu64 ":%s", st->app_generation, st->nonce);
    if (!kindle_write_record_atomic(st->lock_dir, "generation", gen_rec)) return false;

    char fifo_path[PATH_MAX];
    if (!kindle_join_path(fifo_path, st->lock_dir, "display-ready-signal")) return false;
    if (mkfifo(fifo_path, 0600) != 0) return false;
    st->display_ready_fd = open(fifo_path, O_RDWR | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (st->display_ready_fd < 0) return false;

    return spawn_application_runner(st, resume_intent, 0, "closed", 1);
}

static bool grant_application_display(struct sup_state *st) {
    if (st->phase != PHASE_PREWARMING || st->runner_pid <= 1) return false;
    if (st->runner_birth != 0 && !kindle_pid_alive_with_birth(st->runner_pid, st->runner_birth)) {
        return false;
    }
    (void)publish_epdc_mode(st, "native-epdc-mode", false);
    if (!publish_portrait_cal(st, "native-portrait-calibration", false)) {
        launcher_log(st, "weread: Native portrait record publication failed; keeping fixed orientation.\n");
    }
    char ready_rec[128];
    snprintf(ready_rec, sizeof(ready_rec), "%" PRIu64 ":%s:ready", st->app_generation, st->nonce);
    if (!kindle_write_record_atomic(st->lock_dir, "display-ready", ready_rec)) return false;
    if (st->display_ready_fd >= 0) {
        ssize_t w = write(st->display_ready_fd, "1\n", 2);
        (void)w;
        close_fd_slot(&st->display_ready_fd);
    }
    st->phase = PHASE_RUNNING;
    launcher_mark(st, "display_granted");
    return true;
}

static bool start_application(struct sup_state *st,
                              int resume_intent,
                              int native_return_intent,
                              const char *native_return_result) {
    st->app_generation += 1ULL;
    st->phase = PHASE_RUNNING;
    st->app_resume_intent = resume_intent;
    st->app_native_return_intent = native_return_intent;
    copy_str(st->app_native_return_result, sizeof(st->app_native_return_result),
             (native_return_result && *native_return_result) ? native_return_result : "closed");
    st->app_pid = 0;
    st->app_birth = 0;
    st->managed_sleep_cycle = 0;
    st->app_sleep_cover = false;

    close_fd_slot(&st->display_ready_fd);
    clear_generation_records(st);

    char gen_rec[96];
    snprintf(gen_rec, sizeof(gen_rec), "%" PRIu64 ":%s", st->app_generation, st->nonce);
    if (!kindle_write_record_atomic(st->lock_dir, "generation", gen_rec)) return false;
    (void)publish_epdc_mode(st, "native-epdc-mode", false);
    if (!publish_portrait_cal(st, "native-portrait-calibration", false)) {
        launcher_log(st, "weread: Native portrait record publication failed; keeping fixed orientation.\n");
    }
    if (native_return_intent) {
        (void)kindle_write_record_atomic(st->lock_dir, "native-return", gen_rec);
    }
    return spawn_application_runner(st, resume_intent, native_return_intent,
                                    st->app_native_return_result, 0);
}

static void drain_runner_info(struct sup_state *st) {
    if (st->runner_info_fd < 0) return;
    struct runner_started_msg msg;
    ssize_t n = read(st->runner_info_fd, &msg, sizeof(msg));
    if (n == (ssize_t)sizeof(msg)) {
        st->app_pid = msg.app_pid;
        st->app_birth = msg.app_birth;
        close_fd_slot(&st->runner_info_fd);
    } else if (n == 0) {
        close_fd_slot(&st->runner_info_fd);
    }
}

#ifndef WEREAD_LAUNCHER_TEST_FIXTURE
static bool same_inode_path(const char *a, const char *b) {
    struct stat sa, sb;
    return stat(a, &sa) == 0 && stat(b, &sb) == 0 &&
           sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino;
}
#endif

static bool application_command_matches(const struct sup_state *st, pid_t pid) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    /* Offline tests mock `app/weread` as a Python/shell script whose `/proc/pid/exe`
     * points to the interpreter rather than `app/weread`. */
    (void)st;
    (void)pid;
    return true;
#else
    char exe_link[64], target_exe[PATH_MAX], cached_exe[PATH_MAX], launcher_exe[PATH_MAX];
    snprintf(exe_link, sizeof(exe_link), "/proc/%ld/exe", (long)pid);
    if (kindle_join_path(target_exe, st->app_dir, "weread") &&
        same_inode_path(exe_link, target_exe)) {
        return true;
    }
    if (kindle_join_path(cached_exe, st->cache_dir, "weread") &&
        same_inode_path(exe_link, cached_exe)) {
        return true;
    }
    if (kindle_join_path(launcher_exe, st->app_dir, "weread-launcher") &&
        same_inode_path(exe_link, launcher_exe)) {
        return true;
    }
    return false;
#endif
}

static bool ensure_app_identity(struct sup_state *st) {
    drain_runner_info(st);
    if (st->app_pid <= 1 || st->app_birth == 0) {
        char pbuf[32], bbuf[32];
        pid_t p = 0;
        uint64_t b = 0;
        if (kindle_read_record_trimmed(st->lock_dir, "application-pid", pbuf, sizeof(pbuf)) &&
            kindle_read_record_trimmed(st->lock_dir, "application-birth", bbuf, sizeof(bbuf)) &&
            kindle_parse_pid_strict(pbuf, &p) &&
            kindle_parse_u64_strict(bbuf, strlen(bbuf), &b)) {
            st->app_pid = p;
            st->app_birth = b;
        }
    }
    if (st->runner_pid <= 1 || st->app_pid <= 1 || st->app_birth == 0) return false;
    struct kindle_proc_info rinfo, ainfo;
    if (!kindle_read_proc_info(st->runner_pid, &rinfo) ||
        rinfo.ppid != st->master_pid ||
        (st->runner_birth != 0 && rinfo.birth != st->runner_birth)) {
        return false;
    }
    if (!kindle_read_proc_info(st->app_pid, &ainfo) ||
        ainfo.ppid != st->runner_pid ||
        ainfo.birth != st->app_birth) {
        return false;
    }
    if (ainfo.state == 'Z' || ainfo.state == 'X') return false;
    return application_command_matches(st, st->app_pid);
}

static bool stop_application(struct sup_state *st) {
    st->app_status = 0;
    close_fd_slot(&st->runner_info_fd);
    if (st->runner_pid <= 1) return true;

    (void)kindle_signal_owned_child(st->runner_pid, st->master_pid, SIGTERM);
    uint64_t deadline = kindle_monotonic_ms() + APP_STOP_TIMEOUT_MS + 1000ULL;
    int status = 0;
    bool reaped = false;
    while (kindle_monotonic_ms() < deadline) {
        pid_t w = waitpid(st->runner_pid, &status, WNOHANG);
        if (w == st->runner_pid) {
            reaped = true;
            break;
        }
        kindle_sleep_ms(20);
    }
    if (!reaped) {
        if (st->app_pid > 1 && st->app_birth != 0 &&
            kindle_pid_alive_with_birth(st->app_pid, st->app_birth)) {
            (void)kill(st->app_pid, SIGKILL);
        }
        (void)kindle_signal_owned_child(st->runner_pid, st->master_pid, SIGKILL);
        while (waitpid(st->runner_pid, &status, 0) < 0 && errno == EINTR) {}
    }
    st->runner_pid = 0;
    st->runner_birth = 0;
    st->app_pid = 0;
    st->app_birth = 0;
    if (WIFEXITED(status)) st->app_status = WEXITSTATUS(status);
    else if (WIFSIGNALED(status)) st->app_status = 128 + WTERMSIG(status);
    else st->app_status = 1;
    return true;
}

/* -------------------------------------------------------------------------- */
/* Managed / cover / cold sleep & wake transitions                            */
/* -------------------------------------------------------------------------- */

static bool cover_sleep_can_own_display(const struct sup_state *st) {
    if (!st->cover_sleep_supported || !st->display_owned || st->wm_list.count == 0) {
        return false;
    }
    /* Never suppress a device passcode screen. Recheck on every transition. */
    struct stat pw_st;
    if (lstat("/var/local/system/userpasswdenabled", &pw_st) == 0 || errno != ENOENT) {
        return false;
    }
    for (size_t i = 0; i < st->wm_list.count; ++i) {
        struct kindle_proc_info info;
        if (!kindle_read_proc_info(st->wm_list.entries[i].pid, &info)) return false;
        if (info.birth != st->wm_list.entries[i].birth) return false;
        if (info.state != 'T' && info.state != 't') return false;
    }
    return true;
}

static bool attempt_managed_sleep(struct sup_state *st) {
    if (!marker_matches_app(st, "managed-sleep-available")) return false;
    if (!ensure_app_identity(st)) return false;

    st->managed_sleep_cycle = st->sleep_generation;
    st->app_sleep_cover = false;

    if (cover_sleep_can_own_display(st)) {
        if (!write_managed_record(st, "managed-cover-request")) return false;
    }
    if (!write_managed_record(st, "managed-sleep-request")) return false;
    if (!kindle_signal_owned_child(st->app_pid, st->runner_pid, SIGUSR1)) return false;

    uint64_t deadline = kindle_monotonic_ms() + MANAGED_SLEEP_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (marker_matches_app(st, "ordinary-exit")) return false;
        if (!ensure_app_identity(st)) return false;
        if (managed_marker_matches(st, "managed-sleep-ready")) {
            if (!marker_matches_app(st, "resume-ready")) return false;
            if (!kindle_signal_owned_child(st->app_pid, st->runner_pid, SIGSTOP)) return false;

            uint64_t stop_deadline = kindle_monotonic_ms() + MANAGED_STOP_TIMEOUT_MS;
            while (kindle_monotonic_ms() < stop_deadline) {
                struct kindle_proc_info info;
                if (!kindle_read_proc_info(st->app_pid, &info) ||
                    info.birth != st->app_birth ||
                    info.ppid != st->runner_pid) {
                    return false;
                }
                if (info.state == 'T' || info.state == 't') {
                    st->phase = PHASE_SUSPENDED;
                    st->sleep_resume_intent = 1;
                    if (cover_sleep_can_own_display(st) &&
                        managed_marker_matches(st, "managed-cover-request") &&
                        managed_marker_matches(st, "managed-cover-ready")) {
                        st->app_sleep_cover = true;
                        return true;
                    }
                    if (!request_frame_guard(st, "capture")) return false;
                    return true;
                }
                kindle_sleep_ms(10);
            }
            return false;
        }
        kindle_sleep_ms(20);
    }
    launcher_log(st, "weread: Resident sleep preparation timed out; using saved-exit recovery.\n");
    return false;
}

/* Check whether a newer sleep or USB signal has been queued in `st->dbus`
 * during synchronous D-Bus queries before committing a managed/cover wake. */
static bool has_queued_power_interrupt(const struct sup_state *st) {
    if (!st->use_dbus || st->dbus.sig_count == 0) return false;
    for (size_t i = 0; i < st->dbus.sig_count; ++i) {
        size_t idx = (st->dbus.sig_head + i) % KINDLE_DBUS_SIGNAL_QUEUE_CAP;
        const struct kindle_dbus_signal *sig = &st->dbus.sig_queue[idx];
        if (strcmp(sig->interface, "com.lab126.powerd") == 0 &&
            (strcmp(sig->member, "goingToScreenSaver") == 0 ||
             strcmp(sig->member, "usbConfigured") == 0)) {
            return true;
        }
    }
    return false;
}

static bool resume_managed_application(struct sup_state *st) {
    if (!ensure_app_identity(st)) return false;
    if (marker_matches_app(st, "ordinary-exit")) return false;
    uint64_t epoch_before = st->power_interrupt_epoch;
    if (has_queued_power_interrupt(st)) return false;

    if (st->app_sleep_cover) {
        if (!cover_sleep_can_own_display(st) ||
            !managed_marker_matches(st, "managed-cover-request") ||
            !managed_marker_matches(st, "managed-cover-ready")) {
            return false;
        }
        char pstate[64];
        if (!query_lipc_str(st, "com.lab126.powerd", "state", pstate, sizeof(pstate)) ||
            strcmp(pstate, "active") != 0 ||
            st->power_interrupt_epoch != epoch_before ||
            has_queued_power_interrupt(st)) {
            return false;
        }
    } else {
        if (!take_display(st, false)) return false;
        if (st->power_interrupt_epoch != epoch_before || has_queued_power_interrupt(st)) {
            return false;
        }
        (void)publish_epdc_mode(st, "managed-native-epdc-mode", true);
        if (!publish_portrait_cal(st, "managed-native-portrait-calibration", true)) {
            launcher_log(st, "weread: Native wake portrait record publication failed.\n");
        }
        if (!request_frame_guard(st, "align")) return false;
        if (st->power_interrupt_epoch != epoch_before || has_queued_power_interrupt(st)) {
            return false;
        }
    }

    if (!write_managed_record(st, "managed-wake-request")) return false;
    if (!kindle_signal_owned_child(st->app_pid, st->runner_pid, SIGUSR2)) return false;
    if (!kindle_signal_owned_child(st->app_pid, st->runner_pid, SIGCONT)) return false;

    uint64_t deadline = kindle_monotonic_ms() + MANAGED_WAKE_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (marker_matches_app(st, "ordinary-exit")) return false;
        if (!ensure_app_identity(st)) return false;
        if (managed_marker_matches(st, "managed-wake-ready")) {
            struct kindle_proc_info info;
            if (!kindle_read_proc_info(st->app_pid, &info) ||
                info.state == 'T' || info.state == 't') {
                return false;
            }
            if (marker_matches_app(st, "sleep-request")) {
                unlink_lock_file(st, "sleep-request");
            }
            st->phase = PHASE_RUNNING;
            st->app_sleep_cover = false;
            return true;
        }
        kindle_sleep_ms(20);
    }
    return false;
}

static void cleanup_and_exit(struct sup_state *st, int status);

/* -------------------------------------------------------------------------- */
/* Native settings handoff (Wi-Fi / Quick Settings, zero shell subshells)     */
/* -------------------------------------------------------------------------- */

static bool native_request_kind(const struct sup_state *st, char out_kind[16]) {
    bool wifi = marker_matches_app(st, "native-wifi-request");
    bool quick = marker_matches_app(st, "native-quick-request");
    if (wifi && quick) return false;
    if (wifi) {
        copy_str(out_kind, 16, "wifi");
        return true;
    }
    if (quick) {
        copy_str(out_kind, 16, "quick");
        return true;
    }
    return false;
}

static bool native_settings_tools_available(const struct sup_state *st) {
    if (!native_theme_supported(st)) return false;
    char p1[PATH_MAX], p2[PATH_MAX];
    return find_in_path("xwininfo", p1) && find_in_path("lipc-set-prop", p2);
}

static bool capture_xwininfo(char *buf, size_t cap) {
    const char *argv[] = { "xwininfo", "-root", "-tree", NULL };
    size_t len = 0;
    if (run_bounded_cmd(argv, CMD_TIMEOUT_MS, buf, cap, &len) != 0) return false;
    return strstr(buf, "MapState=") != NULL;
}

static bool extract_wid(const char *line, char out[20]) {
    const char *p = line;
    while (*p == ' ' || *p == '\t') ++p;
    if (p[0] != '0' || p[1] != 'x') return false;
    size_t n = 2;
    while (p[n] && !isspace((unsigned char)p[n]) && n < 19) ++n;
    memcpy(out, p, n);
    out[n] = '\0';
    return n > 2;
}

static void record_xwininfo_baseline(struct sup_state *st, const char *tree) {
    st->native_baseline_wid_count = 0;
    const char *p = tree;
    while (*p) {
        const char *nl = strchr(p, '\n');
        size_t len = nl ? (size_t)(nl - p) : strlen(p);
        char line[512];
        size_t clen = len < sizeof(line) - 1 ? len : sizeof(line) - 1;
        memcpy(line, p, clen);
        line[clen] = '\0';
        char wid[20];
        if (strstr(line, "MapState=IsViewable") != NULL &&
            extract_wid(line, wid) &&
            st->native_baseline_wid_count < NATIVE_MAX_BASELINE_WIDS) {
            copy_str(st->native_baseline_wids[st->native_baseline_wid_count++], 20, wid);
        }
        if (!nl) break;
        p = nl + 1;
    }
}

static bool wid_in_baseline(const struct sup_state *st, const char *wid) {
    for (size_t i = 0; i < st->native_baseline_wid_count; ++i) {
        if (strcmp(st->native_baseline_wids[i], wid) == 0) return true;
    }
    return false;
}

static bool line_has_dialog_token(const char *line) {
    return strstr(line, "\"L:D_") != NULL ||
           strstr(line, "\"L:AD_") != NULL ||
           strstr(line, "\"L:SD_") != NULL ||
           strstr(line, "\"L:KB_") != NULL ||
           strstr(line, "_N:dialog_") != NULL;
}

static bool xwininfo_target_viewable(const char *tree, const char *kind) {
    const char *target = (strcmp(kind, "wifi") == 0)
                             ? "pillow-wifi-wizard-dialog"
                             : "com.lab126.kppQuickSettings";
    const char *p = tree;
    while (*p) {
        const char *nl = strchr(p, '\n');
        size_t len = nl ? (size_t)(nl - p) : strlen(p);
        char line[512];
        size_t clen = len < sizeof(line) - 1 ? len : sizeof(line) - 1;
        memcpy(line, p, clen);
        line[clen] = '\0';
        if (strstr(line, "MapState=IsViewable") != NULL && strstr(line, target) != NULL) {
            return true;
        }
        if (!nl) break;
        p = nl + 1;
    }
    return false;
}

static bool native_windows_are_closed(const struct sup_state *st, const char *tree) {
    const char *guard_wid = frame_guard_is_current(st) ? st->fg_window : "";
    const char *p = tree;
    while (*p) {
        const char *nl = strchr(p, '\n');
        size_t len = nl ? (size_t)(nl - p) : strlen(p);
        char line[512];
        size_t clen = len < sizeof(line) - 1 ? len : sizeof(line) - 1;
        memcpy(line, p, clen);
        line[clen] = '\0';
        if (strstr(line, "MapState=IsViewable") != NULL) {
            char wid[20];
            bool has_wid = extract_wid(line, wid);
            if (has_wid && guard_wid[0] && strcmp(wid, guard_wid) == 0) {
                if (!nl) break;
                p = nl + 1;
                continue;
            }
            if (strstr(line, "pillow-wifi-wizard-dialog") != NULL ||
                strstr(line, "com.lab126.kppQuickSettings") != NULL) {
                return false;
            }
            if (has_wid && !wid_in_baseline(st, wid) && line_has_dialog_token(line)) {
                return false;
            }
        }
        if (!nl) break;
        p = nl + 1;
    }
    return true;
}

static bool native_return_is_closed(struct sup_state *st) {
    char active_app[128], active_view[128];
    if (!query_lipc_str(st, "com.lab126.appmgrd", "activeApp", active_app, sizeof(active_app)) ||
        strcmp(active_app, st->native_baseline_app) != 0) {
        return false;
    }
    if (!query_lipc_str(st, "com.lab126.appmgrd", "activeView", active_view, sizeof(active_view)) ||
        strcmp(active_view, st->native_baseline_view) != 0) {
        return false;
    }
    char *tree = malloc(MAX_WINDOW_OUTPUT);
    if (!tree) return false;
    bool closed = capture_xwininfo(tree, MAX_WINDOW_OUTPUT) && native_windows_are_closed(st, tree);
    free(tree);
    return closed;
}

static void resume_from_native(struct sup_state *st, const char *result) {
    st->native_return_pending[0] = '\0';
    st->native_sleeping = false;
    if (!native_return_is_closed(st)) {
        st->native_seen = true;
        st->native_quiet_checks = 0;
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }
    if (!take_display(st, false)) cleanup_and_exit(st, 1);
    if (!native_return_is_closed(st)) {
        (void)release_display(st, false);
        st->native_seen = true;
        st->native_quiet_checks = 0;
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }
    st->native_next_poll_ms = 0;
    if (!start_application(st, 1, 1, result)) cleanup_and_exit(st, 1);
}

static void begin_native_settings(struct sup_state *st, const char *kind) {
    if (!native_settings_tools_available(st)) {
        launcher_log(st, "weread: Native settings have no supported window-observation interface.\n");
        cleanup_and_exit(st, 1);
    }
    if (!release_display(st, false)) cleanup_and_exit(st, 1);

    char base_app[128] = { 0 }, base_view[128] = { 0 };
    bool have_app = query_lipc_str(st, "com.lab126.appmgrd", "activeApp", base_app, sizeof(base_app));
    bool have_view = query_lipc_str(st, "com.lab126.appmgrd", "activeView", base_view, sizeof(base_view));
    char *tree = malloc(MAX_WINDOW_OUTPUT);
    bool have_tree = tree && capture_xwininfo(tree, MAX_WINDOW_OUTPUT);
    if (!have_app || !have_view || !base_app[0] || !base_view[0] || !have_tree) {
        free(tree);
        if (!take_display(st, false) || !start_application(st, 1, 1, "failed")) {
            cleanup_and_exit(st, 1);
        }
        return;
    }
    record_xwininfo_baseline(st, tree);
    free(tree);

    int open_rc;
    if (strcmp(kind, "wifi") == 0) {
        const char *argv[] = {
            "lipc-set-prop", "-s", "com.lab126.pillow", "customDialog",
            "{\"name\":\"wifi_wizard_dialog\",\"clientParams\":{\"show\":true}}",
            NULL
        };
        open_rc = run_bounded_cmd(argv, CMD_TIMEOUT_MS, NULL, 0, NULL);
    } else {
        const char *argv[] = {
            "lipc-set-prop", "-s", "com.lab126.kppchromebar", "configurePillState",
            "openedByTap", NULL
        };
        open_rc = run_bounded_cmd(argv, CMD_TIMEOUT_MS, NULL, 0, NULL);
    }
    if (open_rc != 0) {
        launcher_log(st, "weread: Native window observation failed; native display and input ownership are preserved.\n");
        cleanup_and_exit(st, 1);
    }

    st->phase = PHASE_NATIVE;
    copy_str(st->native_kind, sizeof(st->native_kind), kind);
    copy_str(st->native_baseline_app, sizeof(st->native_baseline_app), base_app);
    copy_str(st->native_baseline_view, sizeof(st->native_baseline_view), base_view);
    st->native_sleeping = false;
    st->native_seen = false;
    st->native_open_checks = 100;
    st->native_quiet_checks = 0;
    st->native_query_errors = 0;
    st->native_nav_errors = 0;
    st->native_power_failures = 0;
    st->native_return_pending[0] = '\0';
    st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
}

static void tick_native_settings(struct sup_state *st) {
    if (st->phase != PHASE_NATIVE || st->native_sleeping) return;
    char *tree = malloc(MAX_WINDOW_OUTPUT);
    if (!tree) cleanup_and_exit(st, 1);
    if (!capture_xwininfo(tree, MAX_WINDOW_OUTPUT)) {
        free(tree);
        st->native_query_errors += 1;
        if (st->native_query_errors >= 3) {
            launcher_log(st, "weread: Native window observation failed; native display and input ownership are preserved.\n");
            cleanup_and_exit(st, 1);
        }
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }
    st->native_query_errors = 0;

    if (xwininfo_target_viewable(tree, st->native_kind)) {
        st->native_seen = true;
        st->native_quiet_checks = 0;
    }
    if (!st->native_seen) {
        st->native_open_checks -= 1;
        if (st->native_open_checks <= 0) {
            free(tree);
            launcher_log(st, "weread: Native window observation timed out; native ownership preserved.\n");
            cleanup_and_exit(st, 1);
        }
        free(tree);
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }

    bool closed = native_windows_are_closed(st, tree);
    free(tree);
    if (!closed) {
        st->native_quiet_checks = 0;
        st->native_nav_errors = 0;
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }

    char active_app[128] = { 0 }, active_view[128] = { 0 };
    if (query_lipc_str(st, "com.lab126.appmgrd", "activeApp", active_app, sizeof(active_app)) &&
        query_lipc_str(st, "com.lab126.appmgrd", "activeView", active_view, sizeof(active_view))) {
        st->native_nav_errors = 0;
    } else {
        st->native_nav_errors += 1;
        if (st->native_nav_errors >= 3) {
            launcher_log(st, "weread: Native window navigation query failed; native ownership preserved.\n");
            cleanup_and_exit(st, 1);
        }
        st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }

    if (strcmp(active_app, st->native_baseline_app) == 0 &&
        strcmp(active_view, st->native_baseline_view) == 0) {
        st->native_quiet_checks += 1;
        if (st->native_quiet_checks >= cfg_native_quiet_checks()) {
            char pstate[64] = { 0 };
            if (query_lipc_str(st, "com.lab126.powerd", "state", pstate, sizeof(pstate))) {
                if (strcmp(pstate, "active") == 0) {
                    st->native_power_failures = 0;
                    resume_from_native(st, "closed");
                    return;
                }
                copy_str(st->native_return_pending, sizeof(st->native_return_pending), "closed");
                st->native_sleeping = true;
                st->native_next_poll_ms = 0;
                return;
            }
            st->native_power_failures += 1;
            if (st->native_power_failures >= 3) {
                launcher_log(st, "weread: Native return power state is unavailable; native ownership is preserved.\n");
                cleanup_and_exit(st, 1);
            }
            st->native_quiet_checks = 0;
        }
    } else {
        st->native_quiet_checks = 0;
    }
    st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
}

static void cold_sleep_application(struct sup_state *st) {
    st->phase = PHASE_STOPPING;
    st->app_sleep_cover = false;

    if (marker_matches_app(st, "ordinary-exit")) {
        uint64_t deadline = kindle_monotonic_ms() + 1000ULL;
        while (st->runner_pid > 1 && kindle_monotonic_ms() < deadline) {
            int s = 0;
            if (waitpid(st->runner_pid, &s, WNOHANG) == st->runner_pid) {
                st->runner_pid = 0;
                st->runner_birth = 0;
                st->app_status = WIFEXITED(s) ? WEXITSTATUS(s) : 1;
                break;
            }
            kindle_sleep_ms(20);
        }
    }

    (void)stop_application(st);
    (void)release_display(st, false);

    if (marker_matches_app(st, "ordinary-exit")) {
        cleanup_and_exit(st, st->app_status);
    }
    if (marker_matches_app(st, "state-open")) {
        if (st->app_status != 0) cleanup_and_exit(st, st->app_status);
        if (!marker_matches_app(st, "resume-ready")) {
            launcher_log(st, "weread: The application did not acknowledge a saved sleep session.\n");
            cleanup_and_exit(st, 1);
        }
        st->sleep_resume_intent = 1;
        st->sleep_native_return_intent = 0;
        copy_str(st->sleep_native_return_result, sizeof(st->sleep_native_return_result), "closed");
        char req_kind[16];
        if (native_request_kind(st, req_kind)) {
            st->sleep_native_return_intent = 1;
            copy_str(st->sleep_native_return_result, sizeof(st->sleep_native_return_result), "failed");
        }
    } else {
        if (!marker_matches_app(st, "sleep-request")) {
            launcher_log(st, "weread: The initialization interruption has no matching sleep request.\n");
            cleanup_and_exit(st, 1);
        }
        if (st->app_status != 0 && st->app_status != 143) {
            cleanup_and_exit(st, st->app_status);
        }
        st->sleep_resume_intent = st->app_resume_intent;
        st->sleep_native_return_intent = st->app_native_return_intent;
        copy_str(st->sleep_native_return_result, sizeof(st->sleep_native_return_result),
                 st->app_native_return_result);
    }
    st->phase = PHASE_SLEEPING;
}

static bool resume_application(struct sup_state *st) {
    st->wake_pending = false;
    st->wake_next_probe_ms = 0;
    if (st->phase == PHASE_NATIVE) {
        st->native_sleeping = false;
        if (st->native_return_pending[0]) {
            char pending[16];
            copy_str(pending, sizeof(pending), st->native_return_pending);
            resume_from_native(st, pending);
        } else {
            st->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        }
        return true;
    }
    if (st->phase == PHASE_SUSPENDED) {
        if (resume_managed_application(st)) return true;
        launcher_log(st, "weread: Resident wake was not acknowledged; restoring native ownership before cold recovery.\n");
        cold_sleep_application(st);
    }
    if (!take_display(st, false)) return false;
    return start_application(st, st->sleep_resume_intent,
                             st->sleep_native_return_intent,
                             st->sleep_native_return_result);
}

/* -------------------------------------------------------------------------- */
/* Catalog notification & full cleanup                                        */
/* -------------------------------------------------------------------------- */

static bool catalog_notify_helper_is_current(const struct sup_state *st) {
    if (!is_lower_hex(st->catalog_sha256, 64)) return false;
    const char *root = cfg_catalog_root();
    size_t rlen = strlen(root);
    if (strncmp(st->catalog_helper, root, rlen) != 0 || st->catalog_helper[rlen] != '/') {
        return false;
    }
    const char *ver = st->catalog_helper + rlen + 1;
    if (strncmp(ver, "v1-", 3) != 0) return false;
    const char *slash = strchr(ver, '/');
    if (!slash || (size_t)(slash - (ver + 3)) != 64) return false;
    char ver_hex[65];
    memcpy(ver_hex, ver + 3, 64);
    ver_hex[64] = '\0';
    if (!is_lower_hex(ver_hex, 64)) return false;
    if (strcmp(slash + 1, "weread-catalog-client") != 0) return false;

    char dir_path[PATH_MAX];
    size_t dlen = (size_t)(slash - st->catalog_helper);
    if (dlen >= sizeof(dir_path)) return false;
    memcpy(dir_path, st->catalog_helper, dlen);
    dir_path[dlen] = '\0';

    struct stat s0, s1, s2;
    if (lstat(root, &s0) != 0 || lstat(dir_path, &s1) != 0 || lstat(st->catalog_helper, &s2) != 0) {
        return false;
    }
    if (!S_ISDIR(s0.st_mode) || !S_ISDIR(s1.st_mode) || !S_ISREG(s2.st_mode)) return false;
#ifndef WEREAD_LAUNCHER_TEST_FIXTURE
    if (s0.st_uid != 0 || s1.st_uid != 0 || s2.st_uid != 0) return false;
#endif
    if ((s0.st_mode & 07777) != 0755 || (s1.st_mode & 07777) != 0755 || (s2.st_mode & 07777) != 0755) {
        return false;
    }
    char actual[65];
    if (!sha256_file_hex(st->catalog_helper, actual)) return false;
    return strcmp(actual, st->catalog_sha256) == 0;
}

static void finish_catalog_notification(struct sup_state *st, bool owned) {
    if (!st->catalog_notify_pending) return;
    st->catalog_notify_pending = false;

    if (catalog_notify_helper_is_current(st)) {
        char reply[16];
        size_t n = 0;
        const char *argv[] = { st->catalog_helper, "--notify-protocol", NULL };
        if (run_bounded_cmd(argv, 5000ULL, reply, sizeof(reply), &n) == 0 &&
            n == 9 && memcmp(reply, "NOTIFIED\n", 9) == 0) {
            launcher_log(st, "weread: Catalog notification completed.\n");
            return;
        }
    }
    launcher_log(st, "weread: Catalog notification unavailable; using standard reindex recovery.\n");
    const char *doc = cfg_document_path();
    struct stat dst;
    if (lstat(doc, &dst) == 0 && S_ISREG(dst.st_mode)) {
        (void)utimensat(AT_FDCWD, doc, NULL, AT_SYMLINK_NOFOLLOW);
    }
    if (owned && !st->cleanup_failed) {
        (void)set_lipc_int(st, "com.lab126.scanner", "doFullScan", 1);
    }
}

static void remove_lock_directory_contents(const char *lock_dir) {
    DIR *d = opendir(lock_dir);
    if (!d) return;
    struct dirent *de;
    while ((de = readdir(d)) != NULL) {
        if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0) continue;
        char p[PATH_MAX];
        if (kindle_join_path(p, lock_dir, de->d_name)) {
            (void)unlink(p);
        }
    }
    closedir(d);
}

static void cleanup_and_exit(struct sup_state *st, int status) {
    signal(SIGTERM, SIG_IGN);
    signal(SIGINT, SIG_IGN);
    signal(SIGHUP, SIG_IGN);

    if (g_term_signal != 0) status = 128 + (int)g_term_signal;
    if (!st->lock_owned) {
        finish_catalog_notification(st, false);
        _exit(status);
    }
    if (st->cleanup_running) _exit(status);
    st->cleanup_running = true;
    st->cleanup_failed = false;

    close_fd_slot(&st->display_ready_fd);
    (void)stop_application(st);
    if (st->app_status != 0 && status == 0) status = st->app_status;
    if (!release_display(st, false)) st->cleanup_failed = true;
    if (!st->cleanup_failed) {
        finish_catalog_notification(st, true);
    } else if (st->catalog_notify_pending) {
        st->catalog_notify_pending = false;
        launcher_log(st, "weread: Catalog notification withheld because native recovery is unconfirmed.\n");
    }
    stop_power_observer(st);
    remove_lock_directory_contents(st->lock_dir);
    if (rmdir(st->lock_dir) == 0) {
        st->lock_owned = false;
    } else {
        st->cleanup_failed = true;
        launcher_log(st, "weread: Cleanup failed for launcher lock directory.\n");
    }
    close_fd_slot(&g_sig_pipe[0]);
    close_fd_slot(&g_sig_pipe[1]);
    if (st->cleanup_failed && status == 0) status = 1;
    _exit(status);
}

/* -------------------------------------------------------------------------- */
/* Event dispatch                                                             */
/* -------------------------------------------------------------------------- */

static void handle_power_event(struct sup_state *st, const char *member) {
    if (strcmp(member, "goingToScreenSaver") == 0) {
        st->sleep_generation += 1ULL;
        st->power_interrupt_epoch += 1ULL;
        st->wake_pending = false;
        st->wake_next_probe_ms = 0;
        if (st->phase == PHASE_RUNNING) {
            st->phase = PHASE_STOPPING;
            unlink_lock_file(st, "resume-ready");
            unlink_lock_file(st, "resume-ready.pending");
            unlink_lock_file(st, "managed-sleep-request");
            unlink_lock_file(st, "managed-sleep-ready");
            unlink_lock_file(st, "managed-cover-request");
            unlink_lock_file(st, "managed-cover-ready");
            unlink_lock_file(st, "managed-wake-request");
            unlink_lock_file(st, "managed-wake-ready");
            unlink_lock_file(st, "managed-native-epdc-mode");
            unlink_lock_file(st, "managed-native-portrait-calibration");

            char sreq[96];
            snprintf(sreq, sizeof(sreq), "%" PRIu64 ":%s", st->app_generation, st->nonce);
            (void)kindle_write_record_atomic(st->lock_dir, "sleep-request", sreq);

            if (attempt_managed_sleep(st)) {
                if (!st->app_sleep_cover) {
                    if (!release_display(st, true)) {
                        launcher_log(st, "weread: Failed to release display after managed sleep capture.\n");
                        cleanup_and_exit(st, 1);
                    }
                }
            } else {
                cold_sleep_application(st);
            }
        } else if (st->phase == PHASE_NATIVE) {
            st->native_sleeping = true;
            st->native_next_poll_ms = 0;
        }
    } else if (strcmp(member, "outOfScreenSaver") == 0) {
        bool wakeable = (st->phase == PHASE_SLEEPING || st->phase == PHASE_SUSPENDED ||
                         (st->phase == PHASE_NATIVE && st->native_sleeping));
        if (wakeable && !st->wake_pending) {
            st->wake_pending = true;
            st->wake_probes_remaining = 3;
            if (st->phase == PHASE_SUSPENDED && st->app_sleep_cover &&
                !has_queued_power_interrupt(st)) {
                char pstate[64];
                if (query_lipc_str(st, "com.lab126.powerd", "state", pstate, sizeof(pstate)) &&
                    strcmp(pstate, "active") == 0 && !has_queued_power_interrupt(st)) {
                    if (!resume_application(st)) cleanup_and_exit(st, 1);
                    return;
                }
            }
            st->wake_next_probe_ms = kindle_monotonic_ms() + cfg_wake_poll_ms(true);
        }
    } else if (strcmp(member, "exitingScreenSaver") == 0) {
        bool wakeable = (st->phase == PHASE_SLEEPING || st->phase == PHASE_SUSPENDED ||
                         (st->phase == PHASE_NATIVE && st->native_sleeping));
        if (wakeable && st->wake_pending) {
            if (!resume_application(st)) cleanup_and_exit(st, 1);
        }
    } else if (strcmp(member, "usbConfigured") == 0) {
        st->power_interrupt_epoch += 1ULL;
        cleanup_and_exit(st, 143);
    }
}

static void handle_lipc_stream(struct sup_state *st) {
    for (;;) {
        size_t avail = sizeof(st->lipc_buf) - 1 - st->lipc_len;
        if (avail == 0) {
            st->lipc_len = 0;
            avail = sizeof(st->lipc_buf) - 1;
        }
        ssize_t n = read(st->lipc_fd, st->lipc_buf + st->lipc_len, avail);
        if (n > 0) {
            st->lipc_len += (size_t)n;
            st->lipc_buf[st->lipc_len] = '\0';
            char *start = st->lipc_buf;
            char *nl;
            while ((nl = strchr(start, '\n')) != NULL) {
                *nl = '\0';
                char *sp = start;
                while (*sp && !isspace((unsigned char)*sp)) ++sp;
                *sp = '\0';
                if (*start) handle_power_event(st, start);
                start = nl + 1;
            }
            size_t rem = strlen(start);
            memmove(st->lipc_buf, start, rem);
            st->lipc_len = rem;
        } else if (n == 0) {
            launcher_log(st, "weread: Power event observation ended unexpectedly.\n");
            cleanup_and_exit(st, 1);
        } else if (errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
}

static void handle_sigchld(struct sup_state *st) {
    for (;;) {
        int status = 0;
        pid_t pid = waitpid(-1, &status, WNOHANG);
        if (pid <= 0) break;
        if (pid == st->runner_pid) {
            st->runner_pid = 0;
            st->runner_birth = 0;
            st->app_pid = 0;
            st->app_birth = 0;
            close_fd_slot(&st->runner_info_fd);
            st->app_status = WIFEXITED(status) ? WEXITSTATUS(status)
                             : (WIFSIGNALED(status) ? 128 + WTERMSIG(status) : 1);
            if (st->phase == PHASE_RUNNING || st->phase == PHASE_PREWARMING ||
                st->phase == PHASE_SUSPENDED) {
                if (marker_matches_app(st, "ordinary-exit")) {
                    cleanup_and_exit(st, st->app_status);
                }
                char req_kind[16];
                if (native_request_kind(st, req_kind)) {
                    if (st->app_status != 0) cleanup_and_exit(st, st->app_status);
                    if (!marker_matches_app(st, "state-open")) {
                        launcher_log(st, "weread: The native settings request has no initialized application state.\n");
                        cleanup_and_exit(st, 1);
                    }
                    if (!marker_matches_app(st, "resume-ready")) {
                        launcher_log(st, "weread: The application did not acknowledge a saved native return session.\n");
                        cleanup_and_exit(st, 1);
                    }
                    begin_native_settings(st, req_kind);
                } else {
                    cleanup_and_exit(st, st->app_status);
                }
            }
        } else if (pid == st->fg_pid) {
            st->fg_pid = 0;
            st->fg_birth = 0;
            launcher_log(st, "weread: The retained frame helper exited; restoring native ownership.\n");
            cleanup_and_exit(st, 1);
        } else if (pid == st->lipc_pid) {
            st->lipc_pid = 0;
            st->lipc_birth = 0;
            launcher_log(st, "weread: Power event observation ended unexpectedly.\n");
            cleanup_and_exit(st, 1);
        }
    }
}

/* -------------------------------------------------------------------------- */
/* Pre-flight validation & supervisor main                                    */
/* -------------------------------------------------------------------------- */

static bool read_single_line_file(const char *path, char *out, size_t cap, bool *has_extra) {
    if (has_extra) *has_extra = false;
    char ro_path[PATH_MAX];
    if (!kindle_resolve_readonly_us_path(path, ro_path)) return false;
    FILE *f = fopen(ro_path, "r");
    if (!f) return false;
    if (!fgets(out, (int)cap, f)) {
        fclose(f);
        return false;
    }
    size_t len = strlen(out);
    while (len > 0 && (out[len - 1] == '\n' || out[len - 1] == '\r')) out[--len] = '\0';
    if (has_extra) {
        char extra[8];
        if (fgets(extra, sizeof(extra), f) != NULL) *has_extra = true;
    }
    fclose(f);
    return len > 0;
}

static bool preflight_validate(struct sup_state *st) {
    const char *home = getenv("WEREAD_HOME");
    if (!home || !*home) home = DEFAULT_WEREAD_HOME;
    if (home[0] != '/') {
        launcher_log(st, "weread: WEREAD_HOME must be an absolute path.\n");
        return false;
    }
    if (snprintf(st->home, sizeof(st->home), "%s", home) >= (int)sizeof(st->home) ||
        !kindle_join_path(st->app_dir, st->home, "app") ||
        !kindle_join_path(st->data_dir, st->home, "data")) {
        return false;
    }
    const char *cache = getenv("WEREAD_CACHE_DIR");
    if (!cache || !*cache) cache = DEFAULT_CACHE_DIR;
    snprintf(st->cache_dir, sizeof(st->cache_dir), "%s", cache);
    snprintf(st->lock_dir, sizeof(st->lock_dir), "%s", cfg_lock_dir());

    char exe_path[PATH_MAX];
    if (!kindle_join_path(exe_path, st->app_dir, "weread") ||
        !kindle_hp_is_fuse_executable(exe_path)) {
        launcher_log(st, "weread: The application executable is missing.\n");
        return false;
    }

    char profile_path[PATH_MAX], allowlist_path[PATH_MAX];
    if (!kindle_join_path(profile_path, st->data_dir, "device-profile") ||
        !read_single_line_file(profile_path, st->profile, sizeof(st->profile), NULL)) {
        launcher_log(st, "weread: Configure data/device-profile before launching.\n");
        return false;
    }
    if (strcmp(st->profile, "pw5") != 0 && strcmp(st->profile, "pw6") != 0 &&
        strcmp(st->profile, "scribe") != 0 && strcmp(st->profile, "scribe2025") != 0) {
        launcher_log(st, "weread: Unknown configured device profile.\n");
        return false;
    }

    if (!kindle_parse_prettyversion_file(cfg_prettyversion(), st->firmware, sizeof(st->firmware))) {
        launcher_log(st, "weread: Kindle firmware information is unavailable.\n");
        return false;
    }

    if (!kindle_join_path(allowlist_path, st->data_dir, "device-allowlist")) return false;
    char ro_allowlist[PATH_MAX];
    if (!kindle_resolve_readonly_us_path(allowlist_path, ro_allowlist)) {
        launcher_log(st, "weread: Configure data/device-allowlist before launching.\n");
        return false;
    }
    int afd = open(ro_allowlist, O_RDONLY | O_CLOEXEC);
    if (afd < 0) {
        launcher_log(st, "weread: Configure data/device-allowlist before launching.\n");
        return false;
    }
    close(afd);
    if (!kindle_check_allowlist_file(ro_allowlist, st->profile, st->firmware)) {
        launcher_log(st, "weread: The configured profile/firmware combination has not been accepted: %s %s.\n",
                     st->profile, st->firmware);
        return false;
    }

    setenv("WEREAD_HOME", st->home, 1);
    setenv("WEREAD_APPROVED_PROFILE", st->profile, 1);
    setenv("WEREAD_APPROVED_FIRMWARE", st->firmware, 1);
    const char *disp = getenv("DISPLAY");
    if (!disp || !*disp) setenv("DISPLAY", ":0.0", 1);

    unsetenv("WEREAD_EXPERIMENTAL_DISPLAY");
    char exp_path[PATH_MAX];
    if (kindle_join_path(exp_path, st->data_dir, "experimental-display")) {
        struct stat est;
        if (lstat(exp_path, &est) == 0) {
            bool extra = false;
            if (!read_single_line_file(exp_path, st->experimental_display,
                                       sizeof(st->experimental_display), &extra) || extra) {
                launcher_log(st, "weread: Unknown experimental display specification.\n");
                return false;
            }
            if (strcmp(st->experimental_display, "pw6-5201-emulator") != 0) {
                launcher_log(st, "weread: Unknown experimental display specification.\n");
                return false;
            }
            if (strcmp(st->profile, "pw6") != 0 || strcmp(st->firmware, "5.20.1") != 0) {
                launcher_log(st, "weread: The experimental display requires pw6 firmware 5.20.1.\n");
                return false;
            }
            st->has_experimental_display = true;
            setenv("WEREAD_EXPERIMENTAL_DISPLAY", st->experimental_display, 1);
        }
    }

    bool allow_reg_fb = false;
    const char *fb_path = cfg_fb_path(&allow_reg_fb);
    struct stat fbst;
    if (stat(fb_path, &fbst) != 0 || (!S_ISCHR(fbst.st_mode) && !(allow_reg_fb && S_ISREG(fbst.st_mode)))) {
        launcher_log(st, "weread: The framebuffer is unavailable.\n");
        return false;
    }
    if (access(fb_path, R_OK | W_OK) != 0) {
        launcher_log(st, "weread: Framebuffer read/write access is required.\n");
        return false;
    }

    char logs_dir[PATH_MAX], fonts_dir[PATH_MAX];
    if (!kindle_join_path(logs_dir, st->data_dir, "logs") ||
        !kindle_join_path(fonts_dir, st->data_dir, "fonts") ||
        !kindle_mkdir_p(logs_dir, 0700) ||
        !kindle_mkdir_p(fonts_dir, 0700)) {
        return false;
    }
    return true;
}

static int run_detached_supervisor(struct sup_state *st, bool managed_logs) {
    if (!make_pipe_cloexec(g_sig_pipe, true, true)) return 1;

    signal(SIGPIPE, SIG_IGN);
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = main_sig_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGCHLD, &sa, NULL);

    /* Acquire lock with terminal signals blocked so mkdir cannot orphan the directory. */
    sigset_t term_mask, old_mask;
    sigemptyset(&term_mask);
    sigaddset(&term_mask, SIGTERM);
    sigaddset(&term_mask, SIGINT);
    sigaddset(&term_mask, SIGHUP);
    sigprocmask(SIG_BLOCK, &term_mask, &old_mask);
    bool locked = (mkdir(st->lock_dir, 0700) == 0);
    if (locked) st->lock_owned = true;
    sigprocmask(SIG_SETMASK, &old_mask, NULL);

    if (!locked) {
        launcher_log(st, "weread: Another launcher owns the display lock.\n");
        finish_catalog_notification(st, false);
        return 1;
    }
    if (g_term_signal != 0) cleanup_and_exit(st, 128 + (int)g_term_signal);

    if (managed_logs) {
        if (kindle_join_path(st->log_path, st->data_dir, "logs/launcher.log")) {
            int lfd = open(st->log_path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
            if (lfd >= 0) {
                (void)dup2(lfd, STDOUT_FILENO);
                (void)dup2(lfd, STDERR_FILENO);
                close(lfd);
                st->managed_logs_active = true;
            }
        }
    }

    st->master_pid = getpid();
    struct kindle_proc_info self_info;
    if (!kindle_read_proc_info(st->master_pid, &self_info)) {
        launcher_log(st, "weread: Could not read supervisor process identity.\n");
        cleanup_and_exit(st, 1);
    }
    st->master_birth = self_info.birth;

    char pid_str[32];
    snprintf(pid_str, sizeof(pid_str), "%ld", (long)st->master_pid);
    if (!kindle_write_record_atomic(st->lock_dir, "pid", pid_str) ||
        !generate_nonce(st->nonce) ||
        !kindle_write_record_atomic(st->lock_dir, "nonce", st->nonce)) {
        launcher_log(st, "weread: Failed to initialize lock records.\n");
        cleanup_and_exit(st, 1);
    }

    launcher_mark(st, "lock_acquired");

    /* Cold-start parallel pipeline:
     * 1. Immediately spawn `runner -> weread` with WEREAD_DISPLAY_READY_WAIT=1.
     * 2. Connect D-Bus powerd observer (~2 ms) while `weread` prewarms.
     * 3. Take display (frame-guard + in-process D-Bus snapshot in parallel -> statusbar -> awesome).
     * 4. Grant display readiness barrier so `weread` paints the first frame immediately. */
    if (!prewarm_application(st, 0)) {
        launcher_log(st, "weread: Application pre-display startup failed before display takeover.\n");
        cleanup_and_exit(st, 1);
    }
    launcher_mark(st, "prewarm_spawned");
    if (!start_power_observer(st)) {
        launcher_log(st, "weread: Power event observation is required.\n");
        cleanup_and_exit(st, 1);
    }
    launcher_mark(st, "dbus_ready");
    if (!take_display(st, true)) {
        launcher_log(st, "weread: Display takeover failed.\n");
        cleanup_and_exit(st, 1);
    }
    if (!grant_application_display(st)) {
        launcher_log(st, "weread: The application exited before display ownership was ready.\n");
        cleanup_and_exit(st, 1);
    }

    /* Steady-state event loop */
    for (;;) {
        if (g_term_signal != 0) cleanup_and_exit(st, 128 + (int)g_term_signal);

        /* Drain any D-Bus signals queued during synchronous queries. */
        while (st->use_dbus && st->dbus.sig_count > 0) {
            struct kindle_dbus_signal sig;
            int r = kindle_dbus_poll_signal(&st->dbus, 0, &sig);
            if (r == 1) {
                if (strcmp(sig.interface, "com.lab126.powerd") == 0) {
                    handle_power_event(st, sig.member);
                }
            } else if (r < 0) {
                launcher_log(st, "weread: Power event observation ended unexpectedly.\n");
                cleanup_and_exit(st, 1);
            } else {
                break;
            }
        }

        struct pollfd pfds[4];
        nfds_t nfds = 0;
        int idx_sig = -1, idx_power = -1, idx_fg = -1, idx_rinfo = -1;

        idx_sig = (int)nfds;
        pfds[nfds++] = (struct pollfd){ .fd = g_sig_pipe[0], .events = POLLIN, .revents = 0 };

        int power_fd = st->use_dbus ? st->dbus.fd : st->lipc_fd;
        if (power_fd >= 0) {
            idx_power = (int)nfds;
            pfds[nfds++] = (struct pollfd){ .fd = power_fd, .events = POLLIN, .revents = 0 };
        }
        if (st->fg_life_fd >= 0) {
            idx_fg = (int)nfds;
            pfds[nfds++] = (struct pollfd){ .fd = st->fg_life_fd, .events = POLLIN, .revents = 0 };
        }
        if (st->runner_info_fd >= 0) {
            idx_rinfo = (int)nfds;
            pfds[nfds++] = (struct pollfd){ .fd = st->runner_info_fd, .events = POLLIN, .revents = 0 };
        }

        int timeout_ms = -1;
        uint64_t next_deadline = 0;
        if (st->wake_pending && st->wake_next_probe_ms > 0) {
            next_deadline = st->wake_next_probe_ms;
        }
        if (st->phase == PHASE_NATIVE && !st->native_sleeping && st->native_next_poll_ms > 0) {
            if (next_deadline == 0 || st->native_next_poll_ms < next_deadline) {
                next_deadline = st->native_next_poll_ms;
            }
        }
        if (next_deadline > 0) {
            uint64_t now = kindle_monotonic_ms();
            if (now >= next_deadline) timeout_ms = 0;
            else {
                uint64_t diff = next_deadline - now;
                timeout_ms = (diff > 60000ULL) ? 60000 : (int)diff;
            }
        }

        int pr = poll(pfds, nfds, timeout_ms);
        if (pr < 0 && errno != EINTR) cleanup_and_exit(st, 1);

        if (idx_rinfo >= 0 && (pfds[idx_rinfo].revents & (POLLIN | POLLHUP))) {
            drain_runner_info(st);
        }

        if (idx_sig >= 0 && (pfds[idx_sig].revents & POLLIN)) {
            unsigned char sigs[64];
            bool saw_chld = false;
            for (;;) {
                ssize_t n = read(g_sig_pipe[0], sigs, sizeof(sigs));
                if (n <= 0) break;
                for (ssize_t i = 0; i < n; ++i) {
                    if (sigs[i] == SIGCHLD) saw_chld = true;
                }
            }
            if (g_term_signal != 0) cleanup_and_exit(st, 128 + (int)g_term_signal);
            if (saw_chld) handle_sigchld(st);
        }

        if (idx_fg >= 0 && (pfds[idx_fg].revents & (POLLHUP | POLLERR))) {
            launcher_log(st, "weread: The retained frame helper exited; restoring native ownership.\n");
            cleanup_and_exit(st, 1);
        }

        if (idx_power >= 0 && (pfds[idx_power].revents & (POLLIN | POLLHUP | POLLERR))) {
            if (st->use_dbus) {
                struct kindle_dbus_signal sig;
                int r = kindle_dbus_poll_signal(&st->dbus, 0, &sig);
                if (r == 1) {
                    if (strcmp(sig.interface, "com.lab126.powerd") == 0) {
                        handle_power_event(st, sig.member);
                    }
                } else if (r < 0) {
                    launcher_log(st, "weread: Power event observation ended unexpectedly.\n");
                    cleanup_and_exit(st, 1);
                }
            } else {
                handle_lipc_stream(st);
            }
        }

        if (st->wake_pending && st->wake_next_probe_ms > 0 &&
            kindle_monotonic_ms() >= st->wake_next_probe_ms) {
            char pstate[64];
            if (query_lipc_str(st, "com.lab126.powerd", "state", pstate, sizeof(pstate)) &&
                strcmp(pstate, "active") == 0) {
                if (!resume_application(st)) cleanup_and_exit(st, 1);
            } else {
                if (st->wake_probes_remaining > 0) {
                    st->wake_probes_remaining -= 1;
                    if (st->wake_probes_remaining == 0) {
                        if (st->app_sleep_cover) {
                            launcher_log(st, "weread: Custom sleep wake did not confirm an active power state.\n");
                            cleanup_and_exit(st, 1);
                        }
                        launcher_log(st, "weread: Waiting for native unlock or screen-saver dismissal.\n");
                    }
                }
                st->wake_next_probe_ms = kindle_monotonic_ms() +
                    cfg_wake_poll_ms(st->wake_probes_remaining > 0);
            }
        }

        if (st->phase == PHASE_NATIVE && !st->native_sleeping &&
            st->native_next_poll_ms > 0 && kindle_monotonic_ms() >= st->native_next_poll_ms) {
            tick_native_settings(st);
        }
    }
}

int weread_supervisor_main(int argc, char **argv) {
    umask(0077);

    struct sup_state st;
    memset(&st, 0, sizeof(st));
    st.runner_info_fd = -1;
    st.display_ready_fd = -1;
    st.fg_cmd_fd = -1;
    st.fg_life_fd = -1;
    st.dbus.fd = -1;
    st.lipc_fd = -1;
    kindle_wm_list_init(&st.wm_list);
    const char *timing_env = getenv("WEREAD_LAUNCHER_TIMING");
    st.timing_enabled = (timing_env && strcmp(timing_env, "1") == 0);
    launcher_mark(&st, "enter");

    bool is_library = false;
    bool is_detached = false;
    bool managed_logs = false;

    if (argc == 2 && strcmp(argv[1], "--library") == 0) {
        is_library = true;
    } else if (argc == 2 && strcmp(argv[1], "--library-catalog-worker") == 0) {
        is_detached = true;
        managed_logs = true;
    } else if (argc >= 2 && strcmp(argv[1], "--detached") == 0) {
        is_detached = true;
        if (argc == 3 && strcmp(argv[2], "--managed-logs") == 0) {
            managed_logs = true;
        } else if (argc != 2) {
            fprintf(stderr, "weread: unsupported detached argument: %s\n", argv[2]);
            return 64;
        }
    } else {
        fprintf(stderr, "weread: unsupported supervisor arguments\n");
        return 64;
    }

    if (argc == 2 &&
        (strcmp(argv[1], "--library") == 0 || strcmp(argv[1], "--library-catalog-worker") == 0)) {
        const char *h = getenv("WEREAD_CATALOG_NOTIFY_HELPER");
        const char *s = getenv("WEREAD_CATALOG_NOTIFY_SHA256");
        if (h && *h && s && *s && strlen(h) < sizeof(st.catalog_helper) && strlen(s) == 64) {
            snprintf(st.catalog_helper, sizeof(st.catalog_helper), "%s", h);
            snprintf(st.catalog_sha256, sizeof(st.catalog_sha256), "%s", s);
            st.catalog_notify_pending = true;
        }
    }
    unsetenv("WEREAD_CATALOG_NOTIFY_HELPER");
    unsetenv("WEREAD_CATALOG_NOTIFY_SHA256");

    if (!preflight_validate(&st)) {
        finish_catalog_notification(&st, false);
        return 1;
    }
    launcher_mark(&st, "preflight_ok");

    if (is_detached) {
        return run_detached_supervisor(&st, managed_logs);
    }

    /* `--library` mode: spawn detached session worker, wait for completion, and
     * forward HUP/INT/TERM safely to the direct worker child. */
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = library_sig_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);

    char last_log[PATH_MAX];
    if (!kindle_join_path(last_log, st.data_dir, "logs/last-launch.log")) {
        finish_catalog_notification(&st, false);
        return 1;
    }

    pid_t worker = fork();
    if (worker < 0) {
        finish_catalog_notification(&st, false);
        return 1;
    }
    if (worker == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        (void)setsid();
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            if (devnull > 2) close(devnull);
        }
        int logfd = open(last_log, O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (logfd >= 0) {
            (void)dup2(logfd, STDOUT_FILENO);
            (void)dup2(logfd, STDERR_FILENO);
            if (logfd > 2) close(logfd);
        }
        _exit(run_detached_supervisor(&st, true));
    }

    /* The independent detached worker now owns catalog completion. */
    st.catalog_notify_pending = false;

    struct kindle_proc_info winfo;
    uint64_t worker_birth = kindle_read_proc_info(worker, &winfo) ? winfo.birth : 0;
    pid_t self_pid = getpid();
    bool term_forwarded = false;
    int status = 0;

    for (;;) {
        if (g_library_signal != 0 && !term_forwarded) {
            term_forwarded = true;
            if (worker_birth == 0 || kindle_pid_alive_with_birth(worker, worker_birth)) {
                (void)kindle_signal_owned_child(worker, self_pid, SIGTERM);
            }
        }
        pid_t w = waitpid(worker, &status, 0);
        if (w == worker) break;
        if (w < 0 && errno == EINTR) continue;
        return 1;
    }

    if (is_library && g_library_signal != 0) return 128 + (int)g_library_signal;
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}
