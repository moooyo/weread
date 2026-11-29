# Offline Library pre-draw diagnostic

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

## Verification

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
