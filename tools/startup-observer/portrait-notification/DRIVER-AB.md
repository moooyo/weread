# Camera-independent startup notification A/B

This measures the effect of replacing long waits in the initial display takeover
with an owned completion-file notification. It does not measure optical first
screen, and cannot validate the visible loading dwell or subtract it. The
[optical plan](FIRST-SCREEN-AB.md) is a separate acceptance gate. Do not mix in
physical diagnostics, earlier attempts, emulator samples, or historical results.

## Design and decision

Use the matched, low-overhead archives and the same schedule as the offline
plan: A polling, B notification; warmups A then B (excluded); measured pairs
`AB`, `BA`, `AB`, `BA`. The only launcher difference is the first `take_display`
argument. Both use a fresh, identical public shelf, verify the ordinary stock
Library card path, and retain numeric completion validation and normal fallback.
Use matching portrait and statusbar paths within each pair. A valid B that never
received a hint still counts. A refused, interrupted or unreturned slot stops the
series; never reopen it or fill it with a result from another run.

- **Primary:** shell `cover_ready` to `display_ready`, spanning the first
  takeover. Samples are from the same `/proc/uptime` clock, floored to 10 ms.
  Each single span is conservatively bounded by its nominal difference ±10 ms
  (lower bound never negative).
- **Mechanism check:** `portrait_call` to `portrait_return` for the whole owned
  portrait command. Require the authoritative completion read and retirement,
  not just watcher activity. This is measured in the same shell clock as the
  takeover. A watcher hint is not a successful command result.
- **Downstream:** synthetic stock-card release to the populated Library frame's
  `SEND` acceptance, and separately to the matching uncached positive `WAIT`.
  Both use device `CLOCK_MONOTONIC` and the same release bracket. Do not
  subtract a shell uptime timestamp from a monotonic timestamp; both clocks
  produce their own durations. The auxiliary reader runs after normal frame
  submission and only reads the existing observations. It never forces a
  redraw or a driver `WAIT`.

Use A-minus-B intervals within each pair. The bounds include timestamp
quantization or the input bracket; they are not sampling confidence intervals.
Declare an observed takeover improvement in this batch if at least three of
four paired lower bounds and the paired median lower bound are positive.
Declare no improvement observed if at least three upper bounds and the paired
median upper bound are nonpositive. Otherwise report inconclusive. Separately
report the downstream `SEND` and `WAIT` differences, whether they have the same
sign, and their bounds. Four pairs cannot establish general device behavior.
Any extension needs a fresh balanced block with frozen labels and an analysis
rule set before dispatch. Do not stop or select a pair based on a hint.

## Physical pilot: stopped during warmups

On November 28, 2026, two warmup launches returned on Kindle Scribe 2022,
firmware 5.19.5. Both reached a verified populated Library submission and
passed original installation identity and byte audits, native restoration,
owned stage absence, and owner/token release. No recovery remained pending.

| Warmup | Release to application submission witness | Launcher takeover | Release to matching driver `WAIT` |
| --- | ---: | ---: | ---: |
| A (polling) | 6.578815–6.579824 s | 1.400–1.420 s | 6.944376–6.945386 s |
| B (notification) | 6.368130–6.369470 s | Unavailable | Unavailable |

B's auxiliary read was refused with `diagnostic_read_refused`. The receipt
cannot distinguish a path, identity, record or framing refusal; it is not
proof that the watcher failed. The application witness is not an optical
endpoint or the raw driver `SEND` timestamp. A was returned at 22:28:18 and
B at 22:33:47 (Asia/Shanghai). Warmups are not samples. There were zero
measured pairs and no estimate of the treatment effect. The original trial
archives and physical receipts stay private.

## Replacement warmup and offline refusal localization

A separately authorized replacement stopped at the A polling warmup. The
actual Scribe 2022 / 5.19.5 accepted a populated Library frame and produced the
application submission witness at 7.066375–7.067562 s after synthetic release.
The auxiliary collector still returned `diagnostic_read_refused`, before any
usable driver snapshot reached the host. A returned at 22:59:10 Asia/Shanghai,
with the original installation unchanged, native state restored, owned stage
absent and no pending write or token. B did not start. No formal pair was run;
this is not evidence that either waiting strategy improved startup.

The retained receipts did not capture the auxiliary SSH exit, the header
checkpoint, or the collector entry checkpoint. On isolated OpenSSH, a short
header (64), a collector refusal (1), and a signaled GNU or BusyBox watchdog
(reported as SSH 255 by the old wrapper) all mapped to `diagnostic_read_refused`.
The old physical records cannot distinguish those cases. A successful install,
submission, and later cleanup use separate SSH commands and do not establish
that this particular read arrived or completed.

In a separate Scribe 5.20.1 firmware guest, an older byte-at-a-time read with
an exact header once hit the host limit with the command checkpoint but no
header checkpoint. This is a reproduced transport failure mode, not a
retrospective diagnosis of either physical refusal. The auxiliary loader now
fills a single exact block despite short reads and does not wait for EOF after
that block. The ordinary request and archive install framing are unchanged.

The auxiliary reader reports only a fixed progression: remote command seen,
complete header accepted, collector entered, and a numeric remote exit if the
outer shell reaches it. It keeps both the SSH and device status when observed;
an SSH status alone does not prove a remote exit or watchdog cause. The
watchdog deadlines are unchanged. Stage and shell identity, the submission
anchor, and GUI binding must still pass before the reader emits data. The
reader checks the closed request's absent paths without reacquiring its
observer flock; normal stop and restoration still check that the channel is
idle. The same-launch categories distinguish missing direction or wait data,
matched frame, and the launcher traces without exporting raw stderr, rejected
rows or private identities.

On `test-env`, 101 host regressions, ten driver tests each with GNU and
BusyBox, 19 detail-collector regressions, and ten OpenSSH controls passed.
The 5.19.5 ARM BusyBox under QEMU user-mode read the exact and short headers.
The isolated Scribe 5.20.1 Dropbear guest passed six read-path controls with
the block loader and was removed. These are readback checks, not optical or
startup samples. No physical device was contacted and no new batch was sealed.
Any follow-up needs a fresh visit and separate authorization.

## One-shot collection check

`run_collection_check.py` prepares one A (polling) visit with a fresh label and
purpose `portrait-driver-collection-check`. It uses the unchanged public A
archive and the latest fully audited handback as the expected original. This
is not proof of the current installed files: the runner still checks their
identity and bytes before `prepare` can navigate. No B arm or next slot exists.

The only pass is a same-launch, populated Library submission followed by a
valid snapshot of takeover, the owned portrait command, `SEND` and matching
uncached `WAIT`, then independent release with native state restored and the
original files verified. The visit remains `not_timed` even on success. A
snapshot failure keeps its bounded reason separate from handback; recovery is
close-only with the original token and does not retry collection. Do not mix
this visit into the A/B, use it as an optical sample, or reopen its label.

On `test-env`, the `seal` and `preflight` actions require network isolation.
Use a fresh private worker, the immutable offline A/B material, the retained
returned driver worker and the reviewed BusyBox:

```sh
unshare --net python3 -I -B "$CHECK" seal --work "$WORK" \
    --material "$OFFLINE_MATERIAL" --returned-work "$RETURNED_WORKER" --busybox "$BUSYBOX"
unshare --net python3 -I -B "$CHECK" preflight --work "$WORK" --material "$OFFLINE_MATERIAL"
```

Preflight does not create an attempt or read credentials. The one-shot
operator requires a plan-bound offline receipt covering stage/install framing,
read framing, the firmware read rehearsal and isolated transaction controls.
Device authorization and explicit handoff are separate requirements. If both
are supplied later, use the same frozen worker and shared lock for the one
visit; a successful verification does not authorize an A/B or a deployment.

The sealed one-shot passed 101 host regressions, seven transaction tests each
under GNU and BusyBox, four ARM loopback install controls, ten loopback read
controls, and four read-wire controls through the isolated Scribe 5.20.1
firmware's Dropbear. The first guest attempt failed before boot because the
Unix socket path was too long; the shorter-path rerun passed and removed its
guest disk. The guest read checks use synthetic outcomes, not a physical
Library launch. No device connection, lease or formal sample was made.

## First formal batch and collector exit

On November 28–29, 2026 (Asia/Shanghai), both warmups and the first measured
`AB` pair qualified on the Kindle Scribe 2022 / 5.19.5. The next B reached a
verified populated Library submission, but the auxiliary read was interrupted
and produced no qualifying snapshot. The batch stopped with **one of four
pairs**; all five visits independently restored native state and returned with
unchanged original files. The first pair's A-minus-B intervals were:

| Endpoint | A-minus-B |
| --- | ---: |
| Initial takeover | +130 to +170 ms |
| Owned portrait command | −70 to −30 ms |
| Release to driver `SEND` | −140.078 to −138.104 ms |
| Release to matching driver `WAIT` | −139.946 to −137.971 ms |

The takeover saving in this one pair did not carry over to `SEND` or `WAIT`.
The batch cannot decide whether notification waiting improves takeover. It
never measured optical first screen or visible loading dwell.

The interrupted B accepted the full 118,419-byte script and entered the
collector. The terminal device receipt and SSH exit both reported 137, without
a specific refusal. The old collector checkpoint preceded ownership and GUI
checks. The host timestamps bracket completion of submission through completion
of `stop` (21.023 s on the failed B versus 18.181–19.587 s on the four successes);
that interval does not measure how long the collector ran. In the four
successes, the validated driver `WAIT` preceded the on-device submission witness
observation by 4.701–10.367 s. The interrupted B has no `WAIT` record; the
successes do not prove where it stopped.

Isolated controls reproduced that same terminal status both when a watchdog
expired and when the command received an early `SIGKILL`. Artificial delays
in the entry proof, GUI checks, frame read, and launcher-log reads reproduced
the old coarse checkpoint. BusyBox also reproduced a separate framing defect:
when it killed the watched shell, an old collector subshell could publish rows
after the terminal receipt. The physical receipt was well framed, so this
second finding does not explain that interruption.

The revised auxiliary reader records the last entered stage (entry guard,
submission anchor, initial GUI binding, frame snapshot, GUI recheck, either
launcher log, or final GUI proof). The frame snapshot stage includes checks
around the existing `WAIT` evidence, not a second driver call. The outer shell
brackets the watched command with `/proc/uptime` at 10 ms resolution, excluding
the header read; the host separately records monotonic SSH read time. Only
elapsed values and fixed categories are retained on failure. A span near the
12-second budget is consistent with the watchdog, not proof of who sent the
signal. The watched shell alone publishes the snapshot; finished reads in its
children cannot publish a late snapshot. The device/host read budgets remain
12/25 seconds. The guards, payload limits, sample admission, and independent
native return are unchanged. This does not resolve the historical physical
exit or authorize opening another slot.

On `test-env`, 103 host regressions, 12 driver cases each with GNU and BusyBox,
25 related collection cases, and seven one-shot plan and transaction cases
passed. Four additional BusyBox delay controls reported distinct stages and
completed native return in the isolated fixture. Nine OpenSSH loopback controls
passed with GNU, native BusyBox, and the 5.19.5 ARM BusyBox under QEMU user-mode.
Six isolated Scribe 5.20.1 Dropbear controls passed with full-size headers.
The injected early kill and watchdog each returned 137 in the frame snapshot
stage; their device brackets were 0.11 s and 12.31 s, respectively. The firmware
fixture needed integer sleeps; its unsupported fractional sleep had returned
without exercising the watchdog. The firmware guest was removed. The offline
preflight also accepted all ten regenerated A/B headers without starting a
visit. These are engineering checks, not physical measurements.

## Rebound batch: interrupted during final GUI proof

On November 29, an independent read-only visit compared the stock entry,
production supervisor and full ARM ELF byte for byte with the accepted
`a48d030` deployment. All three matched and their identities stayed stable.
The visit neither installed nor started the app and returned at 11:54:32
Asia/Shanghai. The new seal used that independent receipt, not the failed
warmup's observed inode values. The previous baselines and receipts remain
unchanged.

The rebound batch passed both warmups and one formal `AB` pair on Scribe 2022
/ 5.19.5. B saved 30–70 ms at initial takeover and 110–150 ms on the owned
portrait command but was 280.234–282.475 ms slower to `SEND` and
279.536–281.778 ms slower to matching `WAIT`. The next B submitted a populated
Library frame, but the collector entered `final_gui` and exited 137 after
12.07 s on-device (12.683 s on the host). This is consistent with the
12-second watchdog. It is not a measurement of how long the final check took:
the device span includes all preceding collection work. The frame and both
launcher reads had returned, but no admissible snapshot was emitted. All
five visits passed independent stock restoration and original-file audits.
The last return was at 12:21:17 Asia/Shanghai. This batch ended at **one of
four** formal pairs; do not aggregate it with the older incomplete batch or
reopen any used slot. Neither result measures ink or visible loading dwell.

The driver-only collector now performs its full live GUI verification before
opening the frame log and immediately before publishing. The same saved
session tuple must match both; intermediate checks retain the pinned lock,
stage identity, end-intent check, exact submission anchor, and the frame and
trace file constraints. The normal stop and optical collector retain their
existing full proofs. The command deadlines, required same-frame evidence,
and qualification rules are unchanged. This adjusts the collector, not app
startup or the production package.

An isolated delay replay made the old six-proof path exceed the existing
12-second budget after entering `final_gui`. With the same delay rule, the
new two-proof path completed and safely returned. Regression controls reject
a changed final GUI and a different final session. Neither the injected
delays nor the saved device receipt attribute the exact physical runtime to
one specific probe. A fresh physical run is still required.

On `test-env`, 103 host tests, 15 driver tests each with GNU and BusyBox,
13 related collection and ordinary-close tests, six loopback read controls,
and six isolated Scribe 5.20.1 Dropbear controls passed. All ten regenerated
headers passed offline preflight; the install and closeout code compared
byte for byte with the rebound batch. No physical visit used the new reader.

## Completed two-proof batch and the missing pre-draw interval

On November 29, the two-proof collector completed both warmups and all four
prespecified `AB / BA / AB / BA` pairs on Kindle Scribe 2022 / 5.19.5. The
warmups were excluded. All ten visits returned, with final native handback
at 13:34:45 Asia/Shanghai and no pending cleanup. B improved takeover in all
four pairs, with a paired median saving of 40–80 ms. Median savings were
25–65 ms for the owned portrait command, 131.8–134.1 ms to `SEND`, and
131.5–133.8 ms to matching `WAIT`. The final pair reversed both downstream
savings; actual visible first screen and loading dwell were not measured.
Do not treat interval bounds as sampling confidence or mix earlier incomplete
batches into this result. The ordinary launcher still uses polling.

The last pair's B-to-A delay at `SEND` was 315.2–317.4 ms. Of that,
301.5–303.8 ms was already present at Library draw begin. The duration from
`SEND` to matching `WAIT` differed by less than 0.1 ms. The earlier, coarse
launcher trace showed 150–190 ms of B delay before the takeover despite a
10–50 ms saving inside it. The endpoints did not locate the rest: there was
no same-clock launcher-entry or display-ready boundary in the frame snapshot.

The [pre-draw diagnostic](PRE-DRAW.md) supplies those missing boundaries
and retains the application stages the trial ELF already records. Its offline
materials are not runnable on Kindle; the separate
[two-visit physical result](PRE-DRAW.md#physical-diagnostic-result) is not part
of the completed comparison. In those two launches B was already slower at
takeover, unlike the last formal pair. The new intervals diagnose those visits
without assigning a cause to the historical reversal.

## A/B execution gates

Use a new private worker directory on `test-env` with the reviewed source staged
under `src`. The original optical-preflight headers and packages remain
unchanged and non-runnable. The derivative driver-only manifest binds the
same order, fresh labels, exact archives and regenerated headers; only this
separate runner uses them. Run `seal` and `preflight` in a network namespace
with only loopback.
The focused fixture exercises the bounded reader, invalid records, prior-byte
and identity guards, and native return without contacting Kindle. On
`test-env`, 95 host/lock regressions, eight focused tests each with GNU and
BusyBox, and eight ARM loopback SSH controls passed. Both earlier Scribe
5.20.1 receive/manifest results were bound by exact comparison of the archives
and executed install fragments. The separate diagnostic regression also
passed all 19 GNU cases after two runs hit their outer harness time limit.
None of these are physical startup samples.

```sh
for action in seal preflight; do
    unshare --net python3 -I -B "$DRIVER" "$action" \
        --work "$WORK" --material "$OFFLINE_MATERIAL" --busybox "$BUSYBOX"
done
```

Only after Linux verification and explicit device authorization and
coordination, invoke `visit` with the next untouched `--slot` and
`--handoff-confirmed`. Provide one line on private standard input, not a
credential argument or a saved credential file. Each visit independently takes
and releases the [shared file lock and owner/token barrier](../../kindle-physical/README.md).
The 240-second receive and 330-second SSH install fences are not startup
metrics. Recheck all three real installation identities and before bytes
before the trial can navigate. No other installation should occur between
arms. An unconfirmed return blocks the rest of the batch and can only be
recovered using the same slot, original token and exact recorded worker.

Run `report` with the same worker and material to summarize verified returned
slots. Warmups and any incomplete pair stay out of the median. A missing
observation can return a fixed, same-launch refusal category without exposing
rejected bytes or modifying cleanup; admission still requires a full record.
Preserve the private operation and snapshot receipts and separately check lease
return; never publish raw logs, installation identities, or user content.
