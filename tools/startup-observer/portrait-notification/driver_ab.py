"""Measure launcher takeover and Library driver endpoints, never visible ink."""

import re

import first_screen as frame_trial
from first_screen import bounds, closed_submission, difference, keys_equal, require
from portrait_read_wire import PortraitReadRefusal
from prepare import replace, source
from qualified_submit import PORTRAIT_DRIVER_PURPOSE as PURPOSE, qualify
from run_daily_render import Refused
from stock_ab_report import lower_upper_median
from stock_ab_transaction import CLAIM_PROTOCOL


TAKEOVER_CLOCK = '/proc/uptime first field'
QUANTUM_NS = 10_000_000
WIRE_LIMIT = frame_trial.WIRE_LIMIT + 1536 + 640
BUILD = 'temporary_measurement_build'
SNAPSHOT = b'WEREAD_DRIVER_STARTUP_SNAPSHOT'
RECEIPT = 'portrait-driver.json'
ENDPOINTS = ('takeover_ns', 'portrait_command_ns', 'release_to_send_ns', 'release_to_wait_ns')
PARENT = ('entry', 'profile_ready', 'lock_owned', 'power_fifos_ready', 'observer_parent_registered',
          'observer_permission', 'power_ready', 'cover_ready', 'epdc_wm_begin', 'epdc_wm_done',
          'epdc_running_checked', 'epdc_mode_done', 'portrait_done', 'status_begin', 'status_done',
          'wm_query_begin', 'wm_query_done', 'guard_begin', 'guard_ready', 'status_stop_begin',
          'status_stop_done', 'display_ready')
CHILD = ('observer_child_published', 'observer_stream_published')
PORTRAIT = ('portrait_call', 'portrait_permission', 'portrait_completion', 'portrait_retirement', 'portrait_return')
EXTRA = ('portrait_read_before', 'portrait_long_poll_before', 'portrait_long_poll_after')
MISSING = frozenset((b'direction_path_unavailable', b'launcher_wait_counters_unavailable', b'library_frame_snapshot_unavailable',
                     b'takeover_trace_unavailable', b'portrait_trace_unavailable'))
STAMP = re.compile(rb'(0|[1-9][0-9]{0,11})\.([0-9]{2}) ([a-z_]{1,32})')


def device_program(first_screen_program):
    """Use the same guarded visit and receiver, with an explicit driver snapshot."""
    text = first_screen_program.decode('ascii')
    # The host has already closed the original request channel. Verify its
    # absent paths and the full session/anchor chain without taking its lock
    # again. The ordinary close path still independently proves channel idle.
    close = '    if [ "$1" = close ]; then stock_request_absent && channel_idle; return; fi'
    text = replace(text,close,'''    if [ "$1" = close ]; then
        stock_request_absent && { [ "${2-}" = read_only ] || channel_idle; }; return
    fi''')
    require(text.count('stock_request_anchor "$1"') == 2, 'unexpected_driver_request_anchor_boundary')
    text = text.replace('stock_request_anchor "$1"', 'stock_request_anchor "$1" "${2-}"')
    first = '\nportrait_diagnostic_receipt() (\n'
    end = '\n# Read only the bounded trial markers from the same live, submitted GUI.'
    require(text.count(first) == text.count(end) == 1, 'unexpected_driver_collector_boundary')
    begin = text.index(first)
    finish = text.index(end, begin)
    receipt = text[begin:finish]
    anchor_start = '\n    shell_trusted=1\n'
    anchor_end = '    rows=$(collect_first_screen) || return 1\n'
    require(receipt.count(anchor_start) == receipt.count(anchor_end) == 1, 'unexpected_driver_anchor_boundary')
    start = receipt.index(anchor_start) + len(anchor_start)
    anchor = receipt[start:receipt.index(anchor_end, start)]
    # The immutable optical template already has the checked anchor reader.
    # Keep its checks verbatim instead of requiring a new optical seal.
    text = text[:begin] + '\nportrait_diagnostic_load_anchor() {\n' + anchor + '}\n' + text[finish:]
    # The driver snapshot owns both full proofs. Preserve the shared frame
    # reader's bounded file checks and keep the optical program untouched.
    start = text.index('\ncollect_first_screen() (', begin)
    prefix, collector = text[:start], text[start:]
    require(collector.count('portrait_diagnostic_identity') == 3, 'unexpected_driver_frame_proof_boundary')
    text = prefix + collector.replace('portrait_diagnostic_identity', 'driver_frame_binding')
    dispatch = '\ncase "$mode" in\n    portrait_diagnostic) portrait_diagnostic_receipt 2>/dev/null || fail diagnostic_snapshot;;'
    text = replace(text, dispatch, '\n' + source(frame_trial.HERE/'driver-ab.sh') +
                   '\ncase "$mode" in\n    portrait_diagnostic) driver_startup_snapshot 2>/dev/null || fail diagnostic_snapshot;;')
    bounded = text.encode('ascii')
    require(len(bounded) <= frame_trial.stock.MAX_HEADER, 'oversized_driver_program')
    return bounded


def ticks(rows, kind, expected, optional):
    output = {}
    required_order = []
    for raw in rows:
        prefix = f'WEREAD_{kind} '.encode('ascii')
        record = STAMP.fullmatch(raw.removeprefix(prefix)) if raw.startswith(prefix) else None
        require(record is not None, 'invalid_launcher_tick')
        tag = record[3].decode('ascii')
        require(tag not in output and (tag in expected or tag in optional), 'duplicate_or_unknown_launcher_tick')
        output[tag] = int(record[1]) * 100 + int(record[2])
        if tag in expected:
            required_order.append(tag)
    require(tuple(required_order) == expected, 'missing_or_reordered_launcher_tick')
    ordered(output, expected)
    return output


def ordered(samples, names):
    stamps = [samples[tag] for tag in names]
    require(all(a <= b for a,b in zip(stamps,stamps[1:])), 'reversed_launcher_tick')


def span(start, end):
    nominal = (end - start) * QUANTUM_NS
    require(0 <= nominal < frame_trial.MAX_NS, 'out_of_window_launcher_span')
    return [max(0, nominal - QUANTUM_NS), nominal + QUANTUM_NS]


def snapshot(raw, submission, lane):
    require(type(raw) is bytes and 0 < len(raw) <= WIRE_LIMIT and raw.endswith(b'\n'), 'invalid_driver_snapshot_size')
    data = raw.split(b'\n')[:-1]
    require(len(data) > 9 and data[0].startswith(SNAPSHOT+b' '), 'not_a_driver_snapshot')
    app = b'\n'.join([frame_trial.SNAPSHOT + data[0][len(SNAPSHOT):], *data[1:9]]) + b'\n'
    frame = frame_trial.frame(app, submission, lane)
    handoff = [row for row in data[9:] if row.startswith(b'WEREAD_HANDOFF ')]
    portrait = data[9+len(handoff):]
    require(len(handoff) in (len(PARENT), len(PARENT)+len(CHILD)) and
            len(PORTRAIT) <= len(portrait) <= len(PORTRAIT)+len(EXTRA), 'unexpected_launcher_row_count')
    # Status stop is optional in the original launcher; a missing half of
    # that path is not a measurement. Compare the same variant within a pair.
    stop_status = any(row.endswith(b' status_stop_begin') for row in handoff)
    parent = PARENT if stop_status else PARENT[:-3]+PARENT[-1:]
    shell = ticks(handoff, 'HANDOFF', parent, CHILD)
    require(set(shell) == set(parent+CHILD), 'incomplete_power_observer_path')
    ordered(shell, ('power_fifos_ready', 'observer_child_published', 'observer_stream_published', 'power_ready'))
    ordered(shell, ('observer_child_published', 'observer_permission'))
    portrait_ticks = ticks(portrait, 'PORTRAIT_SHELL', PORTRAIT, EXTRA)
    chain = shell | portrait_ticks
    ordered(chain, ('epdc_mode_done', *PORTRAIT, 'portrait_done', 'display_ready'))
    require('portrait_read_before' in chain, 'missing_authoritative_read_tick')
    ordered(chain, ('portrait_permission', 'portrait_read_before', 'portrait_completion'))
    polling = ('portrait_long_poll_before', 'portrait_long_poll_after')
    if any(key in chain for key in polling):
        require(all(key in chain for key in polling), 'incomplete_optional_poll_span')
        ordered(chain, ('portrait_permission', *polling, 'portrait_read_before'))
    before, after = submission['synthetic_release_ns']
    return {'takeover_clock':TAKEOVER_CLOCK, 'shell_quantum_ns':QUANTUM_NS,
            'library_clock':'CLOCK_MONOTONIC', 'rotation':frame['rotation'], 'statusbar_stopped':stop_status,
            'waits':frame['waits'], 'hints':frame['hints'], 'render_ns':frame['render_ns'],
            'send_ns':frame['send_ns'], 'driver_wait_ns':frame['driver_wait_ns'], 'update':frame['update'],
            'takeover_ns':span(shell['cover_ready'], shell['display_ready']),
            'portrait_command_ns':span(portrait_ticks['portrait_call'], portrait_ticks['portrait_return']),
            'release_to_send_ns':[frame['send_ns']-after,frame['send_ns']-before],
            'release_to_wait_ns':frame['release_to_driver_wait_ns'], 'optical_completion_measured':False}


def collect(transport, submission, lane):
    try:
        raw = transport.read_portrait_diagnostic(WIRE_LIMIT)
        header = SNAPSHOT + f" {submission['label']} {submission['submitted_ns']} {submission['observed_ns']}\n".encode('ascii')
        if raw.startswith(header + b'WEREAD_DRIVER_UNAVAILABLE ') and raw.endswith(b'\n'):
            reason = raw[len(header)+len(b'WEREAD_DRIVER_UNAVAILABLE '):-1]
            require(reason in MISSING, 'unrecognized_driver_refusal')
            return {'status':'unavailable', 'reason':reason.decode('ascii')}
        observed = snapshot(raw, submission, lane)
    except PortraitReadRefusal as problem:
        return {'status':'unavailable', 'reason':str(problem), 'read_evidence':problem.evidence}
    except Refused as problem:
        return {'status':'unavailable', 'reason':str(problem)}
    except (ValueError, KeyError, TypeError):
        return {'status':'unavailable', 'reason':'invalid_same_launch_driver_snapshot'}
    return {'status':'collected', 'submission':submission, 'records':raw.decode('ascii').splitlines(), 'observed':observed}


def checked_record(slot, owner, baseline, report, journal, receipt):
    expected = {key:value for key,value in slot.items() if key != 'visit'} | {
        'purpose':PURPOSE, 'owner':owner, 'protocol':'isolated_stock_launch', 'measurement_build':BUILD,
        'fixture':'disposable_public', 'claim_protocol':CLAIM_PROTOCOL}
    require(type(report) is dict and keys_equal({key:report.get(key) for key in expected},expected), 'foreign_driver_attempt')
    submission, acquired, returned = closed_submission(report,journal,baseline)
    require(report.get('primary') == 'qualified' and report.get('qualified') == qualify(report), 'unqualified_driver_submission')
    require(type(receipt) is dict and receipt.get('label') == slot['label'] and receipt.get('purpose') == PURPOSE and
            receipt.get('released') is True and receipt.get('startup_timing_eligible') is False and
            receipt.get('status') == 'collected' and receipt.get('submission') == submission, 'driver_snapshot_unavailable')
    rows = receipt.get('records')
    require(type(rows) is list and 9 < len(rows) <= 43 and all(type(row) is str and 0 < len(row) <= 100 and
            row.isascii() and '\n' not in row for row in rows), 'invalid_driver_snapshot_records')
    result = snapshot(('\n'.join(rows)+'\n').encode('ascii'),submission,slot['lane'])
    require(receipt.get('observed') == result, 'changed_driver_observation')
    return result | {'synthetic_release_ns':submission['synthetic_release_ns']}, acquired, returned


def paired(a, b):
    require((a['rotation'],a['statusbar_stopped']) == (b['rotation'],b['statusbar_stopped']), 'different_pair_display_path')
    return {name:difference(bounds(a[name],duration=True),bounds(b[name],duration=True)) for name in ENDPOINTS}


def report_pairs(roster, samples):
    slots = frame_trial.checked_schedule(roster)
    require(len(samples) <= len(slots), 'invalid_driver_prefix')
    pairs = []
    for index in range(2,len(samples)-1,2):
        group = {slots[i]['lane']:samples[i] for i in (index,index+1)}
        row = dict(pair=slots[index]['pair'],order=slots[index]['lane']+slots[index+1]['lane'],
                   saving_ns=paired(group['A'],group['B']))
        pairs.append(row)
    median = {key:lower_upper_median([row['saving_ns'][key] for row in pairs]) for key in ENDPOINTS} if pairs else None
    verdict = 'incomplete'
    if len(samples) == len(slots):
        positive = sum(row['saving_ns']['takeover_ns'][0]>0 for row in pairs)
        negative = sum(row['saving_ns']['takeover_ns'][1]<=0 for row in pairs)
        if positive >= 3 and median['takeover_ns'][0] > 0:
            verdict = 'takeover_improved'
        elif negative >= 3 and median['takeover_ns'][1] <= 0:
            verdict = 'takeover_not_improved'
        else:
            verdict = 'takeover_inconclusive'
    return dict(result=verdict,warmups=min(2,len(samples)), measured_pairs=len(pairs),pairs=pairs,
                median_saving_ns=median,optical_completion_measured=False,visible_first_screen='unmeasured')
