"""Exercise offline arm matching, same-frame collection and the optical boundary."""

import argparse
from copy import deepcopy
import gzip
import json
from pathlib import Path
import os
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import first_screen as trial
import freeze_first_screen as freeze
from prepare import DISPLAY
from qualified_submit import ISOLATED_SUBMISSION, checked_submission
from run_daily_render import Refused
from run_stock_ab_visit import PORTRAIT_READ, Transport, invocation, staged_wire
from stock_ab_transaction import STATES, fresh_journal
import test_stock_ab_device as stock
from test_daily_render_device import LABEL, NONCE, RELEASE
from test_stock_ab_report import examples


BUSYBOX = None
SEALED = None


def frame_rows(submit, *, waits=0, hints=0, errors=0, rotation=0):
    start = submit['submitted_ns']
    return [trial.SNAPSHOT + f" {submit['label']} {start} {submit['observed_ns']}".encode('ascii'), trial.PATH,
            f'WEREAD_PORTRAIT_NOTICE {waits} {hints} {errors}'.encode('ascii'),
            *(f'WEREAD_TRIAL_STARTUP {start+delta} {tag}'.encode('ascii') for delta, tag in
              zip((-80,-80,-70,-60,-20,20),(f'rotation_{rotation}', 'library_draw_begin', 'library_draw_end',
                                          'framebuffer_write_end', 'library_send_accepted 77', 'library_wait_complete 77'), strict=True))]


def wire(rows):
    return b'\n'.join(rows) + b'\n'


class FrameTests(unittest.TestCase):
    submission = dict(label=LABEL, content='entries', synthetic_release_ns=[1000,1005], submitted_ns=2000, observed_ns=2010)

    def test_driver_only_uses_the_same_accepted_send_and_positive_wait(self):
        a = trial.frame(wire(frame_rows(self.submission)), self.submission, 'A')
        b = trial.frame(wire(frame_rows(self.submission, waits=4)), self.submission, 'B')
        self.assertEqual((a['update'], a['send_ns'], a['driver_wait_ns']), (77,1980,2020))
        self.assertEqual((b['waits'], b['hints']), (4,0))
        self.assertEqual(a['release_to_driver_wait_ns'], [1015,1020])
        self.assertEqual(trial.paired_driver(a,b), [-5,5])
        self.assertFalse(a['optical_completion_measured'])

    def test_unmatched_missing_stale_or_reversed_rows_refuse(self):
        rows = frame_rows(self.submission)
        for change in (rows[:-1], [*rows, rows[-1]], rows[:3] + rows[4:5] + rows[3:4] + rows[5:],
                       [*rows[:-1], rows[-1].replace(b'77',b'78')], [*rows[:-1], rows[-1].replace(b'77',b'0')],
                       [*rows[:-1], rows[-1].replace(b'2020',b'1950')], [*rows[:-1], rows[-1].replace(b'2020',b'9223372036854775808')],
                       [rows[0].replace(LABEL.encode('ascii'),b'1'*16),*rows[1:]],
                       [rows[0].replace(b' 2010',b' 2011'),*rows[1:]],
                       [rows[0], b'WEREAD_PORTRAIT_PATH fixed_no_direction_reads', *rows[2:]]):
            with self.subTest(change=change), self.assertRaises(ValueError):
                trial.frame(wire(change), self.submission, 'B')
        for raw in (wire(rows)[:-1], wire(rows)+bytes(1024), wire(rows).replace(b'rotation_0',b'rotation_90')):
            with self.assertRaises(ValueError):
                trial.frame(raw, self.submission, 'B')

    def test_arm_counts_reject_only_invalid_behavior_not_a_legitimate_zero_hint(self):
        for lane, waits, hints, errors in (('A',1,0,0), ('B',2,3,0), ('B',29,0,0), ('B',4,0,1), ('C',0,0,0)):
            with self.subTest(lane=lane, waits=waits, hints=hints, errors=errors), self.assertRaises(ValueError):
                trial.frame(wire(frame_rows(self.submission, waits=waits, hints=hints, errors=errors)), self.submission, lane)
        for waits, hints in ((0,0),(2,0),(2,1)):
            parsed = trial.frame(wire(frame_rows(self.submission, waits=waits, hints=hints)), self.submission, 'B')
            self.assertEqual((parsed['waits'],parsed['hints']),(waits,hints))

    def test_draft_optical_arithmetic_conservatively_excludes_dwell(self):
        measured = trial.frame(wire(frame_rows(self.submission)), self.submission, 'A')
        evidence = dict(label=LABEL, clock='CLOCK_MONOTONIC', method='synchronized_visible_frames', submitted_ns=2000,
                        update=77, splash_onset=[1100,1110], splash_offset=[1950,1960], first_library=[2240,2250])
        self.assertEqual(trial.optical_interval(evidence, measured), dict(release_to_visible_ns=[1235,1250],
                             visible_splash_dwell_ns=[840,860], first_screen_ns=[375,410]))
        simultaneous = evidence | dict(splash_offset=[2240,2250])
        self.assertEqual(trial.optical_interval(simultaneous, measured)['first_screen_ns'],[95,120])
        for changes in (dict(update=78), dict(label='f'*16), dict(submitted_ns=2001), dict(first_library=[1940,1945]),
                        dict(clock='CLOCK_BOOTTIME'), dict(method='driver_wait'), dict(splash_onset=[1010,50_000_000]),
                        dict(splash_onset=[1000,1010]), dict(splash_offset=[2260,2270])):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                trial.optical_interval(evidence|changes, measured)
        with self.assertRaises(ValueError):
            trial.optical_interval({}, measured)

    def test_visible_rule_uses_positive_lower_bounds_and_driver_guard(self):
        four = [[7,9],[7,10],[-5,3],[8,11]]
        self.assertTrue(trial.visible_criterion(four, [[0,2]]*4))
        self.assertFalse(trial.visible_criterion(four, [[-1,2]]*4))
        self.assertFalse(trial.visible_criterion(four[:3] + [[0,11]], [[0,2]]*4))
        with self.assertRaises(ValueError):
            trial.visible_criterion(four[:3], [[0,2]]*4)


def batch_records():
    source, reports = examples()
    slots = source['schedule'][:len(trial.SCHEDULE)]
    baseline = reports[0]['guard_checks'][0]['receipt']
    records = []
    for slot, report in zip(slots, reports[:len(slots)], strict=True):
        report.update(purpose=trial.PURPOSE, owner='fixture', acquisition='acquired')
        at = report['acquired_at_utc']
        for row in report['operations']:
            row['at'] = at
            if row['mode'] in STATES:
                row['receipt'] = {'state':STATES[row['mode']]}
            if row['mode'] in ('stage','install'):
                row['load_retired'] = True
        for row in report['guard_checks']:
            row['at'] = at
        journal = fresh_journal(slot['label']) | dict(phase='absent', stage_possible=True, navigation_possible=True,
                                                    restored=True, original=deepcopy(baseline), audit_before=True, guard_complete=True)
        submitted = checked_submission(report, tuple(row['mode'] for row in report['operations']), isolated=True)
        # Put the synthetic draw far enough after the tap and within monotonic request life.
        records.append((report,journal,wire(frame_rows(submitted, waits=2 if slot['lane']=='B' else 0))))
    return slots, records, baseline


class RosterTests(unittest.TestCase):
    def test_paired_aggregate_excludes_warmup_and_never_promotes_driver_results(self):
        slots, records, baseline = batch_records()
        report = trial.engineering_report(slots, records, 'fixture', baseline)
        self.assertEqual([row['order'] for row in report['pairs']], ['AB','BA','AB','BA'])
        self.assertEqual(report['median_driver_wait_saving_ns'], [64,74])
        self.assertEqual(report['excluded_warmups'],2)
        self.assertEqual(report['result'],'unmeasured_visible_first_screen')
        self.assertNotIn('visible_first_screen_saving_ns', report)

    def test_mixed_owner_recovery_absence_audits_and_slot_changes_refuse(self):
        for field in ('owner','purpose','released','slot','recovery_required','owner_and_token_checked'):
            slots, records, baseline = batch_records()
            with self.subTest(field=field), self.assertRaises((ValueError,Refused)):
                del records[5][0][field]
                trial.engineering_report(slots, records, 'fixture', baseline)
        for fault in ('pending','different_original','missing_audit','unretired','wrong_rotation','reordered','warmup_missing','reused_label'):
            slots, records, baseline = batch_records()
            visit, journal, raw = records[5]
            if fault == 'pending': journal['load_pending'] = 'install'
            if fault == 'different_original': visit['operations'][-1]['receipt']['application'] = '1:8:3:4:5:6:7:8'
            if fault == 'missing_audit': visit['guard_checks'].pop()
            if fault == 'unretired': visit['operations'][2]['load_retired'] = False
            if fault == 'wrong_rotation': records[5] = visit, journal, raw.replace(b'rotation_0',b'rotation_180')
            if fault == 'reordered': records[4],records[5] = records[5],records[4]
            if fault == 'warmup_missing': records.pop(0)
            if fault == 'reused_label': slots[2]['label'] = slots[0]['label']
            with self.subTest(fault=fault), self.assertRaises((ValueError,Refused)):
                trial.engineering_report(slots, records, 'fixture', baseline)


class MaterialTests(unittest.TestCase):
    def test_only_the_first_display_wait_differs(self):
        a = DISPLAY + 'wait_portrait_completion_hint || native_theme_wait_status=$?\n' + \
            'if read_single_record "$LOCK_DIR/native-theme-done"\nweread_portrait_shell_publish\nusleep 100000\n'
        b = a.replace('take_display\n', 'take_display startup\n')
        trial.matched_launchers(a,b)
        with self.assertRaises(ValueError):
            trial.matched_launchers(a,b.replace('usleep 100000','usleep 99999'))

    def test_archives_compare_contents_and_reject_trailing_payload(self):
        elf = bytearray(52)
        elf[:7] = b'\x7fELF\x01\x01\x01'
        struct.pack_into('<HHI', elf, 16, 2,40,1)
        struct.pack_into('<I', elf, 36, 0x05000400)
        elf = bytes(elf)
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            shared = root/'weread'; shared.write_bytes(elf)
            files = {'A':root/'A.tgz', 'B':root/'B.tgz'}
            launchers = {'A':b'take_display\n', 'B':b'take_display startup\n'}
            core = {freeze.APP:elf, freeze.HELPER:elf, 'arm/app/weread-frame-guard':elf, 'weread-frame-guard-reference':elf,
                    'weread-native-query-reference':elf, 'document-reference':b'entry', 'launch-reference':b'launch',
                    'arm-seed.tar.gz':b'seed', 'tile/lib/libX11.so.6':b'abc'}
            arms = {lane:core|{freeze.LAUNCHER:launchers[lane]} for lane in files}
            layout = {lane:dict(members={name:len(data) for name,data in values.items()}) for lane,values in arms.items()}

            def bundle(lane, values):
                # The stock builder treats original helper references as extra files.
                rows = [(name, data, 0o644 if name in freeze.REFERENCE or name.endswith('-reference') or name=='arm-seed.tar.gz'
                         else 0o755) for name,data in values.items()]
                files[lane].write_bytes(stock.contents(rows))

            def compare():
                return freeze.compare_archives(files, layout, launchers, shared, elf, b'seed', b'entrylaunch')

            for lane in files:
                bundle(lane, arms[lane])
            self.assertEqual(compare(), len(core)+1)
            bundle('B', arms['B']|{'tile/lib/libX11.so.6':b'abd'})
            with self.assertRaisesRegex(ValueError,'different_trial_member_bytes'):
                compare()
            bundle('B', arms['B'])
            with files['B'].open('ab') as extra:
                extra.write(gzip.compress(b'private sidecar'))
            with self.assertRaisesRegex(ValueError,'trailing_trial_archive_data'):
                compare()

    def test_sealed_programs_refuse_every_entry_without_credentials_or_device_state(self):
        batch = freeze.record(SEALED/'preflight.json')
        for slot in trial.checked_schedule(batch['schedule']):
            program = SEALED/slot['visit']/'device.sh'
            text = program.read_bytes()
            self.assertNotIn(b'collect_portrait_notification()',text)
            self.assertIn(b'collect_first_screen()',text)
            self.assertIn(b'exec timeout -s KILL 240 /bin/sh -c',text)
            for mode in ('admit','stage','install','trace',PORTRAIT_READ,'close'):
                result = subprocess.run([*BUSYBOX,'-s',mode,slot['label']], input=text, capture_output=True, timeout=5)
                self.assertEqual((result.returncode,result.stdout,result.stderr),(64,b'',b''))


    def test_exact_regular_file_install_wire_for_each_arm(self):
        batch = freeze.record(SEALED/'preflight.json')
        with tempfile.TemporaryDirectory(dir=SEALED.parent) as name:
            for slot in trial.checked_schedule(batch['schedule'])[:2]:
                archive = SEALED/f"{slot['lane']}.tgz"
                body = (SEALED/slot['visit']/'device.sh').read_bytes()
                _, header = invocation(body,'install',slot['label'])
                destination = staged_wire(archive,header,Path(name)/f"{slot['lane']}.stream")
                with destination.open('rb') as bundled, archive.open('rb') as source:
                    self.assertEqual(bundled.read(len(header)),header)
                    while chunk := source.read(1024**2):
                        self.assertEqual(bundled.read(len(chunk)),chunk)
                    self.assertEqual(bundled.read(1),b'')


class DeviceTests(stock.StockDeviceFixture):
    @classmethod
    def setUpClass(cls):
        path = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))/'receive-progress'
        subprocess.run(['cc','-std=c11','-O2','-Wall','-Wextra','-Werror','-s',str(HERE/'receive-progress.c'),
                        '-o',str(path)],check=True,timeout=15)
        cls.reader = path.read_bytes()

    def visit(self, lane='A'):
        self.rebuild(lane=lane)
        # Use the networkless device fixture's mapped paths and native
        # receiver, not an installed worker, SSH config, or lease utility.
        base = self.program.read_text('ascii')
        anchor = '\nload_terminal() {'
        self.assertEqual(base.count(anchor),1)
        base = base.replace(anchor, r'''
# Simulate a same-size pathname replacement after the collector has pinned it.
dd() {
    if [ "${mode}:$1" = 'portrait_diagnostic:if=/proc/self/fd/5' ] && [ -f "$fixture/replace-frame-log" ]; then
        log=$trial/data/logs/application-bootstrap.log
        cp -p "$log" "$log.next" && mv "$log.next" "$log" || return 1
    fi
    command dd "$@"
}
load_terminal() {''',1)
        anchor = 'usleep() { if [ "$1" = 125000 ]; then sleep 0.125; fi; }'
        self.assertEqual(base.count(anchor),1)
        base = base.replace(anchor,r'''usleep() {
    if [ "$mode:$1" = portrait_diagnostic:100000 ] && [ -f "$fixture/pending-wait" ]; then
        cat "$fixture/pending-wait" >>"$trial/data/logs/application-bootstrap.log" &&
            rm "$fixture/pending-wait" || return 1
    fi
    if [ "$1" = 125000 ]; then sleep 0.125; fi
}''',1)
        with patch.object(trial.stock,'check_arm_elf'):
            body = trial.device_program(base.encode('ascii'), self.reader)
        self.program.write_bytes(body)
        archive = self.root/'fixture.tgz'
        archive.write_bytes(self.payload)
        _, header = invocation(body,'install',LABEL)
        stream = staged_wire(archive,header,self.root/'fixture.stream')
        self.transport = Transport([*self.device_shell, '-c'], body, LABEL, archive, self.reference, os.environ,
                                   lambda:None, wire=stream, diagnostic=True)
        for mode, state in (('admit','admitted'),('stage','staged'),('install','installed')):
            self.assertEqual(json.loads(self.transport.call(mode)), {'state':state})
        receive = self.transport.install_receive
        self.assertTrue(receive['eof_observed'])
        self.assertEqual(receive['bytes_read'],len(self.payload))
        self.reference_receipt = self.call('original','original')
        self.call('audit','audited',data=self.reference)
        self.call('prepare','prepared'); self.call('activate','activated'); self.call('arm','armed')
        channel = self.transport.request()
        self.addCleanup(channel.close)
        request = json.loads(channel.armed())
        now = time.monotonic_ns()
        release = json.loads(RELEASE) | dict(down_before_ns=now, down_after_ns=now+1, up_before_ns=now+50_000_001,
                                            up_after_ns=now+50_000_002)
        (self.root/'receipt').write_text(json.dumps(release,separators=(',',':'))+'\n')
        time.sleep(0.055)
        self.call('tap'); self.assertEqual(self.enter().returncode,0); self.chain()
        self.call('claim','claimed'); self.call('witness','witnessed')
        current = time.monotonic_ns()
        (self.fixed/'request').write_text(f'WEREAD_LIBRARY_SUBMITTED {LABEL} {current} entries\n')
        witness = json.loads(channel.collect())
        channel.close()
        values = {mode:{'state':STATES[mode]} for mode in ISOLATED_SUBMISSION if mode in STATES}
        values.update(request_armed=request, tap=release, library_submit=witness)
        self.submission = checked_submission(dict(label=LABEL, synthetic_release_ns=[release['up_before_ns'], release['up_after_ns']],
                                               operations=[dict(mode=mode,status=0,reason='',receipt=values[mode])
                                                           for mode in ISOLATED_SUBMISSION]), ISOLATED_SUBMISSION, isolated=True)
        def private(path, data):
            path.write_bytes(data); path.chmod(0o600)
        private(self.lock/'native-portrait-calibration', f'1:{NONCE}:U:0\n'.encode('ascii'))
        marker_rows = frame_rows(self.submission, waits=3 if lane=='B' else 0)
        private(self.stage/'portrait-notice', wire(marker_rows[2:3]))
        self.log = self.stage/'arm/data/logs/application-bootstrap.log'
        self.log.parent.mkdir(exist_ok=True)
        private(self.log, b'unrelated text must not be exported\n'+wire(marker_rows[3:]))

    def finish(self):
        self.handback(self.reference_receipt)
        self.assertFalse(self.stage.exists())

    def test_real_wire_collects_populated_same_launch_and_returns(self):
        self.visit(lane='B')
        # The producer may buffer every row until WAIT and leave an empty log
        # after submission. A zero-hint B remains a valid engineering sample.
        original = self.log.read_bytes()
        self.log.write_bytes(b'')
        pending = self.root/'pending-wait'
        pending.write_bytes(original)
        try:
            raw = self.transport.read_portrait_diagnostic(trial.WIRE_LIMIT)
            self.assertFalse(pending.exists())
            self.assertNotIn(b'unrelated text',raw)
            self.assertNotIn(NONCE.encode('ascii'),raw)
            measured = trial.frame(raw,self.submission,'B')
            self.assertEqual((measured['update'],measured['waits'],measured['hints']),(77,3,0))
        finally:
            self.finish()

    def test_wrong_generation_unpinned_log_and_bad_size_do_not_prevent_return(self):
        self.visit()
        original = self.log.read_bytes()
        calibration = self.lock/'native-portrait-calibration'
        first = calibration.read_bytes()
        try:
            for change in ('wrong_direction','symlink','oversized','wrong_gui','duplicate','no_newline','replaced_inode'):
                with self.subTest(change=change):
                    if change == 'wrong_direction': calibration.write_bytes(first.replace(b':U:',b':FIXED:'))
                    elif change == 'symlink':
                        other = self.root/'outside-log'; other.write_bytes(original)
                        self.log.unlink(); self.log.symlink_to(other)
                    elif change == 'oversized': self.log.write_bytes(b'a' * 16385)
                    elif change == 'wrong_gui':
                        birth = self.lock/'application-birth'; previous = birth.read_bytes(); birth.write_text('777\n')
                    elif change == 'duplicate': self.log.write_bytes(original + original.splitlines(keepends=True)[-1])
                    elif change == 'no_newline': self.log.write_bytes(original[:-1])
                    elif change == 'replaced_inode': (self.root/'replace-frame-log').touch()
                    try:
                        with self.assertRaisesRegex(Refused,'diagnostic_read_refused'):
                            self.transport.read_portrait_diagnostic(trial.WIRE_LIMIT)
                    finally:
                        if change == 'wrong_gui': birth.write_bytes(previous)
                        if change == 'replaced_inode': (self.root/'replace-frame-log').unlink()
                        if self.log.is_symlink(): self.log.unlink()
                        self.log.write_bytes(original); self.log.chmod(0o600)
                        calibration.write_bytes(first)
        finally:
            self.finish()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('sealed',type=Path)
    parser.add_argument('busybox',type=Path)
    args = parser.parse_args()
    SEALED = args.sealed
    BUSYBOX = [str(args.busybox),'sh']
    freeze.isolated()
    suite = unittest.main(argv=[sys.argv[0],'-v'],exit=False)
    raise SystemExit(not suite.result.wasSuccessful() or bool(suite.result.skipped))
