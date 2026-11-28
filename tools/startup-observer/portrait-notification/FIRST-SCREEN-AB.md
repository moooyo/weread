# First visible Library screen: matched notification A/B

**Status: offline engineering preflight only.** This is separate from the
completed notification diagnostic and from earlier comparisons. Physical
performance is unmeasured. There is no physical entry point: each frozen
shell exits before dispatch, and the freezer requires a network namespace
with only loopback. Do not remove the fence to run on a Kindle. The separate
[camera-independent driver study](DRIVER-AB.md) uses the matched materials to
measure software takeover and driver completion, not the visible endpoint.

## Matched experiment

- A uses the original long polling wait at initial display takeover; B
  allows the completion-file watcher to wake that wait. Both still read and
  validate the same owned numeric completion file and retain the independent
  deadline, fallback, and retirement checks. The detailed diagnostic
  publisher and watcher are **not** in either arm. A B run with zero hints
  remains eligible if its other checks pass. The ordinary helper's counters
  are not exhaustive evidence of internal watcher outcomes.
- Both arms use the same startup trial app, frame guard, query helper, original
  byte references, selector, and 15-entry public Library database with cached
  thumbnails. The freezer compares actual archive bytes and metadata member by
  member; the only allowed difference is one flag on the initial takeover in
  the launcher. Ordinary packages and private data are not inputs to a visit.
- On the target Scribe, use the same ordinary card in the native Library,
  identical view and display conditions, and matching portrait rotation within
  each pair. A same-generation direction-capable calibration is required;
  fixed fallback and mismatched or unverified poses do not qualify. Recreate
  the same disposable seed on each launch and avoid a reboot, global cache
  flush, background activity change, or navigation between arms. Keep both
  arms' cache and starting conditions the same; flag deviations rather than
  changing the plan after seeing results.
- Freeze two warmups (A then B), then four measured pairs (`AB`, `BA`, `AB`,
  `BA`). Do not include warmups in medians, replace slots, change labels, or
  cherry-pick on hint counts. A missing, failed, or unreturned slot prevents a
  complete comparison. The exact original installation fingerprint comes from
  the latest fully audited handback. It is an expectation, not a new device
  observation; a live controller would have to prove it and the original
  document/supervisor bytes again before navigation. Native return, original
  identity, byte audit and closure of the owned transaction remain independent
  of frame or camera evidence.

## Endpoints and what is not measured

Record the synthetic stock Library card release bracket on device
`CLOCK_MONOTONIC`, and the same complete, populated Library draw, accepted
`SEND`, and real `WAIT` for its positive marker. `WAIT` must be uncached,
match this `SEND`, and show no collision. The collector reads existing output
only; it does not refresh, wait on the driver, or collect the detailed
publisher trace. Its private snapshot binds the visit label and verified
submission to the live GUI. Schedule the auxiliary read after the optical
observation window, while the same GUI is still alive and before stop, to
keep collector activity outside the measured interval. An incomplete or
different submission cannot be filled with a different visit's records.

The primary endpoint is **synthetic release to the first visibly complete
Library frame, minus the visible startup splash dwell in the same launch**.
The frame must show the normal navigation and populated public Library;
placeholders for covers are allowed. A QR login, blank frame, splash, or
later screenshot is not the endpoint. Report release-to-visible, visible
splash dwell, and release-to-driver-`WAIT` separately. The splash worker's
`finish()` timestamp is only a software handoff. Neither framebuffer bytes
nor a driver return establishes what the panel was displaying at that time.

The following capture is **proposed, not qualified**:

1. Record the panel continuously from before card release through the stable
   Library frame with a fixed exposure, stable viewpoint, sufficient cadence
   and a shared or calibrated time reference. Use an optically visible sync
   marker tied to device monotonic timestamps, or an equivalent measured
   synchronization mechanism, outside the critical launch interval. Verify
   offset, worst-case drift, timestamp domain, exposure uncertainty, and frame
   continuity in a dry run and around each visit. An SSH timestamp or the
   camera's nominal frame rate alone is not synchronization.
2. Bracket the first visibly recognizable splash, its disappearance, and the
   first complete Library appearance between adjacent exposures. Confirm
   Library persistence in following frames without moving the endpoint to the
   confirmation frame. Include exposure and synchronization uncertainty. The
   draft acceptance budget allows at most 40 ms per final event bracket; a
   gap, obscured panel, unresolved ordering, or unobserved splash is not zero
   dwell. The splash can disappear in the same frame interval that the Library
   appears, provided the capture resolves their order.
3. Bind all three brackets to the same visit, accepted Library update and
   synthetic release. Use conservative interval arithmetic. Positive A-minus-B
   means B is faster. The proposed decision rule requires positive lower
   bounds in at least three of four visible pairs, a positive visible median
   lower bound, and a nonnegative driver `WAIT` median lower bound. Software
   proxies cannot satisfy the visible rule. No capture configuration or
   footage has been qualified; synthetic brackets exercise arithmetic only.

## Offline verification

On `test-env`, 95 existing host and shared-lock regressions passed, and all
13 focused cases passed under GNU tools and again under BusyBox. The ARM
reader rebuilt byte for byte from the reviewed source. An isolated OpenSSH
replay sent both actual candidate archives: eight controls covered exact
bytes and EOF, short EOF, partial stalls, and full-size streams without EOF.
Only exact closed streams were promoted. These checks do not qualify a
camera, a physical launch, or the user's visible endpoint.

## Reproduce the offline fence

On the designated Linux worker, use a fresh mode-0700 directory. Supply the
read-only, low-overhead A/B material root, the last fully returned diagnostic
visit directory, the verified static ARM receiver, and the reviewed BusyBox.
The freezer reuses artifacts as inputs, not old results or authorizations.

```sh
for action in seal verify; do
    unshare --net python3 -I -B "$TOOLS/portrait-notification/freeze_first_screen.py" \
        "$action" --work "$WORK" --retained "$RETAINED" --returned "$RETURNED" \
        --receiver "$RECEIVER" --busybox "$BUSYBOX"
done
```

The output under `first-screen-ab` has two byte-checked archives, ten fresh
labels and guarded headers, the expected original installation record, and
`preflight.json`. The receiver budget is 240 seconds and the host SSH install
budget is 330 seconds. These are engineering install limits, not latency
samples. There is no `visit`, `recover`, lease, credential, or optical
admission path in this tool. Do not use the historical material's controller.

In addition to the GNU and BusyBox syntax checks, run the focused suite in a
private PID, mount, and network namespace on that worker. It uses synthetic
GUI/frame markers, the real host framing and request path, independent native
return checks, and explicit refusal of every sealed shell entry. Repeat with
the reviewed BusyBox applets on `PATH` and `WEREAD_TEST_BUSYBOX=1`. Keep the
private namespace shell alive as the test process's parent.

```sh
unshare --mount --pid --fork --mount-proc --net --propagation private sh -eu -c '
    mount -t tmpfs -o mode=1777 tmpfs /tmp
    TMPDIR=/tmp python3 -I -B "$@"
    : keep-private-parent
' fixture "$TOOLS/portrait-notification/test_first_screen.py" "$WORK/first-screen-ab" "$BUSYBOX"
```

The next gate is a qualified same-clock visible capture. After that, a
separate review must integrate and verify a guarded physical controller and
establish a fresh live installation check, authorization and exclusive device
handback. This offline batch is never a substitute for that gate.
