# Kindle packaging draft

This directory is a packaging scaffold, not an accepted device-support matrix or a published KPM package. `manifest.draft.json` follows the inspected KPM manifest shape; `kindlehf` is a package platform label, not a compatibility result. The application version and package identity remain provisional. No project license has been selected.

Implementation and device acceptance are still in progress. The user removed the application drop-down Quick panel and application Wi-Fi, including the project-owned C Wi-Fi helper, from product scope. Historical checks apply only to their identified executable and environment. The recorded ARM candidate has SHA-256 `2b39140b11d3ac717953a01e38fc00d32434d30d18e3c7f9221e01d121f23609` and ran with launcher SHA-256 `0226f613b834862c229bf72e987ef441a2f523c84081d6cab46ee5bc39465ed4` in the Scribe 2022 firmware 5.20.1 guest. Current physical evidence belongs in [Physical testing](../../docs/PHYSICAL_TESTING.md), and overall acceptance remains open.

## Layout

The standard Kindle build enables startup orientation reuse for every device
profile. Both the splash and the event loop independently check the launch
calibration against live sensor and framebuffer readings. If the evidence is
missing or changed, the existing fallback is used. This optimization does not
add a firmware allowlist or change the launcher's other admission checks.

The build script stages this layout under `dist/kindle/`:

```text
documents/weread.sh
weread/launch.sh
weread/app/weread
weread/app/weread-frame-guard
weread/app/weread-native-query
weread/app/licenses/
weread/app/THIRD_PARTY_NOTICES.md
weread/app/README.md
weread/app/config/device-profile.example
weread/app/config/device-allowlist.example
weread/app/manifest.draft.json
```

Fonts, icons, the dictionary and interface strings are embedded in the executable; their notices are bundled separately. The launcher creates persistent state under `/mnt/us/weread/data/`, including `fonts/` and `logs/`. Ordinary app-only updates preserve `data/`; an explicitly authorized pre-release reset may remove it. The build script never copies credentials, books, or operator state into the staged output.

### Application entry cover

The operator accepted the [penguin cover](../../assets/branding/README.md) on
2026-11-17. Its only lettering is `WeRead`; a winking penguin appears inside a
Kindle-style reader. The 1024 x 1536 grayscale master is retained with a
256 x 384 thumbnail. The document wrapper embeds that thumbnail in its third-line
`# Icon: data:image/png;base64,...` metadata, so the existing build and archive
steps carry the artwork in `documents/weread.sh` without a separate image file.

The catalog candidate reserves line four for `# WeReadCatalogAccess: deferred-v1`.
It uses the same document path, artwork, and default FBInk behavior. Only a
compatible, separately qualified shared runtime can act on the marker; the
application ZIP does not change the shared registration on installation.

Install the updated launcher together with the matching application files.
SH_Integration reads the icon while indexing the document entry. No runtime
change, user-book cover replacement, data reset, or current-book sleep-cover
change is involved. Keep the icon field unwrapped within the first six lines.
The accepted artwork and source-reviewed metadata contract do not establish
physical-device display acceptance; this change has not been installed on a
Kindle as part of this task.

Cover-only revision `3423e73` passed remote verification on `test-env`: all four existing development-archive
tests and fourteen scoped checks: accepted-master/thumbnail byte identity,
grayscale geometry, the single third-line Icon field, lossless base64 decoding,
unchanged launcher body after removing that comment, LF encoding, both shell
syntax checks, and synthetic archive CRC, content, executable mode, and input
allowlist. An initial ad hoc check hit an unrelated Python module shadow in
the remote home directory; the isolated-directory `python3 -I` rerun passed.
No Rust rebuild or device run was needed for this metadata-only launcher edit.
Evidence is retained at
`test-env:/tmp/weread-penguin-cover-20261117-r1/evidence/verification.json`
and the adjacent `package-tests.log`.

The accepted master SHA-256 is
`b3c6d82c6c94ff7cbc5e101b25cb37f1c0a5b6943bf2a1ba8a89c961501d463b`;
the embedded thumbnail is
`6495846ff49df3c43c35f27552b02f8a126ffa6c3ab3a9c736cd4cbfcaec7529`.
The verified launcher SHA-256 is
`3d9e2855d9fb1fed906e6909dcf8be6ba3d2be8f63b8348e16310623fb3cc431`.
The later [startup optimization](../../docs/STARTUP_PERFORMANCE_20261117.md)
retains these exact image bytes while updating helper polling. Its launcher
and performance evidence have separate identities in that report.

The resource-review candidate retains application diagnostics in `data/logs/application.log` and two fixed backups, each limited to 1 MiB with an 8 KiB message limit. A diagnostic I/O failure closes that sink and suppresses repeated fallback messages. Normal document launches maintain `launcher.log` with a 64 KiB threshold and in-place truncation; `last-launch.log` is replaced on a normal launch and `application-bootstrap.log` on each application generation. The latter two capture finite bootstrap or unexpected external output and are not general byte-capped collectors. Direct `--detached` fixtures retain their captured output.

Keep the matching executable and launcher together. The current pre-release build expects the current storage layout and complete reporting snapshots. An explicitly authorized reset discards previous application state; it is not an upgrade or a rollback mechanism. [Resource lifetime review](../../docs/RESOURCE_LEAK_REVIEW.md) retains the historical candidate-specific evidence.

The main application remains a static musl Rust/Slint executable. The visual
handoff candidate additionally stages the small `weread-frame-guard` native
helper, which runs in its own glibc process and dynamically opens the Kindle's
existing X11 runtime. It does not load glibc libraries into the musl application.
No firmware libraries or loader are redistributed. The removed Wi-Fi helper
remains outside the product. The independent application and conditional-server
decisions remain unchanged; the project license is still unselected.

The [native-query candidate](../../docs/NATIVE_QUERY_PERFORMANCE_20261117.md)
also packages `weread-native-query`, a separate ARM hard-float glibc process.
It reuses one LIPC handle only for power-state and accelerometer reads during
the launcher's portrait calibration. The static Rust application keeps the
framebuffer/sensor ordering, value checks, deadline, and child ownership.
Complete replies, EOF, and a successful helper exit precede publication.
An unavailable helper retains the whole legacy transaction; a connected bad
sample is discarded. Runtime status workers and setters are unchanged.

This helper preserves the displayed reading frame in an owned native window
during real stock screensaver handoff. Ordinary application night-mode toggles
stay in the renderer and do not invoke it. The window stays below the native
screensaver and must not hide a system lock or an unrelated dialog. Its process,
window, private records, snapshot,
and cleanup are bounded by the owning launcher identity. Unsupported native
window or pixel formats fail closed. Historical v8/v10 physical handoff results
remain bound to their own SYSTEM-path artifacts. The renderer-owned candidate
now has completed scoped R1 and normal-entry observations, with the initial
native-after guard failure and later independent convergence retained; see
[Native reading corrections](../../docs/NATIVE_FIX_ACCEPTANCE.md).

Before a supervised device acceptance run, copy the example profile into `data/device-profile` and create `data/device-allowlist` with the exact configured profile and firmware version. The allowlist is intentionally empty in source control. Adding a local entry enables that experiment; it does not certify the combination. Profiles are `pw5`, `pw6`, `scribe`, and `scribe2025`. The native platform still checks actual framebuffer geometry.

`WEREAD_HOME` may override `/mnt/us/weread` with an absolute path. The launcher defaults an absent `DISPLAY` to `:0.0` and preserves an explicit display value, including for native restoration helpers. Configuration files are parsed as data and are never sourced as shell code. The executable receives `--kindle --device PROFILE --data-dir PATH`.

After the allowlist check, the launcher exports `WEREAD_APPROVED_PROFILE` and `WEREAD_APPROVED_FIRMWARE`. The native platform requires these values and checks that the profile matches, so passing `--kindle` alone is not an implicit compatibility override.

## Normal-mode private trial

Priority-1/2 download optimizations include gzip for Reader/JSON responses,
scope-bound TXT format hints, two EPUB shard reads with serial fallback on
session changes, task-owned prepared-PNG reuse, and reduced checkpoint/UI/cache
work. Integrity, account isolation, and ordered durable checkpoints remain
required. Controlled component benchmarks are not physical Kindle speed claims;
see [Download performance](../../docs/DOWNLOAD_PERFORMANCE.md).

For daily use on the operator's identified device, install the real ARM executable as `/mnt/us/weread/app/weread`, `launch.sh` as `/mnt/us/weread/launch.sh`, and `document-launcher.sh` as `/mnt/us/documents/weread.sh`. Keep the dependency notices and create the device profile and exact firmware allowlist in `/mnt/us/weread/data/`. The document entry is named **WeRead for Kindle**. This direct installation does not create a KPM package-manager record or publish a release.

Start the document entry with the default home directory. By default it dispatches `--library` (and explicit `--detached` / `--library-catalog-worker` invocations) to the static ARMv7 musl native C supervisor `app/weread-launcher`, which performs preflight validation, in-process D-Bus powerd observation and startup snapshot (via shared `kindle-dev-kit`), overlapped `weread-frame-guard` and read-only `statusbar` probing, and resident/cover/cold sleep plus native settings handoff without shell startup overhead. Set `WEREAD_LAUNCHER_MODE=shell` to force the legacy `launch.sh` shell supervisor, or `WEREAD_LAUNCHER_TIMING=1` to emit monotonic stage markers. In both modes the waiting Library entry owns neither display/input resources nor `/tmp/weread-launcher.lock`; catchable HUP, INT, and TERM request cleanup from its directly spawned, birth-verified supervisor. Retiring only the entry leaves that independent supervisor responsible for sleep, wake, and recovery.

For a detached SSH or external launcher invocation, use `WEREAD_HOME=/mnt/us/weread DISPLAY=:0.0 sh /mnt/us/weread/launch.sh`. Explicit document arguments are forwarded, including `--detached` for existing supervised diagnostics. Normal application launches use only the native backend, profile, and data-directory arguments. No smoke wrapper, watchdog, `--demo`, `--offline`, scripted actions, capture, or exit deadline is used. Update both shell files together; the bundle still creates one Library item and retains its title, cover, MIME association, scanner, and recent-access behavior.

The [formal Library entry record](../../docs/review/native-library-entry-20261117/README.md)
tracks the candidate's independent host/device checks, unchanged binary
identities, measured startup behavior, and remaining acceptance gates. A
candidate package or source commit does not update the ordinary installation.

A fresh private-trial data directory initially opens QR Login. First configure Skills on the official `https://weread.qq.com/r/weread-skills` page using the same account and generate its API Key, then scan the application's Login QR. The full-page setup guide has four centered instruction rows and a public QR for that page. Its upper-left Back obtains a fresh Login QR, while the upper-right X exits the application. No manual API Key entry on the Kindle is required. Four-digit verification remains available when requested. Later ordinary starts use Library when a session or local books exist; existing import and local reading remain. [Login UI](../../docs/LOGIN_UI.md#skills-setup-guidance) records the selected host and software checks and the new ARM `4c4df58d13cd`; ARM `4c4df58d13cd` was later installed normally on Scribe 2022 / firmware 5.19.5 with existing data preserved, its ordinary startup verified, and native ownership restored after managed exit for the shared-device handoff. Functional scanning and Reader acceptance remain separate. The preceding ARM `8da54b9b111d` deployment preserved existing Scribe data and ended with native restoration and lease release. Managed sleep recovery retains the previous Reader position.

This UI update keeps the current persistence layout. Preserve regular `data/` on ordinary updates unless a reset is explicitly authorized. Keep former demo records in a separate operator-controlled backup rather than promoting them into a real account's library.

The accepted 2026-11-11 pre-release storage policy removed database upgrades and historical JSON compatibility. Existing current-layout data is retained on this UI update. An unsupported historical layout requires an explicitly selected fresh data directory; keep any earlier executable and data together as a private archive rather than copying old SQLite records into the current layout. Unsupported versioned databases are rejected without conversion or deletion. Defaults apply to first use, and current snapshots must contain all required fields. Device installation and acceptance are recorded separately in the physical testing record.

Independent chapter completion and retry use the current normalized chapter-state table. Completed caches are revalidated when work resumes; one rejected chapter does not pause other ready chapters. The earlier `985efefc` to `dd8ac6c3` deployment and its schema-3 observation remain historical evidence in [Independent chapter downloads](../../docs/INDEPENDENT_CHAPTER_DOWNLOADS.md), not a current migration requirement.

The resident-sleep candidate requires its matching launcher and executable to enable same-process recovery. A per-cycle private handshake confirms that state and hardware workers have stopped, touch has been released, and drawing is paused before the supervisor stops the application process. Wake confirms the applicable power/native-dismissal gate before continuing that process; complete framebuffer restoration and touch reacquisition precede resumed work. Capability absence or a failed handshake retains the bounded saved-session fallback. An interrupted or failed recovery must restore native ownership instead of leaving a stopped application behind. See the current verification documents for the candidate-specific acceptance status.

For the pinned PW6 firmware-emulator experiment only, create `data/experimental-display` containing the single line `pw6-5201-emulator`. The launcher accepts it only with profile `pw6` and firmware `5.20.1`, and exports the recognized specification to native initialization. Unknown identifiers and mismatched pairs fail before services change. An inherited environment value is cleared unless the local file enables it.

This specification expects an exact visible framebuffer of 1272 x 1696 with zero panning offsets. It preserves the design reference of 632 x 840 while using a native viewport of 636 x 848 at scale 2. The nominal design dimensions are not an attestation of hardware dimensions. Without the experimental file, the original nominal geometry check remains in effect. See [the emulator record](../../docs/EMULATOR.md); this experiment does not establish physical-device support.

## Lifecycle

The 2026-11-13 hardware Y4 development source adds a required current
`image_dithering` preference. Unsupported older development preference snapshots
are rejected without conversion or deletion; use a fresh, separate data
directory instead of resetting an existing account or book library implicitly.
The default image policy remains Off. Hardware selection requires recognized
monochrome Scribe identity, actual eight-bit MTK support, and safe image-scene
ownership; unsupported hardware, layout, and native inversion use software
processing. This is not a native 256-level panel claim. See
[hardware Y4 image processing](../../docs/HARDWARE_Y4_DITHERING.md) for the current
format, reference revision, and separate software/device gates.

The launcher checks the allowlist before modifying services. It leaves `powerd` and `lab126_gui` running. It stops `statusbar` only if Upstart reported it running and pauses only `awesome` processes that were running. Each display takeover records its own baseline, and restoration returns the services changed by that takeover. Exit and signal cleanup retain those ownership boundaries.

Startup feedback displays the project name, startup stage, and activity dots from embedded grayscale artwork before font and application initialization. The startup-performance candidate uses build-expanded bundled fonts. Dot animation is limited to 0.8 Hz. Its temporary worker is joined before backend environment changes and releases its framebuffer before the normal event loop opens display and input resources. The current Reader defaults to the body view with `notes_panel=false`. These source behaviors do not imply that the latest executable has completed physical acceptance.

The current supervisor requests a cycle-bound resident pause and stops the verified application process only after durable state and released input are acknowledged. With the sleep-cover preference enabled and native display ownership eligible, the application first presents its prepared current-book cover, then saves and quiesces. A matching cover acknowledgement retains that display ownership without a stock-screen transition or frame-guard capture. Native passcodes, Special Offers, unknown capability, and missing cover acknowledgement retain stock handoff. Custom-screen wake confirms the current power event and active state, hides the overlay, and restores the same process's complete frame before input and work resume. Stock wake additionally observes native-mode and portrait state. Failed or unavailable resident handshakes retain the earlier saved-session cold recovery as a bounded fallback. That fallback must not be reported as same-process acceptance. The backend's optional direct RTC suspend schedule remains disabled. [Book-cover sleep](../../docs/SLEEP_COVER.md) records the source comparison and separate software/device gates.

The accepted 2026-11-10 (Asia/Shanghai) night-mode decision follows the reviewed
KOReader framebuffer approach. The application saves its own preference. The
backend applies hardware grayscale inversion only for the explicit Scribe 2022 /
firmware 5.19.5 target with actual 8bpp and checked layout, using software
compensation otherwise. Ordinary toggles retain touch ownership and a checked
full redraw without SYSTEM/dynconf writes, native WM continuation, application
suspension, work quiescence, or explicit light setters. The hardware-night MTK
full-update candidate uses GCK16 (8); day, software-only, and non-MTK paths retain
their waveform selection. This candidate passed its scoped remote software gates
and has ARM application `d221d65d`, production launcher `a5fec72f`, and development
ZIP `dae7dd52`. The initial exit-143 launcher failure and corrected 198-case run
remain recorded separately. An isolated Scribe 2022 / firmware 5.19.5 R1 trial
recorded both theme directions, same-process stock sleep/wake, automatic portrait
orientation, and UI exit. The user estimated both confirmed transitions at at most
one second with stable illumination; an initial click was inconclusive. The
immediate native-after guard failure remains recorded despite a later healthy
sample. A later isolated reopen confirmed the saved light startup and clean
native-dark UI exit. The normal-entry replacement is complete, with unchanged
database/WAL/SHM hashes and the user's original Library/books, display/touch, and
native-dark UI-exit confirmation. This scoped task is complete. See
[KOReader night-mode alignment](../../docs/KOREADER_NIGHT_ALIGNMENT.md) for the
exact build-time identities and bounded physical chronology.

Before a real resident sleep acknowledgment, the backend restores the fresh
native baseline and rewrites compensated RGB for coherent frame-guard capture.
Wake observes actual kernel state before reapplying the app target and completing
the full-frame/input acknowledgment. Active ordinary exit restores startup
hardware state; exit after a completed native yield performs no further mode
write. Native day/night settings remain unchanged. Continuous long-press
selection retains its 80 ms update interval and editing protections.

The earlier normal-mode private trial used launcher `a5fec72f`, application
`d221d65d`, and helper `a235b41c`. The temporary device-side rollback backup and
historical testing workspaces were subsequently removed at the user's request;
live data were retained during that cleanup. At the user's following request,
the previous normal program, configuration, account database, and cache were
also removed, then the accepted runtime was installed with fresh device
configuration. Its new login page was confirmed; the current installation
requires a new sign-in. The earlier user-started normal launch
had no external supervisor or captured launcher exit code; observed UI exit and
complete cleanup are distinct from the isolated exit-zero results. Full current
identities and bounded evidence are recorded in
[KOReader night-mode alignment](../../docs/KOREADER_NIGHT_ALIGNMENT.md#r1-normal-entry-update-and-closeout).
The old `15aab68c` / `8010a217` SYSTEM-path results remain historical in
[Native reading corrections](../../docs/NATIVE_FIX_ACCEPTANCE.md).

Automatic brightness is outside the product, design-fidelity, and acceptance
scope. Manual brightness and device-supported warmth remain available controls.
Application night mode does not select native illumination presets, copy or
restore light profiles, or change ambient automatic brightness. R1's stable
illumination report does not establish absence of every hardware frontlight
transient.

USB takeover ends application ownership and restores the firmware. The user explicitly skipped USB testing in the current physical round, so this behavior remains unaccepted. Launcher recovery cannot survive `SIGKILL`, kernel failure, or power loss. A stale `/tmp/weread-launcher.lock` must be investigated before a new launch; the script does not delete another process's lock or guess at service restoration. Device acceptance must assess real panel refresh, touch, firmware service behavior, sleep/wake, USB transitions, and exit restoration.

## Source references

- [KOReader launcher at `7649e93f5ee2a5dfc3c69bacf0385aac37352949`](https://github.com/koreader/koreader/blob/7649e93f5ee2a5dfc3c69bacf0385aac37352949/platform/kindle/koreader.sh): firmware version source, `statusbar`, `awesome` stop/continue, and restoration patterns.
- [Jobman launcher at `9727c0e0a060c5d7e6dfeae2d572b69b6f556753`](https://github.com/KindleTweaks/jobman/blob/9727c0e0a060c5d7e6dfeae2d572b69b6f556753/companion/dist/documents/jobman.sh): detached document launch and `powerd` screen-saver/USB event observation.
- [SH_Integration header parser](https://github.com/KindleModding/sh_integration/blob/adb7ef5c570a25c76fd64e94837ae0f590bd3b9c/utils/utils.c) and [extractor](https://github.com/KindleModding/sh_integration/blob/adb7ef5c570a25c76fd64e94837ae0f590bd3b9c/extractor/main.c): the first-six-lines Icon metadata contract and native catalog thumbnail handoff.
- [Jobman KPM manifest at the same revision](https://github.com/KindleTweaks/jobman/blob/9727c0e0a060c5d7e6dfeae2d572b69b6f556753/companion/jobman_1.2.2_kindlehf/manifest.json): candidate manifest shape only.

These are static source references. This project's launcher has not been accepted on a physical Kindle merely because a reference project reports device tests.

## Development archive

After staging, `python3 scripts/package-development.py` creates
`dist/weread-kindle-0.2.0-dev.zip` and a SHA-256 sidecar. This private development
handoff contains the ARM application, native frame guard, launcher, configuration
examples, native query helper, and notices. It is not a published KPM release package. The frame
guard is an explicit executable input and digest target; the removed Wi-Fi
helper is not. The archiver never collects `data/`, runtime state, credentials,
downloaded books, or private research directories.

The query helper is also a required executable input and checksum target,
bringing the current development bundle to 37 public members. Its runtime
absence still permits the bounded legacy query path; a release handoff must
include the checked helper. Existing 36-member evidence below remains historical.

For source-bound comparisons after copying sources or reusing a target cache,
clean the application and modified backend packages in an explicitly owned
cache before the authoritative ARM build. Preserve logs and compare produced
binaries as well as source manifests. The native-query record documents a
read-only-cache-overlay audit; another task's cache must not be cleaned.

## Verification

On 2026-11-03 (Asia/Shanghai), both shell files passed `sh -n` on the designated `test-env` Linux host. Six isolated launcher tests passed there in 11.202 seconds. The tests cover refusal before service changes, application arguments and approval metadata, successful and failing exit cleanup, preservation of a previously stopped status bar, Windows configuration line endings, and power-event interruption.

The harness substitutes temporary firmware paths, a harmless character device, and stub service commands. These historical results establish fixture behavior only; they do not establish framebuffer operation, Kindle firmware integration, or physical-device compatibility.

The recorded full isolated launcher fixture run passed 50 of 50 cases in 205.691 seconds. Its log is `test-env:/tmp/weread-native-queries.iYZFwu/launcher-fixtures.log`; the tested launcher source SHA-256 is `0226f613b834862c229bf72e987ef441a2f523c84081d6cab46ee5bc39465ed4`. These historical fixtures included native-settings paths that are no longer product features.

The preceding isolated launcher run on `test-env` under `/tmp/weread-native-failure.pwWnI0`, after removal of unsupported native cancel assumptions, passed 48 of 48 cases in 199.782 seconds. It included normal exit, sleep, USB, and application-generation regressions. Opening failure or an interface that never becomes mapped before the opening timeout left firmware display/input ownership intact and exited without restarting the application. USB fixture coverage does not change the explicitly skipped physical USB gate.

The recorded 235 core tests passed. Remote `file` and `readelf` inspection identified the `2b39140b` ARM executable above as stripped, statically linked ELF32 ARM EABI5 with no dynamic section. It executed in the guest with the launcher identified above. Later physical and overlay-candidate evidence is tracked separately in [Physical testing](../../docs/PHYSICAL_TESTING.md).

The user-removed Wi-Fi experiment retains its 17 synthetic checks, read-only Scribe probe, private-mock checks, and VM records as history. This includes the `095f` overlay candidate and the later application `582b72345d863e918e403457cd32ef25c1efc8b8dce314027930df6f2fc0880d` / helper `3ec60abc4b335cfbbd23bfe4265aadae67fd52f55446a4da5eabe6c72f75f4da` pair. The former helper's glibc/OpenLIPC ABI work and empty-enterprise-flag repair are not current product requirements or pending connection work. See [Verification](../../docs/VERIFICATION.md) and [Platform implementation](../../docs/PLATFORM.md) for the archived boundaries.

The physical experiment identifies a first-generation Scribe released in 2022 on firmware 5.19.5, running demo data offline. Executable `61fa9afd1b5b914d82ee1e20c47cd962891c7e29a028695581ea21e82e3c5c90` exercised Library navigation, Reader page turns and font-size changes, active exit, and persistence of one real saved note. Its earlier sleep interruption exited 143 and restored the stock UI and touch input. That result does not accept the latest checkpoint-and-restart resume path.

Intermediate executable prefix `9a13abe6` introduced startup feedback, the default body view, and sleep-recovery implementation. It does not establish same-position resume acceptance. The user explicitly found its drag-selection behavior insufficient; it is not acceptance of continuous drag selection. The user's separate Wi-Fi/Quick LIPC observations are retained as history of the removed experiments.

The earlier Scribe 2022 firmware 5.20.1 emulator executable `daae495cbca99690e6a6bf745b2ba447cb1293dbfb859c0d2ce92a8a9903c3b3` showed continuous selection during held QMP contact and matching light/dark body text masks. Its native-settings trace mapped quick settings and released application input, but the observed native XInput path had no QMP touch events. Native navigation left `activeView` empty, so the supervisor withheld application restart. This failed trace is retained as historical evidence.

The recorded `2b39140b` / `0226f613` run used unchanged XInput, input grabbing, and input-driver behavior. It separately captured the saved dark startup page and continuous held-contact selection. New changed-region bounding-box width (px) measurements were 49, 341, 827, 1,604, and 438 on reverse movement; cross-line growth was evidenced by the bounding box's vertical extent. Switching to light mode produced a body text-mask match of 1.0 against dark mode.

Reader to native Quick and a real close tap returned application generation 1 as generation 2, with Reader body ROI pixel difference 0 and dark-background samples 0 before and after. An early close tap at about five seconds had no effect before the panel completed drawing; the same point worked after complete drawing. This is not a general native-QMP limitation or evidence of an input-restoration defect. Settings to the native Wi-Fi list and QMP Done returned generation 3 as generation 4, with Settings content ROI pixel difference 0 and no network change.

The same run exercised actual power-daemon sleep and wake from font size 38, wide margins, and page 2 of 2 of the Lantingji Xu passage. The resume acknowledgement matched generation 2, saving `chapter_index=1` and Unicode anchor 150. Native wake events returned generation 3 with original-text ROI pixel difference 0. Settings exit and confirmation then ended the application, removed its lock, and left `statusbar` running. The application log had four geometry lines and no display-feedback error; no process exit code was recorded.

The recorded reports are `quick-return-report.json`, `wake-anchor-report.json`, `wifi-return-report.json`, and `drag-report.json` under `test-env:/root/weread-emulator/artifacts/ux-extended-final/`, with the corresponding captures. These retain their original executable and environment identity; the Quick/Wi-Fi cases now describe user-removed experiments. See [Platform implementation](../../docs/PLATFORM.md) and [Verification](../../docs/VERIFICATION.md) for details.

Guest boot recovery appended `|| :` only to the final `platformmetricsd-send-notification reboot reboot` command in `/etc/upstart/system_setup.conf`. With Minerva disabled, the 65,584-byte notification queue exceeded its 65,536-byte limit, making the original command return 255 and block boot. The queue was not cleared, no application or boot events were fabricated, and the guest root filesystem is read-only again. The earlier six-case Scribe run did not contain this guest patch and retains its original environment record. See [Scribe 2022 emulator](../../docs/SCRIBE_EMULATOR.md) for the environment delta and recovery report under `test-env:/root/weread-emulator/artifacts/scribe1-system-setup-recovery-20261103T195754Z`.

Current Reader and hardware acceptance is recorded per executable in [Physical testing](../../docs/PHYSICAL_TESTING.md) and [Verification](../../docs/VERIFICATION.md). Reader brightness, night mode, startup feedback, continuous selection, and sleep behavior remain in scope. USB remains explicitly skipped. Quick and Wi-Fi-helper records are history, not outstanding product deliverables, and do not complete overall acceptance.
