#ifndef WEREAD_SUPERVISOR_H
#define WEREAD_SUPERVISOR_H

#include <limits.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Mirror `target_exe` into `cache_dir/weread` (falling back to `target_exe`) and
 * run `hot-pages.v1` + parallel SQLite/glyph-cache preloading unless disabled via
 * `WEREAD_DISABLE_READAHEAD=1`. Writes the resolved executable path to `exec_out`. */
void weread_prepare_exec(const char *target_exe,
                         const char *cache_dir,
                         const char *data_dir,
                         char exec_out[PATH_MAX]);

/* Native C supervisor entry point for `--library`, `--library-catalog-worker`,
 * and `--detached [--managed-logs]`. */
int weread_supervisor_main(int argc, char **argv);

#ifdef __cplusplus
}
#endif

#endif /* WEREAD_SUPERVISOR_H */
