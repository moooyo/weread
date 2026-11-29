"""Exercise the bounded pre-draw trace only on the isolated Linux worker."""

import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import driver_ab as driver
import first_screen as frame
import freeze_first_screen as frozen
import pre_draw as trace
from test_collection import CollectionTests as CollectionFixture
from test_daily_render_device import LABEL
from test_driver_ab import device_snapshot
import run_stock_ab_visit as runner
from test_first_screen import FrameTests, wire


SHELL_STARTS = (7, 40, 100)
APP_START = 150
APP_STEP = 6


def shell_records(submission):
    start = submission['synthetic_release_ns'][0]
    return [f'WEREAD_SHELL {start + offset} {name}'.encode('ascii')
            for offset, name in zip(SHELL_STARTS, trace.SHELL_STAGES, strict=True)]


def app_records(submission):
    start = submission['synthetic_release_ns'][0]
    return [f'WEREAD_TRIAL_STARTUP {start + APP_START + i * APP_STEP} {stage}'.encode('ascii')
            for i, stage in enumerate(trace.APP_STAGES)]


def trace_snapshot(submission):
    legacy = device_snapshot(submission, waits=2)
    envelope = trace.SNAPSHOT + legacy[0][len(driver.SNAPSHOT):]
    return [envelope, *legacy[1:3], *app_records(submission), *legacy[3:], *shell_records(submission)]


class TimelineTests(unittest.TestCase):
    def test_existing_driver_endpoints_and_elapsed_values_use_the_same_launch(self):
        sub = FrameTests.submission
        seen = trace.snapshot(wire(trace_snapshot(sub)), sub, 'B')
        self.assertEqual(seen['clock'], 'CLOCK_MONOTONIC')
        self.assertEqual(seen['release_to_selector_ns'], [2, 7])
        self.assertEqual(seen['release_to_launcher_entry_ns'], [35, 40])
        self.assertEqual(seen['selector_to_launcher_entry_ns'], 33)
        self.assertEqual(seen['launcher_entry_to_display_ready_ns'], 60)
        self.assertEqual(seen['display_ready_to_main_enter_ns'], 50)
        self.assertEqual(seen['main_enter_to_library_draw_ns'], 770)
        self.assertEqual(seen['release_to_library_draw_ns'], [915, 920])
        self.assertEqual(seen['application_spans_ns']['store_open_begin_to_store_open_end'], APP_STEP)
        self.assertEqual(seen['existing_driver_observation'], driver.snapshot(wire(device_snapshot(sub, waits=2)),sub,'B'))
        self.assertFalse(seen['performance_sample'] or seen['optical_completion_measured'])

    def test_a_selector_within_the_release_bracket_keeps_a_zero_lower_bound(self):
        sub = FrameTests.submission
        rows = trace_snapshot(sub)
        rows[-3] = b'WEREAD_SHELL 1003 selector_enter'
        self.assertEqual(trace.snapshot(wire(rows),sub,'B')['release_to_selector_ns'],[0,3])

    def test_missing_reordered_foreign_or_invalid_records_refuse(self):
        sub = FrameTests.submission
        good = trace_snapshot(sub)
        malformed = (
            good[:5] + good[6:],
            [*good[:3],good[4],good[3],*good[5:]],
            [*good[:3],good[3]+b' 77',*good[4:]],
            [*good[:3],good[3].replace(b'1150',b'1090'),*good[4:]],
            [*good[:-3],b'WEREAD_SHELL 999 selector_enter',*good[-2:]],
            [*good[:-2],b'WEREAD_SHELL 9223372036854775808 launcher_entry',good[-1]],
            [*good,good[-1]],
            [good[0].replace(sub['label'].encode(), b'f'*16),*good[1:]],
            [row.replace(b'library_wait_complete 77',b'library_wait_complete 78') for row in good],
        )
        for rows in malformed:
            with self.subTest(rows=rows[:5]+rows[-3:]), self.assertRaises((ValueError, KeyError)):
                trace.snapshot(wire(rows),sub,'B')
        with self.assertRaises(ValueError):
            trace.snapshot(wire(good)+b'\n',sub,'B')


class LauncherTests(unittest.TestCase):
    def test_existing_monotonic_helper_records_only_two_owned_boundaries(self):
        fragment = (HERE/'pre-draw.sh').read_text('ascii')
        trial = '''#!/bin/sh
weread_handoff_entry() {
    if true; then
        WEREAD_TRIAL_HANDOFF_ENTRY_STARTED=1
    fi
}
weread_handoff_mark() {
    [ "$weread_handoff_state" = main ] || return 0
    weread_handoff_sample
    weread_handoff_append "$1"
}
weread_handoff_sample() { :; }
weread_handoff_append() { :; }
'''
        self.assertIn(fragment.strip(),trace.launcher(trial))
        with tempfile.TemporaryDirectory() as name:
            stage = Path(name)
            clock = stage/'render-observer'
            clock.write_text('''#!/bin/sh
[ "$*" = --monotonic-ns ] || exit 1
[ ! -e /proc/self/fd/3 ] && [ ! -e /proc/self/fd/6 ] || exit 1
printf '. ' >>"${0%/*}/calls"
printf '%s\\n' 12345
''')
            clock.chmod(0o700)
            body = trace.launcher(trial) + '''
set -eu
weread_handoff_stage=$1
exec 3</dev/null 6</dev/null
weread_handoff_entry
weread_handoff_entry
weread_handoff_state=off
weread_handoff_mark display_ready
weread_handoff_state=main
weread_handoff_mark lock_owned
weread_handoff_mark display_ready
'''
            subprocess.run(['sh','-c',body,'fixture',name],check=True,timeout=5)
            self.assertEqual((stage/'calls').read_text(),'. . ')
            for tag in trace.SHELL_STAGES[1:]:
                self.assertEqual((stage/f'startup-predraw-{tag}').read_text(),f'WEREAD_SHELL 12345 {tag}\n')
            self.assertFalse((stage/'startup-predraw-lock_owned').exists())


class CollectorFixture(CollectionFixture):
    def setUp(self):
        super().setUp()
        base = self.base_program
        # Observe collection against the real stock transaction in a disposable
        # namespace. Neither this test nor the tool has a live device entry.
        with patch.object(frame.stock,'check_arm_elf'):
            code = trace.device_program((trace.SHEBANG + frozen.FENCE).encode()+
                                        frame.device_program(base,self.reader).split(b'\n',1)[1])
        assert code.startswith((trace.SHEBANG + trace.FENCE).encode())
        if self.fault == 'fence':
            result = subprocess.run([*self.device_shell, '-c', code.decode('ascii'), 'fixture', 'admit', LABEL],
                                    capture_output=True, timeout=5)
            self.assertEqual((result.returncode,result.stdout,result.stderr),(64,b'',b''))
        self.code = code.replace(trace.FENCE.encode(), b'',1)
        (self.plan/'device.sh').write_bytes(self.code)
        self.config['lane'] = 'B'

    def write_trace(self):
        pass

    def run_visit(self):
        def collect(transport, submission):
            sample = trace_snapshot(submission)
            data = self.stage/'arm/data/logs'
            data.mkdir()
            app_end = 3 + len(trace.APP_STAGES) + 6
            (data/'application-bootstrap.log').write_bytes(b'WEREAD_PRIVATE_LINE_NOT_EXPORTED\n'+wire(sample[3:app_end]))
            (self.stage/'portrait-notice').write_bytes(wire(sample[2:3]))
            handoff = [row for row in sample[app_end:] if row.startswith(b'WEREAD_HANDOFF ')]
            portrait = [row for row in sample[app_end:] if row.startswith(b'WEREAD_PORTRAIT_SHELL ')]
            (self.stage/'startup-handoff').write_bytes(wire(handoff))
            (self.stage/'portrait-shell').write_bytes(wire(portrait))
            calibration = self.lock/'native-portrait-calibration'
            nonce = (self.lock/'nonce').read_text().strip()
            calibration.write_text(f'1:{nonce}:U:0\n'); calibration.chmod(0o600)
            for index,name in enumerate(('startup-shell','startup-predraw-launcher_entry','startup-predraw-display_ready')):
                path = self.stage/name
                record = sample[-3+index] + b'\n'
                if index == 1 and self.fault == 'missing':
                    continue
                if index == 1 and self.fault == 'symlink':
                    substitute = self.root/'outside-timing'
                    substitute.write_bytes(record)
                    path.symlink_to(substitute)
                    continue
                path.write_bytes(record)
            try:
                raw = transport.read_portrait_diagnostic(trace.WIRE_LIMIT)
            finally:
                if self.fault == 'symlink':
                    # Remove only the injected foreign fixture before handback.
                    (self.stage/'startup-predraw-launcher_entry').unlink()
            self.assertNotIn(b'PRIVATE_LINE',raw)
            if self.fault in ('missing','symlink'):
                self.assertEqual(raw.splitlines()[-1],b'WEREAD_DRIVER_UNAVAILABLE predraw_trace_unavailable')
                return {'status':'unavailable', 'reason':'predraw_trace_unavailable'}
            return {'status':'collected', 'observed':trace.snapshot(raw,submission,'B')}
        with patch('sys.stdin',SimpleNamespace(isatty=lambda:False,buffer=io.BytesIO(b'fixture-only\n'))):
            return runner.execute(self.args,diagnostic_verifier=lambda *_a,**_k:(self.config,self.code),collect_diagnostic=collect)


class CollectorTests(unittest.TestCase):
    def test_fenced_collector_retains_all_fixed_rows_after_handback(self):
        self.verify('fence')

    def test_missing_or_symlink_timing_refuses_without_affecting_handback(self):
        for case in ('missing','symlink'):
            with self.subTest(case=case):
                self.verify(case)

    def verify(self, fault):
        case = CollectorFixture('runTest')
        try:
            case.setUpClass(); self.addCleanup(case.doClassCleanups)
            case.fault = fault
            case.setUp()
            self.assertEqual(case.run_visit(),0)
            report = case.returned()
            receipt = json.loads(case.receipt.read_bytes())
            self.assertTrue(report['native_guard_verified'] and receipt['released'])
            self.assertFalse(receipt['startup_timing_eligible'])
            if fault == 'fence':
                self.assertEqual(receipt['status'],'collected')
                self.assertEqual(receipt['observed']['display_ready_to_main_enter_ns'],50)
            else:
                self.assertEqual(receipt['reason'],'predraw_trace_unavailable')
        finally:
            case.doCleanups()


if __name__ == '__main__':
    frozen.isolated()
    suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(case)
                               for case in (TimelineTests,CollectorTests))
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(not result.wasSuccessful() or bool(result.skipped))
