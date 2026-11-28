"""Check a matched startup engineering trial; keep visible timing independent."""

from pathlib import Path
import re

import diagnostic_visit as stock
from prepare import DISPLAY, replace, source
from qualified_submit import ISOLATED_SEQUENCE, checked_submission
from run_daily_render import LABEL
from stock_ab_report import guarded_identities, lower_upper_median, time_value
from stock_ab_transaction import CLAIM_PROTOCOL, STATES, valid_installation_receipt, valid_journal


HERE = Path(__file__).resolve().parent
PURPOSE = 'portrait-notification-first-screen-ab'
SCHEDULE = ((0, 'warmup', 'A'), (0, 'warmup', 'B')) + tuple(
    (pair, 'measured', lane) for pair in range(1, 5) for lane in ('AB' if pair % 2 else 'BA'))
DRAW = (b'library_draw_begin', b'library_draw_end', b'framebuffer_write_end',
        b'library_send_accepted', b'library_wait_complete')
APP = re.compile(rb'WEREAD_TRIAL_STARTUP ([1-9][0-9]{0,18}) ([a-z0-9_]+)(?: ([1-9][0-9]{0,9}))?')
NOTICE = re.compile(rb'WEREAD_PORTRAIT_NOTICE ([0-9]{1,2}) ([0-9]{1,2}) ([0-9]{1,2})')
PATH = b'WEREAD_PORTRAIT_PATH direction_reads'
SNAPSHOT = b'WEREAD_FIRST_SCREEN_SNAPSHOT'
WIRE_LIMIT = 1024
MAX_NS = 60_000_000_000
OPTICAL_MAX_BRACKET_NS = 40_000_000


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def matched_launchers(a, b):
    """The only arm delta must select the first takeover's long-wait strategy."""
    require(replace(a, DISPLAY, DISPLAY.replace('take_display\n', 'take_display startup\n')) == b,
            'unmatched_polling_and_notification_launchers')
    require(all(anchor in b for anchor in ('wait_portrait_completion_hint || native_theme_wait_status=$?',
                'if read_single_record "$LOCK_DIR/native-theme-done"', 'weread_portrait_shell_publish', 'usleep 100000')),
            'unrecognized_wait_policy')


def schedule(labels):
    require(type(labels) is list and len(labels) == len(SCHEDULE) and
            all(type(label) is str and LABEL.fullmatch(label) for label in labels) and len(set(labels)) == len(labels),
            'invalid_first_screen_labels')
    return [dict(slot=i, pair=pair, role=role, lane=lane, label=label, visit=f'visits/{i:02d}-{lane}')
            for i, ((pair, role, lane), label) in enumerate(zip(SCHEDULE, labels, strict=True))]


def checked_schedule(rows):
    require(type(rows) is list and all(type(row) is dict for row in rows), 'invalid_first_screen_roster')
    expected = schedule([row.get('label') for row in rows])
    require(all(keys_equal(row, slot) for row, slot in zip(rows, expected, strict=True)),
            'changed_first_screen_roster')
    return expected


def keys_equal(record, expected):
    return (type(record) is dict and record.keys() == expected.keys()
            and all(type(record[key]) is type(value) and record[key] == value for key, value in expected.items()))


def device_program(base, reader):
    # Reuse the bounded receiver and same-launch binding, but do not include
    # the detailed watcher collector. The low-overhead app and launcher are
    # supplied independently of the diagnostic producer.
    require(type(reader) is bytes and 0 < len(reader) <= 64 * 1024, 'invalid_receiver_size')
    stock.check_arm_elf(reader, static=True)
    text = stock.device_program(base, reader).decode('ascii')
    collector = source(HERE/'collect.sh')
    binding = collector.split('collect_portrait_notification() (', 1)[0]
    binding = replace(binding, 'collect_portrait_notification)', 'collect_first_screen)')
    binding = replace(binding, stock.SNAPSHOT.decode('ascii'), SNAPSHOT.decode('ascii'))
    body = replace(text, collector, binding + source(HERE/'first-screen.sh')).encode('ascii')
    require(len(body) <= stock.MAX_HEADER, 'oversized_first_screen_program')
    return body


def bounds(value, *, duration=False):
    ceiling = MAX_NS if duration else 2**63 - 1
    require(type(value) is list and len(value) == 2 and all(type(x) is int for x in value)
            and (0 if duration else 1) <= value[0] <= value[1] <= ceiling, 'invalid_time_bracket')
    return value


def frame(raw, submission, lane):
    """Extract the first submitted Library frame, not an optical observation."""
    require(lane in ('A', 'B') and type(submission) is dict and submission.keys() == {
        'label', 'content', 'submitted_ns', 'observed_ns', 'synthetic_release_ns'} and
        type(submission['label']) is str and LABEL.fullmatch(submission['label']) and submission['content'] == 'entries',
        'invalid_first_screen_submission')
    origin, finish = bounds(submission['synthetic_release_ns'])
    submitted, observed = submission['submitted_ns'], submission['observed_ns']
    require(type(submitted) is int and type(observed) is int and finish <= submitted <= observed < 2**63,
            'invalid_first_screen_submission_order')
    require(type(raw) is bytes and 0 < len(raw) <= WIRE_LIMIT and raw.endswith(b'\n'), 'invalid_frame_receipt_length')
    rows = raw.split(b'\n')[:-1]
    envelope = SNAPSHOT + f" {submission['label']} {submitted} {observed}".encode('ascii')
    require(len(rows) == 9 and rows[0] == envelope and rows[1] == PATH, 'unbound_frame_or_different_portrait_path')
    notice = NOTICE.fullmatch(rows[2])
    require(notice is not None, 'missing_notification_accounting')
    waits, hints, errors = map(int, notice.groups())
    require(0 <= hints <= waits <= 28 and errors == 0 and (lane == 'B' or waits == 0), 'wrong_wait_arm_or_runtime_error')
    # A legitimate zero-hint B remains a sample. Selecting only wake hits
    # would bias the comparison of waiting strategies.
    markers = []
    for raw_row in rows[3:]:
        row = APP.fullmatch(raw_row)
        require(row is not None and int(row[1]) < 2**63, 'invalid_frame_marker')
        markers.append((row[2], int(row[1]), int(row[3]) if row[3] else None))
    (orientation, rotation_time, rotation_update), *draws = markers
    require(orientation in (b'rotation_0', b'rotation_180') and rotation_update is None and
            tuple(row[0] for row in draws) == DRAW, 'missing_or_reordered_frame_markers')
    draw, render, write, send, wait = (row[1] for row in draws)
    marker = draws[-2][2]
    require(finish < draw == rotation_time < render < write < send <= submitted < wait <= origin + MAX_NS
            and all(row[2] is None for row in draws[:3]) and 0 < (marker or 0) <= 2**32-1
            and marker == draws[-1][2], 'unmatched_same_frame_send_wait')
    return dict(submission=submission, rotation=int(orientation.split(b'_')[1]), waits=waits, hints=hints,
                render_ns=render, send_ns=send, driver_wait_ns=wait, update=marker,
                release_to_driver_wait_ns=[wait-finish, wait-origin], optical_completion_measured=False)


def difference(a, b):
    return [a[0]-b[1], a[1]-b[0]]


def optical_interval(optical, measured):
    """Draft interval arithmetic for an independently qualified capture, not a capture verifier."""
    submission = measured['submission']
    require(type(optical) is dict and set(optical) == {
        'label', 'clock', 'method', 'submitted_ns', 'update', 'splash_onset', 'splash_offset', 'first_library'}
        and optical['label'] == submission['label'] and optical['clock'] == 'CLOCK_MONOTONIC'
        and optical['method'] == 'synchronized_visible_frames' and type(optical['submitted_ns']) is int
        and optical['submitted_ns'] == submission['submitted_ns'] and type(optical['update']) is int
        and optical['update'] == measured['update'], 'unbound_optical_evidence')
    release = bounds(submission['synthetic_release_ns'])
    onset, offset, library = (bounds(optical[key]) for key in ('splash_onset', 'splash_offset', 'first_library'))
    require(all(pair[1] - pair[0] <= OPTICAL_MAX_BRACKET_NS for pair in (onset, offset, library)),
            'optical_capture_uncertainty_exceeds_limit')
    require(release[1] <= onset[0] <= onset[1] < offset[0] <= library[1]
            and measured['send_ns'] <= library[0] and library[1] - release[0] <= MAX_NS,
            'unresolved_visible_frame_order')
    full, dwell = difference(library, release), difference(offset, onset)
    # The qualified capture must show that the splash ends no later than
    # Library appearance. The two transitions may share a video bracket.
    before_splash = difference(onset, release)
    after_splash = difference(library, offset)
    elapsed = [before_splash[0] + max(0, after_splash[0]), before_splash[1] + after_splash[1]]
    return dict(release_to_visible_ns=full, visible_splash_dwell_ns=dwell, first_screen_ns=elapsed)


def paired_driver(a, b):
    require(a['rotation'] == b['rotation'], 'different_pair_rotation')
    return difference(bounds(a['release_to_driver_wait_ns'], duration=True),
                      bounds(b['release_to_driver_wait_ns'], duration=True))


def visible_criterion(visible, driver):
    """Prespecified decision rule; only for four independently qualified visible pairs."""
    require(len(visible) == len(driver) == 4, 'incomplete_prespecified_pairs')
    median = lower_upper_median(visible)
    return sum(row[0] > 0 for row in visible) >= 3 and median[0] > 0 and lower_upper_median(driver)[0] >= 0


def closed_submission(report, journal, baseline):
    """Prove receipt, retired writers, unchanged original and native handback."""
    require(type(report) is dict and type(report.get('label')) is str and LABEL.fullmatch(report['label']) and
            report.get('device_accessed') is True and report.get('released') is True and
            report.get('owner_and_token_checked') is True and report.get('recovery_required') is False and
            report.get('acquisition') == 'acquired' and report.get('recovery_only') is not True and
            not {'error', 'refused', 'close_reason'} & report.keys(), 'unconfirmed_first_screen_handback')
    submitted = checked_submission(report, ISOLATED_SEQUENCE, isolated=True)
    steps = {step['mode']:step for step in report['operations']}
    require(all(steps[mode].get('receipt') == {'state':STATES[mode]} for mode in STATES if mode in steps) and
            all(steps[mode].get('load_retired') is True for mode in ('stage','install')), 'unretired_first_screen_operation')
    require(valid_installation_receipt(baseline, 'original') and guarded_identities(report) is not None and
            report['guard_checks'][0]['receipt'] == baseline and valid_journal(journal, report['label']) and
            journal['phase'] == 'absent' and journal['load_pending'] is None and journal['original'] == baseline and
            journal['restored'] is True and journal['guard_complete'] is True, 'unverified_first_screen_original')
    started, acquired, returned = (time_value(report.get(key))
                  for key in ('started_at_utc', 'acquired_at_utc', 'released_at_utc'))
    before, audit_before, audit_after = (time_value(row.get('at')) for row in report['guard_checks'])
    installed, prepared, absent = (time_value(steps[key].get('at')) for key in ('install', 'prepare', 'absent'))
    require(started <= acquired <= installed <= before <= audit_before <= prepared <= absent <= audit_after <= returned
            and acquired < returned, 'out_of_order_first_screen_handback')
    return submitted, acquired, returned


def engineering_report(roster, records, owner, baseline):
    """Check a complete batch of closed receipts; never infer or accept an optical endpoint."""
    slots = checked_schedule(roster)
    require(type(records) is list and len(records) == len(slots) and type(owner) is str and bool(owner),
            'incomplete_first_screen_attempts')
    by_pair = {}
    previous_return = previous_wait = None
    for slot, (report, journal, raw) in zip(slots, records, strict=True):
        expected = {key:value for key, value in slot.items() if key != 'visit'} | {
            'purpose':PURPOSE, 'owner':owner, 'protocol':'isolated_stock_launch', 'measurement_build':'temporary_measurement_build',
            'fixture':'disposable_public', 'claim_protocol':CLAIM_PROTOCOL}
        require(type(report) is dict and keys_equal({key:report.get(key) for key in expected}, expected),
                'foreign_first_screen_attempt')
        submitted, acquired, returned = closed_submission(report, journal, baseline)
        measured = frame(raw, submitted, slot['lane'])
        require(previous_return is None or acquired >= previous_return, 'overlapping_first_screen_visits')
        require(previous_wait is None or submitted['synthetic_release_ns'][0] > previous_wait, 'reset_first_screen_clock')
        previous_return, previous_wait = returned, measured['driver_wait_ns']
        by_pair.setdefault(slot['pair'], {})[slot['lane']] = measured
    pairs = [dict(pair=pair, order='AB' if pair % 2 else 'BA',
                  driver_wait_saving_ns=paired_driver(group['A'], group['B']))
             for pair, group in by_pair.items() if pair]
    return dict(result='unmeasured_visible_first_screen', pairs=pairs, excluded_warmups=2,
                median_driver_wait_saving_ns=lower_upper_median([row['driver_wait_saving_ns'] for row in pairs]),
                optical_completion_measured=False)
