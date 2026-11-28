"""Recognize bounded read checkpoints without retaining transport output."""

import re

from run_daily_render import Refused

PREFIX = b'WEREAD_PORTRAIT_READ '
OVERHEAD = 768  # Fixed checkpoint, refusal and terminal rows; payload caps are separate.
COLLECTOR_PHASES = ('collector', 'entry_guard', 'submit_anchor', 'gui_binding', 'frame_snapshot',
                    'frame_recheck', 'takeover_trace', 'portrait_trace', 'final_gui')
PHASES = ('command', 'header', *COLLECTOR_PHASES)
REFUSALS = frozenset((b'stage_owner', b'stage_identity', b'entry_guard', b'shell_identity', b'submit_anchor',
                      b'lock_identity', b'gui_binding', b'gui_recheck'))
TICK = rb'(-|(?:0|[1-9][0-9]{0,11})\.[0-9]{2})'
TERMINAL_FIELDS = rb'(0|[1-9][0-9]{0,2}) ' + TICK + b' ' + TICK
MAX_TERMINAL_FIELDS = len(b'255 999999999999.99 999999999999.99')
# 124 is a watchdog exit; the others are conventional shell exit codes
# for HUP, INT, KILL and TERM. A numeric status is not a cause by itself.
DEVICE_INTERRUPTED = frozenset((124, 129, 130, 137, 143))


class PortraitReadRefusal(Refused):
    def __init__(self, reason, evidence):
        super().__init__(reason)
        self.evidence = evidence


def invocation(loader, launch, label):
    """Bracket the watchdog in the surviving outer shell, after the header read."""
    prefix = f'{PREFIX.decode("ascii")}{label}'
    return (f"export LC_ALL=C; printf '{prefix} command\\n'; {loader} "
            f"printf '{prefix} header\\n'; status=0; "
            "IFS=' ' read -r before unused </proc/uptime || before=; "
            f"{launch} || status=$?; "
            "IFS=' ' read -r after unused </proc/uptime || after=; "
            f"printf '\\n{prefix} exit %s %s %s\\n' \"$status\" \"${{before:--}}\" \"${{after:--}}\"; exit \"$status\"")


def parse(raw, label, status):
    prefix = PREFIX + label.encode('ascii') + b' '
    phase = 'not_seen'
    for tag in PHASES:
        row = prefix + tag.encode('ascii') + b'\n'
        if not raw.startswith(row):
            break
        raw = raw[len(row):]
        phase = tag
    refusal = None
    if phase in COLLECTOR_PHASES and raw.startswith(prefix + b'refused '):
        row, lf, rest = raw.partition(b'\n')
        code = row[len(prefix + b'refused '):]
        if lf and code in REFUSALS:
            refusal, raw = code.decode('ascii'), rest
    end = re.search(rb'\n' + prefix + b'exit ' + TERMINAL_FIELDS + rb'\n\Z', raw)
    returned = elapsed = None
    if end and phase in PHASES[1:] and (code := int(end[1])) <= 255:
        returned, raw = code, raw[:end.start()]
        before, after = end[2], end[3]
        if b'-' not in (before, after):
            ticks = int(after.replace(b'.', b'')) - int(before.replace(b'.', b''))
            if ticks >= 0:
                elapsed = ticks
    valid = not any(line.startswith(PREFIX) for line in raw.split(b'\n'))
    if refusal is not None and (raw or returned not in (None, 1) and returned not in DEVICE_INTERRUPTED):
        valid = False
    if phase in ('not_seen', 'command') and raw:
        valid = False
    return raw, dict(phase=phase, ssh_returncode=status, device_returncode=returned,
                     refusal=refusal if valid else None, framing_valid=valid, device_elapsed_cs=elapsed if valid else None)


def payload_over_limit(raw, label, limit):
    """Stop once the surplus cannot be a partial terminal row."""
    payload, evidence = parse(raw, label, None)
    if len(payload) <= limit:
        return False
    if evidence['device_returncode'] is not None:
        return True
    prefix = PREFIX + label.encode('ascii') + b' '
    # The next checkpoint or refusal can still be split across reads.
    phase = evidence['phase']
    next_index = 0 if phase == 'not_seen' else PHASES.index(phase) + 1
    if next_index < len(PHASES) and (prefix + PHASES[next_index].encode('ascii') + b'\n').startswith(payload):
        return False
    if phase in COLLECTOR_PHASES and any((prefix+b'refused '+reason+b'\n').startswith(payload) for reason in REFUSALS):
        return False
    prefix = b'\n' + prefix + b'exit '
    for i in range(max(0,len(payload)-len(prefix)-MAX_TERMINAL_FIELDS),limit+1):
        tail = payload[i:]
        if prefix.startswith(tail) or (tail.startswith(prefix) and re.fullmatch(rb'[0-9 .-]*', tail[len(prefix):])):
            return False
    return True


def outcome(raw, label, status, limit, *, failure=None, require_collector=False, host_elapsed_ms=None):
    payload, evidence = parse(raw, label, status)
    evidence['host_elapsed_ms'] = host_elapsed_ms
    phase, remote = evidence['phase'], evidence['device_returncode']
    if failure:
        reason = failure
    elif (status == 255 and (remote != 255 or not evidence['framing_valid'])) or status < 0:
        # SSH can fail after stdout reported a remote exit but before exit
        # status delivery. Retain the checkpoint without admitting payload.
        reason = 'diagnostic_ssh_exit'
    elif not evidence['framing_valid'] or remote is not None and remote != status:
        reason = 'diagnostic_read_framing'
    elif len(payload) > limit:
        reason = 'diagnostic_output_limit'
    elif status == 0:
        expected = COLLECTOR_PHASES if require_collector else PHASES[1:]
        if remote == 0 and phase in expected:
            return payload
        reason = 'diagnostic_read_framing'
    elif remote == 255:
        reason = 'diagnostic_device_exit'
    elif status == 64 and phase == 'command':
        reason = 'diagnostic_header_refused'
    elif status == 65 and phase == 'command':
        reason = 'diagnostic_header_read_failed'
    elif remote in DEVICE_INTERRUPTED:
        reason = 'diagnostic_device_watchdog_or_signal'
    elif phase == 'header' and remote in (126, 127):
        reason = 'diagnostic_dispatch_failed'
    elif remote == 1 and evidence['refusal']:
        reason = 'diagnostic_collector_refused'
    else:
        reason = 'diagnostic_read_refused'
    raise PortraitReadRefusal(reason, evidence)
