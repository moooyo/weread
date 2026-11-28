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
