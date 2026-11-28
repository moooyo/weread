"""Exercise the bounded read protocol, including signaled remote commands."""

import os
import subprocess
import unittest
from unittest.mock import patch

from portrait_read_wire import OVERHEAD, PHASES, PREFIX, PortraitReadRefusal, outcome, payload_over_limit
from run_stock_ab_visit import MAX_HEADER, PORTRAIT_READ, Transport, invocation


LABEL = '0123456789abcdef'
BOUND = PREFIX + LABEL.encode('ascii') + b' '
START = BOUND+b'command\n'+BOUND+b'header\n'
COLLECTOR = BOUND+b'collector\n'
CHECKPOINTS = b''.join(BOUND + tag.encode('ascii') + b'\n' for tag in PHASES)


def terminal(payload=b'', status=0, before='-', after='-'):
    return payload + b'\n' + BOUND + f'exit {status} {before} {after}\n'.encode('ascii')


class WireOutcomeTests(unittest.TestCase):
    def failure(self, stream, status, reason, phase, device=None, refusal=None, valid=True, device_elapsed=None, **options):
        with self.assertRaises(PortraitReadRefusal) as failure:
            outcome(stream,LABEL,status,128,**options)
        self.assertEqual(str(failure.exception),reason)
        self.assertEqual(failure.exception.evidence,dict(phase=phase,ssh_returncode=status,device_returncode=device,
                                                        refusal=refusal,framing_valid=valid,device_elapsed_cs=device_elapsed,
                                                        host_elapsed_ms=options.get('host_elapsed_ms')))

    def test_retains_no_raw_output_on_failure(self):
        for stream, status, phase in ((b'',255,'not_seen'),(START,255,'header'),(START+COLLECTOR+b'private\n',255,'collector')):
            self.failure(stream,status,'diagnostic_ssh_exit',phase)
        self.failure(BOUND+b'command\n',64,'diagnostic_header_refused','command')
        self.failure(BOUND+b'command\n',65,'diagnostic_header_read_failed','command')
        for status in (124,137):
            self.failure(START+COLLECTOR+terminal(b'partial\n',status),status,
                         'diagnostic_device_watchdog_or_signal','collector',status)
        for status in (126,127):
            self.failure(START+terminal(status=status),status,'diagnostic_dispatch_failed','header',status)
        self.failure(START,1,'diagnostic_read_refused','header')
        self.failure(START+COLLECTOR,None,'diagnostic_read_timeout','collector',failure='diagnostic_read_timeout')

    def test_exact_refusal_and_no_partial_success(self):
        refused = START+COLLECTOR+BOUND+b'refused gui_binding\n'+terminal(status=1)
        self.failure(refused,1,'diagnostic_collector_refused','collector',1,'gui_binding')
        for code in (129,130,137,143):
            interrupted = START+COLLECTOR+BOUND+b'refused gui_recheck\n'+terminal(status=code)
            self.failure(interrupted,code,'diagnostic_device_watchdog_or_signal','collector',code,'gui_recheck')
        for ending, remote in ((terminal(),0),(terminal(status=1),1),(b'',None)):
            self.failure(START+COLLECTOR+BOUND+b'refused raw_private_material\n'+ending,0,
                         'diagnostic_read_framing','collector',remote,valid=False)
        self.failure(START+COLLECTOR+terminal(b'partial\n'),1,'diagnostic_read_framing','collector',0)
        self.failure(START+COLLECTOR+b'partial\n',0,'diagnostic_read_framing','collector')
        for status in (0, 1):
            self.failure(START+COLLECTOR+terminal(b'x'*129,status),status,'diagnostic_output_limit','collector',status)
        self.failure(START+terminal(status=255),255,'diagnostic_device_exit','header',255)
        self.failure(START+COLLECTOR+terminal(b'complete\n'),255,'diagnostic_ssh_exit','collector',0)
        self.failure(START+terminal(b'complete\n'),0,'diagnostic_read_framing','header',0,require_collector=True)
        good = START+COLLECTOR+terminal(b'complete\n')
        self.assertEqual(outcome(good,LABEL,0,9,require_collector=True),b'complete\n')
        self.failure(good.replace(LABEL.encode(),b'f'*16),0,'diagnostic_read_framing','not_seen',valid=False)

    def test_checkpoints_are_ordered_and_bound_to_the_same_label(self):
        self.assertEqual(outcome(CHECKPOINTS+terminal(b'complete\n'),LABEL,0,9,require_collector=True),b'complete\n')
        phase = START + COLLECTOR + BOUND + b'entry_guard\n'
        for foreign in (BOUND+b'gui_binding\n', BOUND+b'entry_guard\n', BOUND.replace(b'0123',b'4321')+b'submit_anchor\n'):
            self.failure(phase+foreign+terminal(status=137),137,'diagnostic_read_framing','entry_guard',137,valid=False)
        self.failure(CHECKPOINTS+terminal(status=137)+b'late result\n',137,
                     'diagnostic_read_framing','final_gui',valid=False)

    def test_durations_are_diagnostic_only_and_raw_clock_values_are_not_retained(self):
        for before, after, duration in (('9999.99','10012.00',1201),('9999.99','10000.02',3),
                                        ('10000.02','9999.99',None),('-','10000.02',None)):
            self.failure(CHECKPOINTS+terminal(status=137,before=before,after=after),137,
                         'diagnostic_device_watchdog_or_signal','final_gui',137,device_elapsed=duration,host_elapsed_ms=12650)
        self.failure(CHECKPOINTS+terminal(status=137,before='secret'),137,'diagnostic_read_framing','final_gui',valid=False)

    def test_partial_terminal_does_not_count_as_payload(self):
        exact = CHECKPOINTS+terminal(b'x'*128,255,before='999999999999.98',after='999999999999.99')
        for size in range(len(exact)+1):
            self.assertFalse(payload_over_limit(exact[:size],LABEL,128),size)
        over = CHECKPOINTS+terminal(b'x'*129,0)
        self.assertTrue(payload_over_limit(over,LABEL,128))
        self.assertTrue(payload_over_limit(CHECKPOINTS+b'x'*129,LABEL,128))
        refused = CHECKPOINTS+BOUND+b'refused gui_recheck\n'+terminal(status=1,before='999999999999.98',after='999999999999.99')
        self.assertLessEqual(len(refused),OVERHEAD)
        for size in range(len(refused)+1):
            self.assertFalse(payload_over_limit(refused[:size],LABEL,0),size)

    def test_real_bounded_transport_preserves_payload_and_reports_timeout(self):
        def read(program, limit=128):
            return Transport(['sh','-c'],program,LABEL,None,b'',os.environ,lambda:None).read_portrait_diagnostic(limit)
        self.assertEqual(read(b"printf 'reply\\n'"),b'reply\n')
        with self.assertRaises(PortraitReadRefusal) as refusal:
            read(b'head -c 100000 /dev/zero')
        self.assertEqual(str(refusal.exception),'diagnostic_output_limit')
        with patch('run_stock_ab_visit.PORTRAIT_DEVICE_SECONDS',1):
            with self.assertRaises(PortraitReadRefusal) as timeout:
                read(b'while :; do sleep 0.1; done')
        self.assertEqual(str(timeout.exception),'diagnostic_device_watchdog_or_signal')
        deadline = timeout.exception.evidence
        self.assertEqual(deadline['device_returncode'],137)
        self.assertGreaterEqual(deadline['device_elapsed_cs'],99)
        self.assertGreaterEqual(deadline['host_elapsed_ms'],990)
        with self.assertRaises(PortraitReadRefusal) as signal:
            read(b'kill -KILL "$$"')
        self.assertEqual(str(signal.exception),'diagnostic_device_watchdog_or_signal')
        early = signal.exception.evidence
        self.assertEqual(early['device_returncode'],137)
        self.assertLess(early['device_elapsed_cs'],deadline['device_elapsed_cs'])

    def test_short_transport_never_reaches_a_collector(self):
        command, header = invocation(b"printf 'unexpected\\n'",PORTRAIT_READ,LABEL)
        process = subprocess.run(['sh','-c',command],input=header[:-1],capture_output=True,timeout=5)
        self.assertEqual(process.returncode,64)
        self.assertEqual(process.stdout,BOUND+b'command\n')
        self.assertLess(len(process.stdout),OVERHEAD)

    def test_fullblock_handles_fragmented_header_without_eof_or_overread(self):
        start = b'IFS= read -r line && printf "%s\\n" "$line"\n#'
        program = start + b'x'*(MAX_HEADER-len(start))
        command, header = invocation(program,PORTRAIT_READ,LABEL)
        with subprocess.Popen(['sh','-c',command],stdin=subprocess.PIPE,stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL) as child:
            try:
                for i in range(0,len(header),1021):
                    child.stdin.write(header[i:i+1021]); child.stdin.flush()
                child.stdin.write(b'unchanged tail\n'); child.stdin.flush()
                child.wait(timeout=5)
                self.assertEqual(outcome(child.stdout.read(),LABEL,child.returncode,64),b'unchanged tail\n')
            finally:
                if child.poll() is None: child.kill()


if __name__ == '__main__':
    unittest.main()
