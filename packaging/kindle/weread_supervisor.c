/* Static C11 WeRead Kindle supervisor built on `kindle_supervisor_runner`.
 *
 * Delegates lock acquisition, D-Bus powerd observation, startup snapshot,
 * 1-hop child supervision, display-ready barrier, and cooperative managed
 * sleep/wake to `kindle_supervisor_run()`. Keeps WeRead-specific preflight,
 * `--library` detached mode, `weread-frame-guard` (`capture`/`align`), and
 * `PHASE_NATIVE` (Wi-Fi / Quick Settings handoff) in extension hooks.
 */
#define _GNU_SOURCE

#include "weread_supervisor.h"
#include "kindle_hot_pages.h"
#include "kindle_supervisor_runner.h"

#include <ctype.h>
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
#include <sys/wait.h>
#include <unistd.h>

#define DEFAULT_WEREAD_HOME "/mnt/us/weread"
#define DEFAULT_CACHE_DIR "/var/local/weread-app-cache"
#define DEFAULT_LOCK_DIR "/tmp/weread-launcher.lock"
#define DEFAULT_PRETTYVERSION "/etc/prettyversion.txt"
#define FRAME_GUARD_READY_TIMEOUT_MS 5000ULL
#define CMD_TIMEOUT_MS 3000ULL
#define MAX_WINDOW_OUTPUT (128U * 1024U)
#define NATIVE_MAX_BASELINE_WIDS 256U

struct weread_sup_hooks {
    char home[PATH_MAX];
    char app_dir[PATH_MAX];
    char data_dir[PATH_MAX];
    char cache_dir[PATH_MAX];
    char lock_dir[PATH_MAX];
    char profile[32];
    char firmware[64];
    bool has_experimental_display;

    /* weread-frame-guard state */
    pid_t fg_pid;
    uint64_t fg_birth;
    int fg_cmd_fd;
    int fg_life_fd;
    uint32_t fg_sequence;
    char fg_window[32];
    bool fg_captured;

    /* PHASE_NATIVE (Wi-Fi / Quick Settings) state */
    bool native_active;
    bool native_launched;
    bool native_seen;
    char native_kind[16];
    char native_baseline_app[128];
    char native_baseline_view[128];
    char native_baseline_wids[NATIVE_MAX_BASELINE_WIDS][20];
    size_t native_baseline_wid_count;
    int native_open_checks;
    int native_quiet_checks;
    int native_query_errors;
    int native_nav_errors;
    uint64_t native_next_poll_ms;
};

static volatile sig_atomic_t g_library_signal = 0;

static void library_sig_handler(int signo) {
    if (g_library_signal == 0) g_library_signal = signo;
}

static void copy_str(char *dst, size_t cap, const char *src) {
    if (cap == 0) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strlen(src);
    if (n >= cap) n = cap - 1;
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static void close_fd_slot(int *fd) {
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

static bool make_pipe_cloexec(int fds[2], bool nonblock_rd) {
    if (pipe(fds) != 0) return false;
    for (int i = 0; i < 2; ++i) {
        int fdfl = fcntl(fds[i], F_GETFD, 0);
        if (fdfl >= 0) (void)fcntl(fds[i], F_SETFD, fdfl | FD_CLOEXEC);
    }
    if (nonblock_rd) {
        int fl = fcntl(fds[0], F_GETFL, 0);
        if (fl >= 0) (void)fcntl(fds[0], F_SETFL, fl | O_NONBLOCK);
    }
    return true;
}

static const char *cfg_lock_dir(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_LOCK_DIR");
    if (v && v[0] == '/') return v;
#endif
    const char *e = getenv("WEREAD_LOCK_DIR");
    return (e && e[0] == '/') ? e : DEFAULT_LOCK_DIR;
}

static const char *cfg_prettyversion(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_PRETTYVERSION");
    if (v && v[0] == '/') return v;
#endif
    return DEFAULT_PRETTYVERSION;
}

static const char *cfg_fb_path(bool *allow_regular) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_FB_PATH");
    if (v && v[0] == '/') {
        if (allow_regular) *allow_regular = true;
        return v;
    }
#endif
    if (allow_regular) *allow_regular = false;
    return "/dev/fb0";
}

static uint64_t cfg_native_poll_ms(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_NATIVE_POLL_MS");
    if (v && *v) {
        uint64_t parsed = 0;
        if (kindle_parse_u64_strict(v, strlen(v), &parsed) && parsed >= 10 && parsed <= 5000) {
            return parsed;
        }
    }
#endif
    return 150ULL;
}

static int cfg_native_quiet_checks(void) {
#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *v = getenv("WEREAD_TEST_NATIVE_QUIET_CHECKS");
    if (v && *v) {
        uint64_t parsed = 0;
        if (kindle_parse_u64_strict(v, strlen(v), &parsed) && parsed >= 1 && parsed <= 20) {
            return (int)parsed;
        }
    }
#endif
    return 3;
}

static bool read_single_line_file(const char *path, char *out, size_t cap, bool *has_extra) {
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return false;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return false;
    }
    char buf[256];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return false;
    buf[n] = '\0';
    char *nl = strchr(buf, '\n');
    if (nl) {
        *nl = '\0';
        if (has_extra) *has_extra = (nl[1] != '\0');
    } else if (has_extra) {
        *has_extra = false;
    }
    size_t len = strlen(buf);
    while (len > 0 && (buf[len - 1] == '\r' || buf[len - 1] == ' ' || buf[len - 1] == '\t')) {
        buf[--len] = '\0';
    }
    if (len == 0 || len >= cap) return false;
    memcpy(out, buf, len + 1);
    return true;
}

static bool find_in_path(const char *cmd, char out[PATH_MAX]) {
    if (!cmd || !*cmd) return false;
    if (strchr(cmd, '/')) {
        if (access(cmd, X_OK) == 0) {
            copy_str(out, PATH_MAX, cmd);
            return true;
        }
        return false;
    }
    const char *path = getenv("PATH");
    if (!path || !*path) path = "/usr/bin:/bin:/usr/sbin:/sbin";
    const char *p = path;
    while (*p) {
        const char *colon = strchr(p, ':');
        size_t dlen = colon ? (size_t)(colon - p) : strlen(p);
        if (dlen > 0 && dlen + 1 + strlen(cmd) < PATH_MAX) {
            memcpy(out, p, dlen);
            out[dlen] = '/';
            strcpy(out + dlen + 1, cmd);
            if (access(out, X_OK) == 0) return true;
        }
        if (!colon) break;
        p = colon + 1;
    }
    return false;
}

static int run_bounded_cmd(const char *const argv[], uint64_t timeout_ms,
                           char *out, size_t out_cap) {
    char exe[PATH_MAX];
    if (!find_in_path(argv[0], exe)) return -1;

    int pipefd[2] = { -1, -1 };
    if (out && out_cap > 0) {
        if (!make_pipe_cloexec(pipefd, true)) return -1;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close_fd_slot(&pipefd[0]);
        close_fd_slot(&pipefd[1]);
        return -1;
    }
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            (void)dup2(devnull, STDERR_FILENO);
            if (pipefd[1] < 0) (void)dup2(devnull, STDOUT_FILENO);
            if (devnull > 2) close(devnull);
        }
        if (pipefd[1] >= 0) {
            (void)dup2(pipefd[1], STDOUT_FILENO);
            close(pipefd[0]);
            close(pipefd[1]);
        }
        execv(exe, (char *const *)argv);
        _exit(127);
    }
    close_fd_slot(&pipefd[1]);

    size_t total = 0;
    if (out && out_cap > 0) out[0] = '\0';
    uint64_t deadline = kindle_monotonic_ms() + timeout_ms;
    int status = 0;
    bool reaped = false;

    while (kindle_monotonic_ms() < deadline) {
        if (pipefd[0] >= 0) {
            char tmp[1024];
            for (;;) {
                ssize_t n = read(pipefd[0], tmp, sizeof(tmp));
                if (n > 0) {
                    if (out && total + 1 < out_cap) {
                        size_t take = (size_t)n;
                        if (total + take >= out_cap) take = out_cap - 1 - total;
                        memcpy(out + total, tmp, take);
                        total += take;
                        out[total] = '\0';
                    }
                } else if (n == 0) {
                    close_fd_slot(&pipefd[0]);
                    break;
                } else {
                    break;
                }
            }
        }
        pid_t w = waitpid(pid, &status, WNOHANG);
        if (w == pid) {
            reaped = true;
            break;
        }
        kindle_sleep_ms(10);
    }

    if (!reaped) {
        (void)kill(pid, SIGKILL);
        (void)waitpid(pid, &status, 0);
        close_fd_slot(&pipefd[0]);
        return -1;
    }
    if (pipefd[0] >= 0) {
        char tmp[1024];
        for (;;) {
            ssize_t n = read(pipefd[0], tmp, sizeof(tmp));
            if (n <= 0) break;
            if (out && total + 1 < out_cap) {
                size_t take = (size_t)n;
                if (total + take >= out_cap) take = out_cap - 1 - total;
                memcpy(out + total, tmp, take);
                total += take;
                out[total] = '\0';
            }
        }
        close_fd_slot(&pipefd[0]);
    }
    return (WIFEXITED(status)) ? WEXITSTATUS(status) : -1;
}

static bool query_lipc_str(struct kindle_supervisor_ctx *ctx,
                           const char *service, const char *prop,
                           char *out, size_t out_cap) {
    struct kindle_dbus_client *dbus = kindle_power_observer_dbus(&ctx->power_obs);
    if (dbus) {
        if (kindle_dbus_lipc_get_string(dbus, service, prop, true,
                                        kindle_monotonic_ms() + 1000U,
                                        out, out_cap, NULL)) {
            return true;
        }
    }
    const char *argv[] = { "lipc-get-prop", service, prop, NULL };
    if (run_bounded_cmd(argv, CMD_TIMEOUT_MS, out, out_cap) != 0) return false;
    size_t len = strlen(out);
    while (len > 0 && (out[len - 1] == '\n' || out[len - 1] == '\r')) out[--len] = '\0';
    return true;
}

/* --- weread-frame-guard lifecycle --- */

static bool frame_guard_is_current(const struct weread_sup_hooks *h,
                                   const struct kindle_supervisor_ctx *ctx) {
    if (h->fg_pid <= 1 || h->fg_birth == 0 || h->fg_cmd_fd < 0) return false;
    struct kindle_proc_info info;
    return kindle_read_proc_info(h->fg_pid, &info) &&
           info.birth == h->fg_birth &&
           info.ppid == ctx->supervisor_pid &&
           info.state != 'Z' && info.state != 'X';
}

static bool frame_guard_ready_matches(const struct kindle_supervisor_ctx *ctx,
                                      const struct weread_sup_hooks *h,
                                      uint32_t seq, uint64_t gen) {
    char expected[160], buf[192];
    snprintf(expected, sizeof(expected), "%" PRIu32 ":%" PRIu64 ":%s:%ld:%" PRIu64,
             seq, gen, ctx->nonce, (long)h->fg_pid, h->fg_birth);
    return kindle_private_dir_read_trimmed(&ctx->pdir, "frame-guard-ready",
                                           buf, sizeof(buf)) &&
           strcmp(buf, expected) == 0;
}

static bool capture_frame_guard_window(struct weread_sup_hooks *h,
                                       const struct kindle_supervisor_ctx *ctx) {
    char buf[192], prefix[160];
    if (!kindle_private_dir_read_trimmed(&ctx->pdir, "frame-guard-window",
                                         buf, sizeof(buf))) {
        return false;
    }
    snprintf(prefix, sizeof(prefix), "%s:%ld:%" PRIu64 ":",
             ctx->nonce, (long)h->fg_pid, h->fg_birth);
    size_t plen = strlen(prefix);
    if (strncmp(buf, prefix, plen) != 0) return false;
    const char *wid = buf + plen;
    if (!wid[0] || strlen(wid) >= sizeof(h->fg_window)) return false;
    copy_str(h->fg_window, sizeof(h->fg_window), wid);
    return true;
}

static bool launch_frame_guard(struct weread_sup_hooks *h,
                               struct kindle_supervisor_ctx *ctx) {
    if (h->fg_pid > 1) return frame_guard_is_current(h, ctx);

    char fg_exe[PATH_MAX];
    if (!kindle_join_path(fg_exe, h->app_dir, "weread-frame-guard") ||
        !kindle_hp_is_fuse_executable(fg_exe)) {
        return true; /* Optional when helper binary is not staged. */
    }
    (void)unlinkat(ctx->pdir.fd, "frame-guard-ready", 0);
    (void)unlinkat(ctx->pdir.fd, "frame-guard-window", 0);

    int cmd_pipe[2], life_pipe[2];
    if (!make_pipe_cloexec(cmd_pipe, false)) return false;
    if (!make_pipe_cloexec(life_pipe, true)) {
        close(cmd_pipe[0]);
        close(cmd_pipe[1]);
        return false;
    }

    char owner_str[32], birth_str[32], log_path[PATH_MAX];
    snprintf(owner_str, sizeof(owner_str), "%ld", (long)ctx->supervisor_pid);
    snprintf(birth_str, sizeof(birth_str), "%" PRIu64, ctx->supervisor_birth);
    if (!kindle_join_path(log_path, h->data_dir, "logs/frame-guard-bootstrap.log")) {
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
        if (cmd_pipe[0] != 6 && dup2(cmd_pipe[0], 6) < 0) _exit(126);
        int fl = fcntl(6, F_GETFD, 0);
        if (fl >= 0) (void)fcntl(6, F_SETFD, fl & ~FD_CLOEXEC);

        const char *argv[] = {
            fg_exe,
            "--context", ctx->lock_dir,
            "--token", ctx->nonce,
            "--owner", owner_str,
            "--owner-birth", birth_str,
            "--profile", h->profile,
            "--command-fd", "6",
            NULL
        };
        execv(fg_exe, (char *const *)argv);
        _exit(127);
    }

    close(cmd_pipe[0]);
    close(life_pipe[1]);
    h->fg_pid = pid;
    h->fg_cmd_fd = cmd_pipe[1];
    h->fg_life_fd = life_pipe[0];
    h->fg_sequence = 0;
    h->fg_window[0] = '\0';
    h->fg_captured = false;

    struct kindle_proc_info info;
    if (!kindle_read_proc_info(pid, &info) || info.ppid != ctx->supervisor_pid) {
        return false;
    }
    h->fg_birth = info.birth;

    uint64_t deadline = kindle_monotonic_ms() + FRAME_GUARD_READY_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (!frame_guard_is_current(h, ctx)) return false;
        if (frame_guard_ready_matches(ctx, h, 0, 0) && capture_frame_guard_window(h, ctx)) {
            return true;
        }
        struct pollfd pf = { .fd = h->fg_life_fd, .events = POLLIN, .revents = 0 };
        if (poll(&pf, 1, 5) > 0 && (pf.revents & (POLLHUP | POLLERR))) {
            return false;
        }
    }
    return false;
}

static bool request_frame_guard(struct weread_sup_hooks *h,
                                struct kindle_supervisor_ctx *ctx,
                                const char *action) {
    if (!frame_guard_is_current(h, ctx)) return false;
    if (h->fg_sequence >= 2147483647U) return false;
    h->fg_sequence += 1U;

    char cmd[256];
    int n = snprintf(cmd, sizeof(cmd), "%" PRIu32 ":%" PRIu64 ":%s:%ld:%" PRIu64 ":%ld:%s\n",
                     h->fg_sequence, ctx->generation, ctx->nonce,
                     (long)ctx->app_pid, ctx->app_birth,
                     (long)ctx->supervisor_pid, action);
    if (n <= 0 || (size_t)n >= sizeof(cmd)) return false;
    if (!kindle_write_all_fd(h->fg_cmd_fd, cmd, (size_t)n)) return false;

    uint64_t deadline = kindle_monotonic_ms() + FRAME_GUARD_READY_TIMEOUT_MS;
    while (kindle_monotonic_ms() < deadline) {
        if (!frame_guard_is_current(h, ctx)) return false;
        if (frame_guard_ready_matches(ctx, h, h->fg_sequence, ctx->generation)) return true;
        kindle_sleep_ms(10);
    }
    return false;
}

static void stop_frame_guard(struct weread_sup_hooks *h,
                             struct kindle_supervisor_ctx *ctx) {
    close_fd_slot(&h->fg_cmd_fd);
    if (h->fg_pid > 1) {
        uint64_t deadline = kindle_monotonic_ms() + 1500ULL;
        int status = 0;
        bool reaped = false;
        while (kindle_monotonic_ms() < deadline) {
            if (waitpid(h->fg_pid, &status, WNOHANG) == h->fg_pid) {
                reaped = true;
                break;
            }
            kindle_sleep_ms(10);
        }
        if (!reaped) {
            (void)kindle_signal_owned_child(h->fg_pid, ctx->supervisor_pid, SIGTERM);
            kindle_sleep_ms(100);
            if (waitpid(h->fg_pid, &status, WNOHANG) != h->fg_pid) {
                (void)kindle_signal_owned_child(h->fg_pid, ctx->supervisor_pid, SIGKILL);
                (void)waitpid(h->fg_pid, &status, 0);
            }
        }
    }
    close_fd_slot(&h->fg_life_fd);
    h->fg_pid = 0;
    h->fg_birth = 0;
    h->fg_sequence = 0;
    h->fg_window[0] = '\0';
    h->fg_captured = false;
}

/* --- PHASE_NATIVE (Wi-Fi / Quick Settings handoff) --- */

static bool capture_xwininfo(char *buf, size_t cap) {
    const char *argv[] = { "xwininfo", "-root", "-tree", NULL };
    if (run_bounded_cmd(argv, CMD_TIMEOUT_MS, buf, cap) != 0) return false;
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

static void record_xwininfo_baseline(struct weread_sup_hooks *h, const char *tree) {
    h->native_baseline_wid_count = 0;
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
            h->native_baseline_wid_count < NATIVE_MAX_BASELINE_WIDS) {
            copy_str(h->native_baseline_wids[h->native_baseline_wid_count++], 20, wid);
        }
        if (!nl) break;
        p = nl + 1;
    }
}

static bool wid_in_baseline(const struct weread_sup_hooks *h, const char *wid) {
    for (size_t i = 0; i < h->native_baseline_wid_count; ++i) {
        if (strcmp(h->native_baseline_wids[i], wid) == 0) return true;
    }
    return false;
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

static bool native_windows_are_closed(const struct weread_sup_hooks *h, const char *tree) {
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
            if (strstr(line, "pillow-wifi-wizard-dialog") != NULL ||
                strstr(line, "com.lab126.kppQuickSettings") != NULL) {
                return false;
            }
            if (has_wid && !wid_in_baseline(h, wid) &&
                (strstr(line, "\"L:D_") != NULL || strstr(line, "\"L:AD_") != NULL ||
                 strstr(line, "\"L:SD_") != NULL || strstr(line, "\"L:KB_") != NULL ||
                 strstr(line, "_N:dialog_") != NULL)) {
                return false;
            }
        }
        if (!nl) break;
        p = nl + 1;
    }
    return true;
}

static void launch_native_dialog(struct weread_sup_hooks *h, struct kindle_supervisor_ctx *ctx) {
    h->native_launched = true;
    char base_app[128] = { 0 }, base_view[128] = { 0 };
    bool have_app = query_lipc_str(ctx, "com.lab126.appmgrd", "activeApp", base_app, sizeof(base_app));
    bool have_view = query_lipc_str(ctx, "com.lab126.appmgrd", "activeView", base_view, sizeof(base_view));
    char *tree = malloc(MAX_WINDOW_OUTPUT);
    bool have_tree = tree && capture_xwininfo(tree, MAX_WINDOW_OUTPUT);
    if (!have_app || !have_view || !base_app[0] || !base_view[0] || !have_tree) {
        free(tree);
        h->native_active = false;
        setenv("WEREAD_NATIVE_RETURN_RESULT", "failed", 1);
        kindle_supervisor_request_restart(ctx, "native-return", "WEREAD_NATIVE_RETURN", "1");
        return;
    }
    record_xwininfo_baseline(h, tree);
    free(tree);

    int open_rc;
    if (strcmp(h->native_kind, "wifi") == 0) {
        const char *argv[] = {
            "lipc-set-prop", "-s", "com.lab126.pillow", "customDialog",
            "{\"name\":\"wifi_wizard_dialog\",\"clientParams\":{\"show\":true}}",
            NULL
        };
        open_rc = run_bounded_cmd(argv, CMD_TIMEOUT_MS, NULL, 0);
    } else {
        const char *argv[] = {
            "lipc-set-prop", "-s", "com.lab126.kppchromebar", "configurePillState",
            "openedByTap", NULL
        };
        open_rc = run_bounded_cmd(argv, CMD_TIMEOUT_MS, NULL, 0);
    }
    if (open_rc != 0) {
        h->native_active = false;
        raise(SIGTERM);
        return;
    }

    copy_str(h->native_baseline_app, sizeof(h->native_baseline_app), base_app);
    copy_str(h->native_baseline_view, sizeof(h->native_baseline_view), base_view);
    h->native_seen = false;
    h->native_open_checks = 100;
    h->native_quiet_checks = 0;
    h->native_query_errors = 0;
    h->native_nav_errors = 0;
    h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
}

static void tick_native_dialog(struct weread_sup_hooks *h, struct kindle_supervisor_ctx *ctx) {
    if (!h->native_active) return;
    if (!h->native_launched) {
        launch_native_dialog(h, ctx);
        return;
    }
    if (kindle_monotonic_ms() < h->native_next_poll_ms) return;

    char *tree = malloc(MAX_WINDOW_OUTPUT);
    if (!tree) {
        raise(SIGTERM);
        return;
    }
    if (!capture_xwininfo(tree, MAX_WINDOW_OUTPUT)) {
        free(tree);
        if (++h->native_query_errors >= 3) {
            h->native_active = false;
            raise(SIGTERM);
            return;
        }
        h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }
    h->native_query_errors = 0;

    if (xwininfo_target_viewable(tree, h->native_kind)) {
        h->native_seen = true;
        h->native_quiet_checks = 0;
    }
    if (!h->native_seen) {
        free(tree);
        if (--h->native_open_checks <= 0) {
            h->native_active = false;
            raise(SIGTERM);
            return;
        }
        h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }

    bool closed = native_windows_are_closed(h, tree);
    free(tree);
    if (!closed) {
        h->native_quiet_checks = 0;
        h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }

    char active_app[128] = { 0 }, active_view[128] = { 0 };
    if (!query_lipc_str(ctx, "com.lab126.appmgrd", "activeApp", active_app, sizeof(active_app)) ||
        !query_lipc_str(ctx, "com.lab126.appmgrd", "activeView", active_view, sizeof(active_view))) {
        if (++h->native_nav_errors >= 3) {
            h->native_active = false;
            raise(SIGTERM);
            return;
        }
        h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
        return;
    }
    h->native_nav_errors = 0;

    if (strcmp(active_app, h->native_baseline_app) == 0 &&
        strcmp(active_view, h->native_baseline_view) == 0) {
        if (++h->native_quiet_checks >= cfg_native_quiet_checks()) {
            h->native_active = false;
            h->native_launched = false;
            setenv("WEREAD_NATIVE_RETURN_RESULT", "closed", 1);
            kindle_supervisor_request_restart(ctx, "native-return", "WEREAD_NATIVE_RETURN", "1");
            return;
        }
    } else {
        h->native_quiet_checks = 0;
    }
    h->native_next_poll_ms = kindle_monotonic_ms() + cfg_native_poll_ms();
}

/* --- kindle_supervisor_runner extension hooks --- */

static bool hook_before_take_display(struct kindle_supervisor_ctx *ctx, void *ud) {
    struct weread_sup_hooks *h = (struct weread_sup_hooks *)ud;
    if (h->fg_captured && frame_guard_is_current(h, ctx)) {
        bool aligned = request_frame_guard(h, ctx, "align");
        h->fg_captured = false;
        return aligned;
    }
    return launch_frame_guard(h, ctx);
}

static bool hook_before_release_display(struct kindle_supervisor_ctx *ctx,
                                        enum kindle_sup_release_reason reason,
                                        void *ud) {
    struct weread_sup_hooks *h = (struct weread_sup_hooks *)ud;
    if (reason == KINDLE_SUP_RELEASE_SLEEP_STOCK && frame_guard_is_current(h, ctx)) {
        if (request_frame_guard(h, ctx, "capture")) {
            h->fg_captured = true;
            return true;
        }
    }
    stop_frame_guard(h, ctx);
    return true;
}

static enum kindle_sup_exit_action hook_app_exit(struct kindle_supervisor_ctx *ctx,
                                                 int exit_code, void *ud) {
    (void)exit_code;
    struct weread_sup_hooks *h = (struct weread_sup_hooks *)ud;
    char expected[96], buf[128];
    snprintf(expected, sizeof(expected), "%llu %s",
             (unsigned long long)ctx->generation, ctx->nonce);

    bool wifi = kindle_private_dir_read_trimmed(&ctx->pdir, "native-wifi-request",
                                                buf, sizeof(buf)) &&
                strcmp(buf, expected) == 0;
    bool quick = kindle_private_dir_read_trimmed(&ctx->pdir, "native-quick-request",
                                                 buf, sizeof(buf)) &&
                 strcmp(buf, expected) == 0;
    if (wifi ^ quick) {
        (void)unlinkat(ctx->pdir.fd, "native-wifi-request", 0);
        (void)unlinkat(ctx->pdir.fd, "native-quick-request", 0);
        h->native_active = true;
        h->native_launched = false;
        copy_str(h->native_kind, sizeof(h->native_kind), wifi ? "wifi" : "quick");
        return KINDLE_SUP_EXIT_WAIT_CUSTOM;
    }
    return KINDLE_SUP_EXIT_STOP;
}

static void hook_poll_tick(struct kindle_supervisor_ctx *ctx, void *ud) {
    struct weread_sup_hooks *h = (struct weread_sup_hooks *)ud;
    if (h->fg_life_fd >= 0) {
        struct pollfd pf = { .fd = h->fg_life_fd, .events = POLLIN, .revents = 0 };
        if (poll(&pf, 1, 0) > 0 && (pf.revents & (POLLHUP | POLLERR))) {
            fprintf(stderr, "weread: The retained frame helper exited; restoring native ownership.\n");
            close_fd_slot(&h->fg_life_fd);
            raise(SIGTERM);
            return;
        }
    }
    if (h->native_active) {
        tick_native_dialog(h, ctx);
    }
}

static bool hook_cleanup(struct kindle_supervisor_ctx *ctx, void *ud) {
    struct weread_sup_hooks *h = (struct weread_sup_hooks *)ud;
    stop_frame_guard(h, ctx);
    return true;
}

/* --- preflight & entry point --- */

static bool preflight_validate(struct weread_sup_hooks *h) {
    const char *home = getenv("WEREAD_HOME");
    if (!home || !*home) home = DEFAULT_WEREAD_HOME;
    if (home[0] != '/') {
        fprintf(stderr, "weread: WEREAD_HOME must be an absolute path.\n");
        return false;
    }
    if (snprintf(h->home, sizeof(h->home), "%s", home) >= (int)sizeof(h->home) ||
        !kindle_join_path(h->app_dir, h->home, "app") ||
        !kindle_join_path(h->data_dir, h->home, "data")) {
        return false;
    }
    const char *cache = getenv("WEREAD_CACHE_DIR");
    if (!cache || !*cache) cache = DEFAULT_CACHE_DIR;
    copy_str(h->cache_dir, sizeof(h->cache_dir), cache);
    copy_str(h->lock_dir, sizeof(h->lock_dir), cfg_lock_dir());

    char exe_path[PATH_MAX];
    if (!kindle_join_path(exe_path, h->app_dir, "weread") ||
        !kindle_hp_is_fuse_executable(exe_path)) {
        fprintf(stderr, "weread: The application executable is missing.\n");
        return false;
    }

    char profile_path[PATH_MAX], allowlist_path[PATH_MAX];
    if (!kindle_join_path(profile_path, h->data_dir, "device-profile") ||
        !read_single_line_file(profile_path, h->profile, sizeof(h->profile), NULL)) {
        fprintf(stderr, "weread: Configure data/device-profile before launching.\n");
        return false;
    }
    if (strcmp(h->profile, "pw5") != 0 && strcmp(h->profile, "pw6") != 0 &&
        strcmp(h->profile, "scribe") != 0 && strcmp(h->profile, "scribe2025") != 0) {
        fprintf(stderr, "weread: Unknown configured device profile.\n");
        return false;
    }

    if (!kindle_parse_prettyversion_file(cfg_prettyversion(), h->firmware, sizeof(h->firmware))) {
        fprintf(stderr, "weread: Kindle firmware information is unavailable.\n");
        return false;
    }

    if (!kindle_join_path(allowlist_path, h->data_dir, "device-allowlist")) return false;
    char ro_allowlist[PATH_MAX];
    if (!kindle_resolve_readonly_us_path(allowlist_path, ro_allowlist)) {
        fprintf(stderr, "weread: Configure data/device-allowlist before launching.\n");
        return false;
    }
    int afd = open(ro_allowlist, O_RDONLY | O_CLOEXEC);
    if (afd < 0) {
        fprintf(stderr, "weread: Configure data/device-allowlist before launching.\n");
        return false;
    }
    close(afd);
    if (!kindle_check_allowlist_file(ro_allowlist, h->profile, h->firmware)) {
        fprintf(stderr, "weread: The configured profile/firmware combination has not been accepted: %s %s.\n",
                h->profile, h->firmware);
        return false;
    }

    setenv("WEREAD_HOME", h->home, 1);
    setenv("WEREAD_APPROVED_PROFILE", h->profile, 1);
    setenv("WEREAD_APPROVED_FIRMWARE", h->firmware, 1);
    const char *disp = getenv("DISPLAY");
    if (!disp || !*disp) setenv("DISPLAY", ":0.0", 1);

    unsetenv("WEREAD_EXPERIMENTAL_DISPLAY");
    char exp_path[PATH_MAX];
    if (kindle_join_path(exp_path, h->data_dir, "experimental-display")) {
        struct stat est;
        if (lstat(exp_path, &est) == 0) {
            char spec[64];
            bool extra = false;
            if (!read_single_line_file(exp_path, spec, sizeof(spec), &extra) || extra ||
                strcmp(spec, "pw6-5201-emulator") != 0 ||
                strcmp(h->profile, "pw6") != 0 || strcmp(h->firmware, "5.20.1") != 0) {
                fprintf(stderr, "weread: Invalid experimental display specification.\n");
                return false;
            }
            h->has_experimental_display = true;
            setenv("WEREAD_EXPERIMENTAL_DISPLAY", spec, 1);
        }
    }

    bool allow_reg_fb = false;
    const char *fb_path = cfg_fb_path(&allow_reg_fb);
    struct stat fbst;
    if (stat(fb_path, &fbst) != 0 || (!S_ISCHR(fbst.st_mode) && !(allow_reg_fb && S_ISREG(fbst.st_mode)))) {
        fprintf(stderr, "weread: The framebuffer is unavailable.\n");
        return false;
    }
    if (access(fb_path, R_OK | W_OK) != 0) {
        fprintf(stderr, "weread: Framebuffer read/write access is required.\n");
        return false;
    }

    char logs_dir[PATH_MAX], fonts_dir[PATH_MAX];
    if (!kindle_join_path(logs_dir, h->data_dir, "logs") ||
        !kindle_join_path(fonts_dir, h->data_dir, "fonts") ||
        !kindle_mkdir_p(logs_dir, 0700) ||
        !kindle_mkdir_p(fonts_dir, 0700)) {
        return false;
    }
    return true;
}

static int run_detached_supervisor(struct weread_sup_hooks *h, bool managed_logs) {
    if (managed_logs) {
        char log_path[PATH_MAX];
        if (kindle_join_path(log_path, h->data_dir, "logs/launcher.log")) {
            int lfd = open(log_path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
            if (lfd >= 0) {
                (void)dup2(lfd, STDOUT_FILENO);
                (void)dup2(lfd, STDERR_FILENO);
                close(lfd);
            }
        }
    }

    char target_exe[PATH_MAX], resolved_exe[PATH_MAX];
    if (!kindle_join_path(target_exe, h->app_dir, "weread")) return 1;
    weread_prepare_exec(target_exe, h->cache_dir, h->data_dir, resolved_exe);

    char *app_argv[] = {
        resolved_exe,
        "--kindle",
        "--device", h->profile,
        "--data-dir", h->data_dir,
        NULL
    };

    static const char *const k_extra_cleanup[] = {
        "frame-guard-ready",
        "frame-guard-ready.pending",
        "frame-guard-window",
        "frame-guard-window.pending",
        "native-wifi-request",
        "native-quick-request",
        "native-return",
        "state-open",
        "resume-ready",
        NULL
    };

    struct kindle_supervisor_config cfg;
    kindle_supervisor_config_init(&cfg);
    cfg.app_id = "weread";
    cfg.lock_dir = h->lock_dir;
    cfg.exe_path = resolved_exe;
    cfg.app_argv = app_argv;
    cfg.data_dir = h->data_dir;
    cfg.device_profile = h->profile;
    cfg.manage_statusbar = true;
    cfg.strict_display_ctl = false;
    cfg.cover_sleep_enabled = true;
    cfg.enable_ipc_socket = true;
    cfg.wait_display_ready = true;
    cfg.park_with_sigstop = true;
    cfg.cold_restart_on_sleep_timeout = true;
    cfg.poll_interval_ms = 50U;

#ifdef WEREAD_LAUNCHER_TEST_FIXTURE
    const char *dbus_sock = getenv("WEREAD_TEST_DBUS_SOCKET");
    if (dbus_sock && dbus_sock[0] != '\0') cfg.dbus_socket = dbus_sock;
    const char *upstart_sock = getenv("WEREAD_TEST_UPSTART_SOCKET");
    if (upstart_sock && upstart_sock[0] != '\0') cfg.upstart_socket = upstart_sock;
    const char *proc_root = getenv("WEREAD_TEST_PROC_ROOT");
    if (proc_root && proc_root[0] != '\0') cfg.proc_root = proc_root;
    const char *dev_input = getenv("WEREAD_TEST_DEV_INPUT");
    if (dev_input && dev_input[0] != '\0') cfg.dev_input_root = dev_input;
    const char *sysfs_input = getenv("WEREAD_TEST_SYSFS_INPUT");
    if (sysfs_input && sysfs_input[0] != '\0') cfg.sysfs_input_root = sysfs_input;
    bool allow_reg_fb = false;
    const char *fb_path = cfg_fb_path(&allow_reg_fb);
    if (allow_reg_fb) cfg.fb_path = fb_path;
    const char *fb_rot = getenv("WEREAD_TEST_FB_ROTATE");
    if (fb_rot && fb_rot[0] != '\0') cfg.fb_rotate_override = atoi(fb_rot);
    const char *suspend_ms = getenv("WEREAD_TEST_SUSPEND_TIMEOUT_MS");
    if (suspend_ms && suspend_ms[0] != '\0') {
        unsigned v = (unsigned)strtoul(suspend_ms, NULL, 10);
        if (v > 0) {
            cfg.suspend_timeout_ms = v;
            cfg.cover_suspend_timeout_ms = v;
        }
    }
    const char *skip_disp = getenv("WEREAD_TEST_SKIP_DISPLAY_TAKEOVER");
    if (skip_disp && strcmp(skip_disp, "1") == 0) cfg.skip_display_takeover = true;
#endif

    cfg.user_data = h;
    cfg.extra_cleanup_records = k_extra_cleanup;
    cfg.on_before_take_display = hook_before_take_display;
    cfg.on_before_release_display = hook_before_release_display;
    cfg.on_app_exit = hook_app_exit;
    cfg.on_poll_tick = hook_poll_tick;
    cfg.on_cleanup = hook_cleanup;

    return kindle_supervisor_run(&cfg);
}

int weread_supervisor_main(int argc, char **argv) {
    umask(0077);

    struct weread_sup_hooks h;
    memset(&h, 0, sizeof(h));
    h.fg_cmd_fd = -1;
    h.fg_life_fd = -1;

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

    unsetenv("WEREAD_CATALOG_NOTIFY_HELPER");
    unsetenv("WEREAD_CATALOG_NOTIFY_SHA256");

    if (!preflight_validate(&h)) return 1;

    if (is_detached) {
        return run_detached_supervisor(&h, managed_logs);
    }

    /* `--library` mode: spawn detached session worker and forward termination signals. */
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = library_sig_handler;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);

    char last_log[PATH_MAX];
    if (!kindle_join_path(last_log, h.data_dir, "logs/last-launch.log")) return 1;

    pid_t worker = fork();
    if (worker < 0) return 1;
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
        _exit(run_detached_supervisor(&h, true));
    }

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
