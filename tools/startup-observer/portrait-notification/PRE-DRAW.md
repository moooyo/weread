# Library pre-draw diagnostic

The four complete driver-only pairs remain the formal result. The final
pair reversed the driver endpoint even though notification waiting shortened
its takeover. This separate tool locates elapsed time before Library draw;
it cannot retrospectively assign that pair's delay to a startup function.

## Trace boundaries

Use one device `CLOCK_MONOTONIC` clock for the following chain:

- XTest button release bracket to the existing `selector_enter` sample, then
  to the launcher entry. The selector sample is taken after its initial path
  check, before its main gate. It may fall inside the release bracket before
  XSync returns, in which case the lower bound is zero.
- Launcher entry to `display_ready`. The entry sample follows the successful
  owned entry record. The display sample follows `take_display` and precedes
  application launch. It is not a panel event. Both samples invoke the same
  frozen render-observer clock command. That adds two helper calls in each
  arm; the instrumentation cost is not subtracted.
- `display_ready` to Rust `main_enter`. This includes the remaining launcher
  work, app dispatch and executable startup; it does not isolate process
  creation time.
- `main_enter` to the qualifying `library_draw_begin`, including backend
  readiness, application attachment and store open, startup feedback join,
  window readiness, event-loop entry and input readiness. These stage names
  delimit work, not a causal attribution to any one component.

The tested ARM application already buffers these eleven milestones and emits
its trace only after the existing qualified frame and uncached `WAIT`. The
generator compares the ELF byte for byte with that retained build; no Rust
source or production package is changed. The new shell samples use separate
single-write files and do not replace the coarse `/proc/uptime` marks. Do not
subtract timestamps across those clocks.

The diagnostic collector uses the same bounded frame-log read and the same
initial and final GUI proofs. It checks three fixed shell records in the
owned stage, forwards only fixed application rows, and requires their order
between the same release and matched frame. Missing, linked, duplicate or
out-of-order evidence does not produce a pre-draw observation. It never issues
a redraw, refresh or extra `WAIT`. All intervals are software observations;
none measure visible loading dwell or ink settling.

## Offline preparation

On the designated Linux worker, use a fresh private workspace (`0700`), the
verified offline first-screen material, and the retained buffered-milestone
trial ELF. The BusyBox input is the reviewed worker binary. No existing seal
is modified.

```sh
unshare --net python3 -I -B "$TOOLS/pre_draw.py" \
    --work "$WORK" --material "$OFFLINE_MATERIAL" \
    --elf "$TRIAL_ELF" --busybox "$BUSYBOX"
```

This produces two diagnostic archives and fenced headers under `pre-draw`.
Every archive member outside the trial launcher has the same bytes and
metadata in both lanes. The launchers still differ only in the initial
`take_display` option. Both headers refuse every dispatch with `exit 64`;
this tool has no physical runner or timing-roster output. Do not strip the
fence for physical work or reuse those labels. A later physical diagnostic
requires separate preparation, verification, approval and exclusive handoff.
Do not count the diagnostic or emulator observations as A/B samples.

Run `test_pre_draw.py` in the same disposable PID, mount and network namespace
with a private `/tmp` as the [driver fixtures](DRIVER-AB.md#a-b-execution-gates).
Use the reviewed BusyBox applets and `WEREAD_TEST_BUSYBOX=1` for the second
pass. The fixture removes the dispatch fence only from its private translated
filesystem copy. Its transactions never access a real Kindle or lease.

## Separate physical diagnostic

`run_pre_draw_check.py` prepares exactly two new visits in `A, B` order.
It renders fresh stock visit headers from the original frozen template and
checks their executable bodies against the verified pre-draw headers. It
never modifies the offline fence or reuses its labels. Preparation takes
the previously verified pre-draw workspace and the completed driver worker;
the latter provides the expected original installation, not current
permission or evidence of current device availability.

```sh
unshare --net python3 -I -B "$CHECK" seal --work "$WORK" \
    --verified "$OFFLINE_PREDRAW_WORK" --returned "$DRIVER_WORK" --busybox "$BUSYBOX"
unshare --net python3 -I -B "$CHECK" preflight --work "$WORK" \
    --verified "$OFFLINE_PREDRAW_WORK" --returned "$DRIVER_WORK" --busybox "$BUSYBOX" --elf "$TRIAL_ELF"
```

Preflight must reproduce both archives byte for byte. Before `visit`, also
retain a private, read-only `pre-draw-rehearsed.json` binding that exact plan
to the successful exact-EOF install replays, full-size loopback and firmware
reads, isolated closed transactions for both lanes, and host regressions.
These checks never touch the shared lock. After user authorization and explicit
handoff, `visit --slot 0 --handoff-confirmed` runs A. Check its evidence and
handback before taking a separate lease for `visit --slot 1 --handoff-confirmed`.
Pass the same three workspace arguments and the approved private stdin to each
visit. Do not retry or replace an attempted slot. `recover` is close-only: use
`--work`, the interrupted slot, and explicit handoff. It verifies the local
script seal and reuses the original owner, token, journal and audit reference;
it does not need the other slot or upload material. `report` reads receipts
without using SSH or a lease.

If A refuses the original installation before navigation and safely returns,
stop that plan. A new plan may use `seal --readback ... --superseded ...` only
with a later, independently returned read-only comparison of all three public
production files against the approved deployment. The entry and supervisor
bytes must also match both trial packages' original references. No observed
inode from a refused visit becomes a baseline by itself. Use new labels and
preserve the failed plan and its receipt.

The install must reach exact EOF and independently retire. The original
identities and original launcher bytes are checked before navigation and on
return. The physical transaction saves only bounded, fixed record rows; the
report validates the timeline and calculates intervals after handback. Missing
or inconsistent trace evidence does not justify resampling. A and B comparisons
also require matching rotation and statusbar path. One fixed-order diagnostic
per arm can locate elapsed time in those launches; it cannot establish a
repeatable effect, recover timestamps for the historical final pair, or
measure visible ink. Neither visit is eligible for formal A/B qualification.

## Offline verification

On `test-env`, 103 host regressions and 27 related frame and handback cases
passed, as did six focused pre-draw tests each with GNU and BusyBox and six
loopback dispatch-fence controls. Both regenerated archives match the
retained inputs member by member except for the two startup samples in their
launcher. Both arms launched the exact retained ARM ELF on a loopback-only
Scribe 5.20.1 guest with the public shelf. Each produced the full sequence,
a populated Library submission and matching `WAIT`. The guest entry was a
controlled invocation with a synthetic release timestamp, not native card
admission. The guest and test data were removed. The original four-pair
result also reproduces unchanged. No physical device or shared lease was used.

The derivative two-visit plan reproduced both archives. On `test-env`, 103
host regressions and seven focused tests each with GNU and BusyBox passed.
The focused suite exercises A and B through closed stock transactions and
checks incomplete records, exact EOF, and plan-bound rehearsal gating.
Both full archives reached exact EOF and retired using the ARM receiver in
an isolated OpenSSH fixture. Six full-size OpenSSH controls included the
5.19.5 ARM BusyBox under QEMU user-mode. Six full-size read controls also
passed through an isolated 5.20.1 Scribe firmware guest, including an early
kill and expiry at the unchanged 12-second device watchdog. The 25-second
host read and 240/330-second install budgets were unchanged. The guest and
test data were removed. None of these checks counts as a physical visit.

The re-sealed runner passed 105 host tests and eight focused tests each with
GNU and BusyBox. New checks reject a same-size archive replacement at upload,
stop before acquisition if the operator stops during staging, and show that
close-only recovery uses the local script seal without the other arm or its
archive. The two re-sealed scripts matched the rehearsed physical scripts
apart from fresh labels; the transferred archive bytes were identical.

## Physical diagnostic result

On November 29, 2026, the initial A transaction accepted the full archive
but refused navigation because all three original inodes differed from the
old baseline. Their identities were stable during that visit, and the two
scripts passed byte audits. It returned at 20:25:32 Asia/Shanghai and did not
launch. B was not attempted in that plan. A separate read-only attempt matched
both scripts but did not complete the ARM ELF download; it returned at
20:32:31 and did not publish a baseline. A subsequent read-only comparison
sent the known deployment bytes to a bounded device `cmp` and matched all
three files through EOF, including the 95,315,752-byte production ELF. It
verified stable identities and native state and returned at 20:41:12. Nothing
was written to Kindle in either read-only visit. The cause of the inode
changes was not established.

Against that independently verified baseline, both fresh visits on **Kindle
Scribe 2022 / 5.19.5** used the stock Library card, the same populated public
shelf and the same instrumented trial ELF. Both used the 180° direction path
and stopped the statusbar. Both accepted exact receive EOF, produced a
complete same-launch trace with a populated Library frame and accepted
`SEND` / matching uncached `WAIT`, and passed native restoration, original
checks, owned-file cleanup and owner/token release. A returned at 20:48:09;
B returned at 20:54:28 Asia/Shanghai. No recovery remained. A recorded zero
notification waits; B recorded three waits, one hint, and zero errors.

| Diagnostic endpoint | A: polling | B: notification | B minus A |
| --- | ---: | ---: | ---: |
| Release to launcher entry | 1,288.121–1,289.239 ms | 889.690–890.659 ms | −399.550 to −397.462 ms |
| Launcher entry to display ready | 1,893.167 ms | 2,336.896 ms | +443.729 ms |
| Display ready to Rust entry | 122.939 ms | 49.892 ms | −73.048 ms |
| Rust entry to Library draw begin | 2,950.167 ms | 3,040.794 ms | +90.627 ms |
| Release to Library draw begin | 6,254.395–6,255.513 ms | 6,317.271–6,318.241 ms | +61.759 to +63.846 ms |
| Release to accepted driver `SEND` | 6,894.595–6,895.713 ms | 7,059.558–7,060.527 ms | +163.845 to +165.932 ms |
| Release to matching uncached `WAIT` | 7,259.870–7,260.988 ms | 7,424.682–7,425.652 ms | +163.694 to +165.782 ms |

The separate `/proc/uptime` trace places 220–260 ms of B's 360–400 ms
`cover_ready`-to-`display_ready` excess before the owned portrait command
began. The owned command itself took 50–90 ms longer. After draw began, B
spent 24.592 ms more rendering, 75.337 ms more writing the framebuffer, and
about 2.157 ms more from framebuffer write completion to accepted `SEND`.
`SEND` to matching `WAIT` was about 365 ms in both, differing by 0.151 ms.
The coarse and monotonic timelines are not subtracted from one another.
Release intervals bound the synthetic input event; they are not sampling
confidence intervals. The two extra clock-helper calls were not subtracted.

This explains where time went in these two launches, not why a particular
step varied or why the historical last formal pair reversed. The slowdown
had a different shape: in that pair B still saved 10–50 ms at takeover and
most of its driver delay was already present at draw begin. The two diagnostic
launches add **zero formal samples**. The four-pair takeover result stands;
no optical first screen or visible loading dwell was measured. Default
polling and the installed production application are unchanged.
