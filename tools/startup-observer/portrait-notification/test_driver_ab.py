"""Exercise the camera-independent paired analysis and the real bounded device reader."""

import io
import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE),str(HERE.parent)]
import driver_ab as trial
import first_screen as frame
import freeze_first_screen as freeze
import run_driver_ab as run
import run_stock_ab_visit as runner
from test_collection import CollectionTests as CollectionFixture
from test_daily_render_device import LABEL, NONCE
from test_first_screen import FrameTests, frame_rows, wire


def shell_line(prefix, value, tag):
    return f'WEREAD_{prefix} {value//100}.{value%100:02d} {tag}'.encode('ascii')


def shell_rows(*, stop=True, clock=51_000_000):
    times = {key:clock+2*i for i,key in enumerate(trial.PARENT)}
    times.update(observer_child_published=times['observer_parent_registered'],
                 observer_stream_published=times['observer_permission'])
    parent = [key for key in trial.PARENT if stop or key not in ('status_stop_begin','status_stop_done')]
    lines = [shell_line('HANDOFF',times[key],key) for key in (*parent,*trial.CHILD)]
    at = times['epdc_mode_done']
    portrait = {key:at+i//2 for i,key in enumerate(trial.PORTRAIT)} | {'portrait_read_before':at+1}
    return lines, [shell_line('PORTRAIT_SHELL',t,k) for k,t in portrait.items()]


def device_snapshot(submission, **options):
    rows = frame_rows(submission, waits=options.get('waits',0))
    first = frame.SNAPSHOT
    rows[0] = trial.SNAPSHOT + rows[0][len(first):]
    handoff, portrait = shell_rows(stop=options.get('stop',True))
    return rows + handoff + portrait


class MetricTests(unittest.TestCase):
    submitted = FrameTests.submission

    def test_never_subtract_uptime_from_device_monotonic(self):
        rows = device_snapshot(self.submitted,waits=3)
        seen = trial.snapshot(wire(rows),self.submitted,'B')
        self.assertEqual(seen['takeover_ns'],[270_000_000,290_000_000])
        self.assertEqual(seen['portrait_command_ns'],[10_000_000,30_000_000])
        self.assertEqual(seen['release_to_send_ns'],[975,980])
        self.assertEqual(seen['release_to_wait_ns'],[1015,1020])
        self.assertEqual((seen['waits'],seen['hints']),(3,0))
        self.assertFalse(seen['optical_completion_measured'])

    def test_rejects_missing_ambiguous_stale_or_reordered_evidence(self):
        rows = device_snapshot(self.submitted)
        for change in (rows[:-1], rows[:9]+rows[10:], [*rows, rows[-1]],
                       [*rows[:9], rows[10], rows[9], *rows[11:]],
                       [rows[0].replace(LABEL.encode('ascii'),b'1'*16),*rows[1:]],
                       [row.replace(b'portrait_return',b'portrait_fallback') for row in rows],
                       [row.replace(b'510000.42 display_ready',b'509999.42 display_ready') for row in rows],
                       [row.replace(b'library_wait_complete 77',b'library_wait_complete 78') for row in rows]):
            with self.subTest(change=change[-1]), self.assertRaises((ValueError, KeyError)):
                trial.snapshot(wire(change),self.submitted,'A')
        with self.assertRaises(ValueError):
            trial.snapshot(wire(device_snapshot(self.submitted, waits=1)),self.submitted,'A')

    def test_fixed_refusal_categories_are_bound_to_this_envelope(self):
        rows = device_snapshot(self.submitted)
        wanted = b'WEREAD_DRIVER_UNAVAILABLE takeover_trace_unavailable'
        control = SimpleNamespace(read_portrait_diagnostic=lambda _: wire([rows[0],wanted]))
        self.assertEqual(trial.collect(control,self.submitted,'A'),{'status':'unavailable','reason':'takeover_trace_unavailable'})
        for header, body in ((rows[0].replace(LABEL.encode(),b'f'*16), wanted), (rows[0],wanted+b'\nforeign')):
            with self.subTest(header=header,body=body):
                control.read_portrait_diagnostic = lambda _: wire([header,body])
                result = trial.collect(control,self.submitted,'A')
                self.assertEqual(result['reason'],'invalid_same_launch_driver_snapshot')

    def test_balanced_pairs_and_prespecified_decision_exclude_warmups(self):
        slots = frame.schedule([f'{i+10:016x}' for i in range(10)])
        a = trial.snapshot(wire(device_snapshot(self.submitted)),self.submitted,'A')
        b = a | {'takeover_ns':[180_000_000,200_000_000]}
        series = [b,a] + [a if slot['lane']=='A' else b for slot in slots[2:]]
        for end in (0,1,2,3,4,9):
            result = trial.report_pairs(slots,series[:end])
            self.assertEqual(result['result'],'incomplete')
            self.assertEqual(result['measured_pairs'],max(0,(end-2)//2))
        result = trial.report_pairs(slots,series)
        self.assertEqual([row['order'] for row in result['pairs']],['AB','BA','AB','BA'])
        self.assertEqual(result['median_saving_ns']['takeover_ns'],[70_000_000,110_000_000])
        self.assertEqual(result['result'],'takeover_improved')
        self.assertEqual(result['visible_first_screen'],'unmeasured')
        self.assertEqual(trial.report_pairs(slots,[a]*10)['result'],'takeover_inconclusive')
        self.assertEqual(trial.report_pairs(slots,[b if slot['lane']=='A' else a for slot in slots])['result'],
                         'takeover_not_improved')
        with self.assertRaisesRegex(ValueError,'different_pair_display_path'):
            trial.report_pairs(slots, series[:3]+[b|{'statusbar_stopped':False}]+series[4:])


class DriverFixture(CollectionFixture):
    def setUp(self):
        super().setUp()
        self.receipt = self.attempt/trial.RECEIPT
        self.config |= {'purpose':trial.PURPOSE}
        # The fixture's original identity is from its disposable filesystem.
        original = self.call('absent','absent') | {'state':'original'}
        self.args.expected_installation = original
        idle = b'\nchannel_idle() (\n'
        self.assertEqual(self.base_program.count(idle), 1)
        base = self.base_program.replace(idle, idle + b'''    if [ "$mode" = portrait_diagnostic ]; then
        : >"$fixture/auxiliary-channel-lock-attempted"
        return 1
    fi
''')
        with patch.object(frame.stock,'check_arm_elf'):
            self.code = trial.device_program(frame.device_program(base,self.reader))
        (self.plan/'device.sh').write_bytes(self.code)
        self.invalid_ticks = False
        self.frame_missing = False
        self.expected_baseline = original

    def write_trace(self):
        return None

    def run_visit(self):
        def observe(transport, submission):
            payload = device_snapshot(submission,waits=2 if self.config['lane']=='B' else 0)
            if self.invalid_ticks:
                payload[-1] = b'unrelated private output'
            data = self.stage/'arm/data/logs'
            data.mkdir()
            if not self.frame_missing:
                (data/'application-bootstrap.log').write_bytes(wire(payload[3:9]))
            (self.stage/'portrait-notice').write_bytes(wire(payload[2:3]))
            (self.stage/'startup-handoff').write_bytes(wire(payload[9:33]))
            (self.stage/'portrait-shell').write_bytes(wire(payload[33:]))
            calibration = self.lock/'native-portrait-calibration'
            calibration.write_text(f'1:{NONCE}:U:0\n'); calibration.chmod(0o600)
            return trial.collect(transport,submission,self.config['lane'])
        with patch('sys.stdin',SimpleNamespace(isatty=lambda:False,buffer=io.BytesIO(b'fixture-only\n'))):
            return runner.execute(self.args,diagnostic_verifier=lambda *_a,**_k:(self.config,self.code),collect_diagnostic=observe)


class LiveShapeTests(unittest.TestCase):
    """Use isolated namespace fixture instances without inheriting historical tests."""
    def apply(self, scenario):
        case = DriverFixture('runTest')
        try:
            case.setUpClass(); self.addCleanup(case.doClassCleanups)
            case.setUp()
            scenario(case)
        finally:
            case.doCleanups()

    def test_same_launch_snapshot_is_retained_only_after_handback(self):
        def scenario(case):
            case.config['lane'] = 'B'
            self.assertEqual(case.run_visit(),0)
            report = json.loads((case.attempt/'operations.json').read_bytes())
            journal = json.loads((case.attempt/'device-progress.json').read_bytes())
            receipt = json.loads(case.receipt.read_bytes())
            seen, _, _ = trial.checked_record(case.config,'fixture',case.expected_baseline,report,journal,receipt)
            self.assertEqual((seen['waits'],seen['hints']),(2,0))
            self.assertEqual(case.calls[-6:],['portrait_diagnostic','stop','restore','close','absent','audit_after'])
            self.assertFalse((case.root/'auxiliary-channel-lock-attempted').exists())
            self.assertFalse(case.token.exists()); self.assertFalse(case.stage.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_bad_optional_snapshot_cannot_prevent_unchanged_native_return(self):
        def scenario(case):
            case.invalid_ticks = True
            self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            self.assertEqual((receipt['status'],receipt['reason']),('unavailable','portrait_trace_unavailable'))
            self.assertTrue(receipt['released']); self.assertFalse(case.stage.exists())
            self.assertNotIn('unrelated private output',str(receipt))
            case.assert_lock(held=False)
        self.apply(scenario)

    def test_anchor_and_gui_refusals_are_not_frame_refusals(self):
        for fault, expected in (('fail_anchor','submit_anchor'),('corrupt_gui','gui_binding')):
            with self.subTest(fault=fault):
                def scenario(case):
                    setattr(case,fault,True)
                    self.assertEqual(case.run_visit(),0)
                    receipt = json.loads(case.receipt.read_bytes())
                    self.assertEqual(receipt['reason'],'diagnostic_collector_refused')
                    evidence = receipt['read_evidence']
                    self.assertEqual(evidence.pop('phase'),expected)
                    self.assertGreaterEqual(evidence.pop('device_elapsed_cs'),0)
                    self.assertGreaterEqual(evidence.pop('host_elapsed_ms'),0)
                    self.assertEqual(evidence,dict(ssh_returncode=1,device_returncode=1,refusal=expected,framing_valid=True))
                    self.assertTrue(receipt['released']); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
                self.apply(scenario)

    def test_live_gui_without_frame_returns_a_bound_frame_refusal(self):
        def scenario(case):
            case.frame_missing = True
            self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            self.assertEqual(receipt['reason'],'library_frame_snapshot_unavailable')
            self.assertTrue(receipt['released']); self.assertFalse(case.stage.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_interrupted_collector_records_the_stage_and_preserves_return(self):
        def scenario(case):
            case.config['lane'] = 'B'
            hook = b'entry_guard() {\n'
            self.assertEqual(case.code.count(hook),1)
            interrupt = b'    if [ "$mode" = portrait_diagnostic ]; then command kill -KILL "$$"; fi\n'
            case.code = case.code.replace(hook,hook+interrupt)
            (case.plan/'device.sh').write_bytes(case.code)
            self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            self.assertEqual(receipt['reason'],'diagnostic_device_watchdog_or_signal')
            evidence = receipt['read_evidence']
            self.assertEqual((evidence['phase'],evidence['device_returncode']),('entry_guard',137))
            self.assertLess(evidence['device_elapsed_cs'],1200)
            self.assertTrue(receipt['released']); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_watchdog_cannot_publish_a_late_snapshot_or_block_return(self):
        def scenario(case):
            case.config['lane'] = 'B'
            hook = b'read_driver_startup_log() (\n'
            self.assertEqual(case.code.count(hook),1)
            stall = b'    case "$1" in */portrait-shell) command sleep 4.2;; esac\n'
            case.code = case.code.replace(hook,hook+stall)
            (case.plan/'device.sh').write_bytes(case.code)
            with patch.object(runner,'PORTRAIT_DEVICE_SECONDS',4):
                self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            report = json.loads((case.attempt/'operations.json').read_bytes())
            self.assertEqual(receipt['reason'],'diagnostic_device_watchdog_or_signal')
            evidence = receipt['read_evidence']
            self.assertEqual((evidence['phase'],evidence['ssh_returncode'],evidence['device_returncode']),('portrait_trace',137,137))
            self.assertTrue(evidence['framing_valid'])
            self.assertGreaterEqual(evidence['device_elapsed_cs'],399)
            self.assertTrue(report['native_guard_verified'] and receipt['released'])
            self.assertEqual(case.calls[-5:],['stop','restore','close','absent','audit_after'])
            self.assertFalse(case.stage.exists()); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_two_full_gui_proofs_fit_the_existing_read_budget(self):
        def scenario(case):
            case.config['lane'] = 'B'
            hook = b'portrait_diagnostic_identity() {\n'
            self.assertEqual(case.code.count(hook),1)
            charge = b'    printf "." >>"$fixture/full-gui-proofs"\n    command sleep 2.15\n'
            case.code = case.code.replace(hook,hook+charge)
            (case.plan/'device.sh').write_bytes(case.code)
            self.assertEqual(case.run_visit(),0)
            report = json.loads((case.attempt/'operations.json').read_bytes())
            journal = json.loads((case.attempt/'device-progress.json').read_bytes())
            receipt = json.loads(case.receipt.read_bytes())
            trial.checked_record(case.config,'fixture',case.expected_baseline,report,journal,receipt)
            self.assertEqual((case.root/'full-gui-proofs').read_text(), '..')
            self.assertTrue(receipt['released']); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_changed_gui_after_frame_and_launcher_reads_is_still_refused(self):
        def scenario(case):
            check = b'    driver_read_phase final_gui || return 1\n    driver_final_binding || { driver_read_refused gui_recheck; return 1; }'
            # Restore the fixture immediately after the final check. The
            # ordinary close path must independently prove the real chain.
            fault = b'''    driver_read_phase final_gui || return 1
    previous=$(line "$lock/application-birth") || return 1
    printf '777\\n' >"$lock/application-birth"
    failed=0
    driver_final_binding || failed=1
    printf '%s\\n' "$previous" >"$lock/application-birth"
    [ "$failed" = 0 ] || { driver_read_refused gui_recheck; return 1; }'''
            self.assertEqual(case.code.count(check),1)
            case.code = case.code.replace(check,fault)
            (case.plan/'device.sh').write_bytes(case.code)
            self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            self.assertEqual(receipt['reason'],'diagnostic_collector_refused')
            self.assertEqual((receipt['read_evidence']['phase'],receipt['read_evidence']['refusal']),('final_gui','gui_recheck'))
            self.assertTrue(receipt['released']); self.assertFalse(case.stage.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_last_full_proof_cannot_rebind_the_submission_to_another_session(self):
        def scenario(case):
            hook = b'portrait_diagnostic_identity() {\n'
            self.assertEqual(case.code.count(hook),1)
            simulated = b'''    if [ -n "${driver_session-}" ]; then
        # Simulate a full proof of a later session with its own valid anchor.
        current="${driver_session% *} 1"
        return 0
    fi
'''
            case.code = case.code.replace(hook,hook+simulated)
            (case.plan/'device.sh').write_bytes(case.code)
            self.assertEqual(case.run_visit(),0)
            receipt = json.loads(case.receipt.read_bytes())
            self.assertEqual(receipt['reason'],'diagnostic_collector_refused')
            self.assertEqual((receipt['read_evidence']['phase'],receipt['read_evidence']['refusal']),('final_gui','gui_recheck'))
            self.assertTrue(receipt['released']); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
        self.apply(scenario)

    def test_driver_transport_requires_expected_original_before_any_action(self):
        def scenario(case):
            case.args.expected_installation = None
            with self.assertRaisesRegex(runner.Refused,'invalid_installation_baseline'):
                case.run_visit()
            self.assertFalse(case.attempt.exists()); self.assertEqual(case.calls,[])
        self.apply(scenario)

    def test_live_original_mismatch_refuses_before_native_navigation(self):
        def scenario(case):
            wrong = case.expected_baseline.copy()
            cols = wrong['application'].split(':'); cols[1] = str(int(cols[1])+1)
            wrong['application'] = ':'.join(cols)
            case.args.expected_installation = wrong
            self.assertEqual(case.run_visit(),1)
            self.assertFalse(case.stage.exists()); self.assertFalse(case.token.exists()); case.assert_lock(held=False)
            self.assertNotIn('prepare',case.calls); self.assertNotIn('tap',case.calls)
            self.assertEqual(json.loads((case.attempt/'operations.json').read_bytes())['refused'],'installation_baseline_mismatch')
        self.apply(scenario)


if __name__ == '__main__':
    freeze.isolated()
    suite = unittest.TestSuite()
    loader = unittest.TestLoader()
    for test in (MetricTests,LiveShapeTests):
        suite.addTests(loader.loadTestsFromTestCase(test))
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(not result.wasSuccessful() or bool(result.skipped))
