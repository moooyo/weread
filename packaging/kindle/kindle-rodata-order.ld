/* Three-bucket .rodata isolation for cold-start ARMv7 Kindle builds:
 * 1. Startup-hot read-only data (translations, startup metadata)
 * 2. Ordinary .rodata (including startup bundled font headers/tables)
 * 3. Cold-deferred bulk assets (deferred bundled font weights, pinyin
 *    dictionary, and demo fixtures) isolated at the tail of .rodata so
 *    Linux mmap readahead during cold launch does not fault them in.
 */
SECTIONS
{
    .rodata : {
        *(.rodata.startup_hot .rodata.startup_hot.*)
        *(.rodata .rodata.* .gnu.linkonce.r.*)
        *(.cold_deferred_rodata .cold_deferred_rodata.*)
    }
} INSERT AFTER .text;
