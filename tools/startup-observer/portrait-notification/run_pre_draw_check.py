"""Seal and operate two non-sample pre-draw checks in fixed A, B order."""

import argparse
import json
import os
from pathlib import Path
import re
import resource
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
import zlib

HERE = Path(__file__).resolve().parent
if __name__ == '__main__':
    sys.path[:0] = [str(HERE), str(HERE.parent)]

import driver_ab as metric
import first_screen as frame
import freeze_first_screen as frozen
import pre_draw as trace
from load_progress import DIAGNOSTIC_INSTALL_SECONDS, DIAGNOSTIC_RECEIVE_SECONDS
from portrait_read_wire import PHASES, REFUSALS
from prepare import replace
from qualified_submit import PORTRAIT_PRE_DRAW_PURPOSE as PURPOSE
from run_daily_render import LABEL, Refused
from run_driver_ab import (APPROVAL as DRIVER_PLAN, LIVE_NOTE as DRIVER_NOTE, STOP, checked_material, locked_record,
                           pinned, private_directory, request_program, returned_prefix)
from run_stock_ab_range import LEASE_TOOL, controller_guard
from run_stock_ab_visit import MAX_HEADER, PORTRAIT_READ, audit_reference, execute, invocation, references
from stock_ab_freeze import same
from stock_ab_transaction import valid_installation_receipt, valid_journal


OWNER = 'weread-portrait-pre-draw-check'
PLAN = 'pre-draw-plan.json'
VALIDATED = 'pre-draw-validated.json'
REHEARSED = 'pre-draw-rehearsed.json'
LIVE_NOTE = '# Pre-draw diagnostic only; use the shared stock visit operator.\n'
BUDGETS = dict(receive_deadline_s=DIAGNOSTIC_RECEIVE_SECONDS, host_install_deadline_s=DIAGNOSTIC_INSTALL_SECONDS)


def need(ok, reason):
    if not ok:
        raise Refused(reason)


def slot(index, label):
    need(type(index) is int and index in (0, 1) and type(label) is str and LABEL.fullmatch(label), 'invalid_predraw_slot')
    lane = 'AB'[index]
    return dict(slot=index, lane=lane, label=label, role='pre_draw_check', pair=0, visit=f'visits/{index:02d}-{lane}')


def inputs(work, returned, verified):
    material = Path(locked_record(returned/DRIVER_PLAN)['material'])
    first, originals, baseline = checked_material(work, material)
    _, previous, prior_baseline = pinned(returned, material)
    need(baseline == prior_baseline and private_directory(verified), 'unmatched_predraw_inputs')
    prepared = verified/'pre-draw'
    proof = locked_record(prepared/'offline-verified.json')
    tested = locked_record(verified/'logs/verification.json')
    controls = tested['guest']['controls']
    need(tested['generated'] == proof and tested['physical_access'] is False and tested['lease_requested'] is False and
         tested['same_member_content_and_metadata_between_guest_inputs_and_final_material'] is True and
         tested['guest']['firmware'] == '5.20.1' and tested['guest']['guest_removed'] is True and
         [item['lane'] for item in controls] == list('AB') and
         all(item['same_frame_wait'] is True and item['trial_elf_exact'] is True and item['physical_access'] is False and
             item['application_stages'] == len(trace.APP_STAGES) and item['launch_boundaries'] == list(trace.SHELL_STAGES)
             for item in controls), 'unverified_predraw_material')
    need(proof['purpose'] == 'predraw_offline_diagnostic' and proof['source_commit'] == first['source_commit'] and
         proof['physical_dispatch_available'] is False and proof['same_trial_elf'] is True and
         proof['performance_samples'] == 0 and proof['optical_completion_measured'] is False and
         proof['matched_members'] == first['outer_members'] and set(proof['arms']) == set('AB'), 'wrong_predraw_material')
    old_labels = [row['label'] for row in originals + previous]
    for lane in 'AB':
        arm = proof['arms'][lane]
        label = arm['label']
        need(type(label) is str and LABEL.fullmatch(label) and label not in old_labels, 'reused_predraw_material_label')
        old_labels.append(label)
        need(frozen.regular(prepared/f'{lane}.tgz', 180*frozen.MIB) == arm['archive_bytes'], 'different_predraw_archive_size')
    return material, first, baseline, previous, prepared, proof, set(old_labels)


def program(material, first, prepared, proof, chosen):
    index, lane, label = (chosen[k] for k in ('slot', 'lane', 'label'))
    original = first['schedule'][index]
    source = material/original['visit']/'device.sh'
    base = request_program(source, chosen, original['label'], first['header_bytes'][index]).decode('ascii')
    arm = proof['arms'][lane]
    path = prepared/f'{lane}.device.sh'
    frozen.regular(path, MAX_HEADER)
    checked = path.read_text('ascii')
    fence = trace.SHEBANG + trace.FENCE
    need(checked.startswith(fence) and checked.count(arm['label']) == 3 and label not in checked and
         len(invocation(checked.encode('ascii'), PORTRAIT_READ, arm['label'])[1]) == arm['header_bytes'], 'different_fenced_predraw_header')
    old_size, new_size = str(first['archive_bytes'][lane]), str(arm['archive_bytes'])
    old = trace.members(base)
    new = trace.members(checked)
    need(len(new) == proof['matched_members'] and old.keys() == new.keys() and
         all(new[name] == size for name, size in old.items() if name != frozen.LAUNCHER) and
         base.count(old_size) == checked.count(new_size) == 3, 'different_predraw_manifest')
    base = base.replace(old_size, new_size)
    base = replace(base, f'{frozen.LAUNCHER} {old[frozen.LAUNCHER]} -rwxr-xr-x',
                   f'{frozen.LAUNCHER} {new[frozen.LAUNCHER]} -rwxr-xr-x')
    code = trace.collector_program(base.encode('ascii')).decode('ascii')
    prefix = trace.SHEBANG + DRIVER_NOTE
    need(code.startswith(prefix) and code[len(prefix):] == checked[len(fence):].replace(arm['label'], label),
         'physical_predraw_program_differs_from_verified_body')
    body = (trace.SHEBANG + LIVE_NOTE + code[len(prefix):]).encode('ascii')
    return body, len(invocation(body, PORTRAIT_READ, label)[1])


def at(plan, chosen):
    return plan/chosen['visit']


def metadata(chosen):
    return {k:v for k,v in chosen.items() if k != 'visit'} | BUDGETS | dict(purpose=PURPOSE, claim_protocol=frozen.SCOPE['claim_protocol'])


def original_reference(attempt, archive):
    path = attempt/'original-audit-input'
    frozen.regular(path, frozen.MIB)
    return audit_reference(path) == references(archive)


def rebound(readback, superseded, previous_return, material, first):
    """Use a later independent three-file readback, not the refused live identity."""
    old = locked_record(superseded/PLAN)
    a, b = old['slots']
    stopped = at(superseded, a)/'attempt'
    need(old['purpose'] == PURPOSE and old['owner'] == OWNER and private_directory(stopped) and
         not os.path.lexists(at(superseded, b)/'attempt') and
         not any(os.path.lexists(stopped/k) for k in ('private-token','recovery.json')), 'unclosed_superseded_predraw')
    refused, journal = (frozen.record(stopped/k) for k in ('operations.json','device-progress.json'))
    absent = next((row['receipt'] for row in refused['operations'] if row['mode'] == 'absent' and row['status'] == 0), None)
    need(all(refused.get(k) == v for k,v in metadata(a).items()) and refused['owner'] == OWNER and
         refused['refused'] == 'installation_baseline_mismatch' and refused['released'] is True and
         refused['owner_and_token_checked'] is True and refused['recovery_required'] is False and
         valid_journal(journal, a['label']) and journal['phase'] == 'absent' and journal['load_pending'] is None and
         not journal['navigation_possible'] and absent == journal['original'] | {'state':'absent'} and
         original_reference(stopped, material/'A.tgz'), 'unverified_superseded_return')
    directory = readback/'attempt'
    need(private_directory(directory) and not any(os.path.lexists(directory/k) for k in ('private-token','recovery.json')),
         'unclosed_predraw_readback')
    plan, proof, data = (locked_record(readback/'plan.json'), frozen.record(directory/'operations.json'),
                         locked_record(readback/'installation-baseline.json'))
    need(valid_installation_receipt(data, 'original') and plan['purpose'] == 'production_original_readback' and
         plan['model'] == first['scope']['device'] and plan['firmware'] == first['scope']['firmware'] and
         plan['device_write'] is False and plan['app_launch'] is False and
         plan['production_revision'] == proof['source_revision'] == first['source_commit'] and
         LABEL.fullmatch(plan['label']) and plan['label'] == proof['label'] and
         proof['files'] == {key:{'bytes':int(data[key].split(':')[2]),'byte_equal':True} for key in ('document','launch','application')} and
         plan['files'] == {key:row['bytes'] for key,row in proof['files'].items()} and
         all(proof.get(k) is True for k in ('device_accessed','read_only','remote_completed','stable_identities',
                                           'native_state_stable','independent_native_check','released','valid_baseline','owner_and_token_checked')) and
         all(proof.get(k) is False for k in ('recovery_required','recovery_only','cleanup_required_on_device')) and
         not {'reason','close_reason'} & proof.keys() and all(proof.get(k) == data for k in ('before','after','final')),
         'unverified_predraw_readback')
    t = frame.time_value
    need(t(previous_return) < t(refused['released_at_utc']) == t(plan['prior_refused_returned_at']) <
         t(proof['acquired_at_utc']) < t(proof['released_at_utc']), 'out_of_order_predraw_readback')
    refs = readback/'references'
    for key in plan['files']:
        need(frozen.regular(refs/key, 110*frozen.MIB) == plan['files'][key], 'different_predraw_readback_reference')
    original = (refs/'document').read_bytes() + (refs/'launch').read_bytes()
    need(all(original == references(material/f'{lane}.tgz') for lane in 'AB'), 'different_predraw_readback_original')
    return data, proof['released_at_utc'], {a['label'],b['label'],plan['label']}


def configuration(rows, widths, material, first, prior, verified, returned, proof, readback, superseded):
    return BUDGETS | dict(purpose=PURPOSE, owner=OWNER, slots=rows, header_bytes=widths, prior_return_utc=prior,
                          material=str(material), verified=str(verified), returned=str(returned), scope=first['scope'],
                          readback=str(readback) if readback else None, superseded=str(superseded) if superseded else None,
                          source_commit=first['source_commit'], archive_bytes={k:v['archive_bytes'] for k,v in proof['arms'].items()},
                          performance_samples=0, optical_completion_measured=False)


def read_plan(work, verified, returned, *, readback=None, superseded=None, seal=False):
    material, first, baseline, previous, prepared, proof, excluded = inputs(work, returned, verified)
    prior = returned/previous[-1]['visit']/'attempt'
    need(private_directory(prior) and not any(os.path.lexists(prior/k) for k in ('private-token','recovery.json')),
         'unconfirmed_predraw_original_return')
    _, _, handback = metric.checked_record(previous[-1], locked_record(returned/DRIVER_PLAN)['owner'], baseline,
                                           *(frozen.record(prior/k) for k in ('operations.json','device-progress.json', metric.RECEIPT)))
    prior_time = handback.isoformat()
    need(bool(readback) == bool(superseded), 'readback_and_superseded_work_required')
    if seal:
        need(len(returned_prefix(returned, previous, baseline)) == len(previous) and
             original_reference(prior, material/f"{previous[-1]['lane']}.tgz"), 'unverified_prior_driver_batch')
    if readback:
        baseline, prior_time, used = rebound(readback, superseded, prior_time, material, first)
        excluded |= used
    if seal:
        labels = []
        while len(labels) < 2:
            label = secrets.token_hex(8)
            if label not in excluded:
                excluded.add(label)
                labels.append(label)
    else:
        stored = locked_record(work/PLAN)
        labels = [row['label'] for row in stored['slots']]
        need(len(labels) == len(set(labels)) == 2 and not excluded.intersection(labels), 'reused_predraw_visit_label')
    rows = [slot(i, label) for i, label in enumerate(labels)]
    programs = [program(material, first, prepared, proof, row) for row in rows]
    expected = configuration(rows, [width for _,width in programs], material, first, prior_time, verified, returned, proof,
                             readback, superseded)
    if not seal:
        need(stored == expected and locked_record(work/'installation-baseline.json') == baseline and private_directory(work/'visits'),
             'changed_predraw_plan')
    return expected, baseline, [code for code,_ in programs], prepared


def seal(work, verified, returned, busybox, **original):
    frozen.isolated()
    plan, baseline, programs, prepared = read_plan(work, verified, returned, seal=True, **original)
    for body in programs:
        trace.check_shells(body, busybox)
    (work/'visits').mkdir(mode=0o700)
    for row, body in zip(plan['slots'], programs, strict=True):
        directory = at(work, row)
        directory.mkdir(mode=0o700)
        script = directory/'device.sh'
        frozen.save(script, body)
        frozen.save(directory/'program-seal.json', frozen.json_bytes({'slot': row, 'file': sealed_file(script, MAX_HEADER)}))
        archive = directory/'inputs.tgz'
        original = prepared/f"{row['lane']}.tgz"
        with original.open('rb') as src, archive.open('xb') as out:
            shutil.copyfileobj(src, out, frozen.MIB)
        archive.chmod(0o400)
        need(same(archive, original), 'different_predraw_archive_copy')
    frozen.save(work/'installation-baseline.json', frozen.json_bytes(baseline))
    frozen.save(work/PLAN, frozen.json_bytes(plan))


def sealed_file(path, limit):
    frozen.regular(path, limit)
    info = path.stat()
    need(stat.S_IMODE(info.st_mode) == 0o400 and info.st_nlink == 1, 'unsealed_predraw_input')
    return [info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns]


def leaf(work, row, body, prepared, plan, *, recovery=False):
    directory = at(work, row)
    need(private_directory(directory), 'unsafe_predraw_visit')
    script = directory/'device.sh'
    identity = sealed_file(script, MAX_HEADER)
    need(locked_record(directory/'program-seal.json') == {'slot':row, 'file':identity} and
         identity[2] == len(body) and script.read_bytes() == body, 'changed_predraw_visit_program')
    if not recovery:
        archive = directory/'inputs.tgz'
        lane = row['lane']
        need(sealed_file(archive, 180*frozen.MIB)[2] == plan['archive_bytes'][lane] and
             same(archive, prepared/f'{lane}.tgz'), 'changed_predraw_visit_archive')
    return metadata(row), body


def one(work, bound, index, *, preflight=False, recovery=False):
    plan, baseline, programs, prepared = bound
    row = plan['slots'][index]
    directory = at(work, row)
    args = SimpleNamespace(work=work, plan=directory, owner=OWNER, lease_tool=Path(LEASE_TOOL), preflight=preflight,
                           recover=directory/'attempt' if recovery else None, expected_installation=baseline,
                           stop_before_acquire=work/STOP)
    if not (preflight or recovery):
        args.expected_archive_identity = locked_record(work/VALIDATED)['archives'][row['lane']][0]

    def verify(found_work, found_plan, *, recovery):
        need((found_work, found_plan) == (work, directory), 'foreign_predraw_visit')
        material = leaf(work, row, programs[index], prepared, plan, recovery=recovery)
        if not (preflight or recovery):
            need(sealed_file(directory/'inputs.tgz', 180*frozen.MIB) == args.expected_archive_identity,
                 'changed_predraw_visit_archive')
        return material

    return execute(args, diagnostic_verifier=verify, collect_diagnostic=trace.collect)


def recover(work, index):
    """Use only the original local seal and the shared close-only procedure."""
    plan = locked_record(work/PLAN)
    row = slot(index, plan['slots'][index]['label'])
    need(plan['slots'][index] == row and plan['purpose'] == PURPOSE and plan['owner'] == OWNER and
         all(plan.get(k) == v for k,v in BUDGETS.items()), 'wrong_predraw_recovery_plan')
    directory = at(work, row)
    script = directory/'device.sh'
    seal = locked_record(directory/'program-seal.json')
    need(seal == {'slot':row, 'file':sealed_file(script, MAX_HEADER)}, 'changed_predraw_recovery_program')
    body = script.read_bytes()
    need(body.startswith((trace.SHEBANG + LIVE_NOTE).encode('ascii')) and
         len(invocation(body, PORTRAIT_READ, row['label'])[1]) == plan['header_bytes'][index], 'wrong_predraw_recovery_program')
    return one(work, (plan, None, {index:body}, None), index, recovery=True)


def checked_result(row, baseline, report, journal, receipt, size):
    expected = metadata(row) | dict(owner=OWNER, protocol='isolated_stock_launch', measurement_build='temporary_diagnostic_build',
                                   fixture='disposable_public', primary='not_timed', native_guard_verified=True)
    need(frame.keys_equal({k:report.get(k) for k in expected}, expected) and 'qualified' not in report, 'foreign_predraw_attempt')
    submission, acquired, returned = frame.closed_submission(report, journal, baseline)
    install = next(entry['install_receive'] for entry in report['operations'] if entry['mode'] == 'install')
    need(type(install) is dict and install.get('eof_observed') is True and install['state'] == 'eof' and
         all(type(install.get(k)) is int and install[k] == size for k in ('archive_bytes','bytes_read','bytes_written')),
         'inexact_predraw_receive')
    need(receipt.get('label') == row['label'] and receipt.get('purpose') == PURPOSE and receipt.get('released') is True and
         receipt.get('startup_timing_eligible') is False, 'unbound_predraw_receipt')
    if receipt.get('status') == 'unavailable':
        reason = receipt.get('reason')
        need(type(reason) is str and re.fullmatch('[a-z_]{1,65}', reason), 'invalid_predraw_refusal')
        return None, acquired, returned, reason
    rows = receipt.get('records')
    need(receipt.get('status') == 'collected' and receipt.get('submission') == submission and
         type(rows) is list and len(rows) <= 43 + len(trace.APP_STAGES) + len(trace.SHELL_STAGES) and
         all(type(line) is str and 0 < len(line) <= 100 and line.isascii() and '\n' not in line for line in rows),
         'missing_predraw_records')
    observed = trace.snapshot(('\n'.join(rows)+'\n').encode('ascii'), submission, row['lane'])
    return observed, acquired, returned, None


def stopped_visit(lane, report, reason, receipt=None):
    result = dict(lane=lane, reason=reason, released=report['released'])
    if report['released']:
        result['released_at_utc'] = frame.time_value(report['released_at_utc']).isoformat()
    evidence = (receipt or {}).get('read_evidence')
    if evidence is not None:
        need(type(evidence) is dict and evidence.keys() == {'phase','ssh_returncode','device_returncode','refusal','framing_valid',
                                                          'device_elapsed_cs','host_elapsed_ms'} and
             evidence['phase'] in ('not_seen', *PHASES) and type(evidence['framing_valid']) is bool and
             (evidence['refusal'] is None or evidence['refusal'] in tuple(code.decode('ascii') for code in REFUSALS)) and
             all(evidence[k] is None or type(evidence[k]) is int and low <= evidence[k] <= 255
                 for k,low in (('ssh_returncode',-255), ('device_returncode',0))) and
             all(evidence[k] is None or type(evidence[k]) is int and evidence[k] >= 0
                 for k in ('device_elapsed_cs','host_elapsed_ms')), 'invalid_predraw_read_evidence')
        result['read_evidence'] = evidence
    return result


def prefix(work, bound):
    plan, baseline, _, prepared = bound
    results = []
    stopped = None
    previous_end = frame.time_value(plan['prior_return_utc'])
    previous_monotonic = None
    for row in plan['slots']:
        attempt = at(work, row)/'attempt'
        if not os.path.lexists(attempt):
            continue
        lane = row['lane']
        need(stopped is None and len(results) == row['slot'] and private_directory(attempt), 'reordered_predraw_visit')
        report = frozen.record(attempt/'operations.json')
        needs_cleanup = os.path.lexists(attempt/'private-token')
        recovery = attempt/'recovery.json'
        if os.path.lexists(recovery) and not needs_cleanup:
            restored = frozen.record(recovery)
            if (restored.get('recovery_only') is True and restored.get('released') is True and
                    restored.get('recovery_required') is False and restored.get('owner_and_token_checked') is True and
                    restored.get('label') == row['label'] and restored.get('owner') == OWNER):
                stopped = stopped_visit(lane, restored, 'returned_after_recovery')
                continue
        if needs_cleanup or not report['released']:
            reason = {'busy':'lease_busy', 'stopped':'stop_requested'}.get(report.get('acquisition'), 'unconfirmed_handback')
            stopped = stopped_visit(lane, report, reason)
            continue
        need(report.get('owner_and_token_checked') is True and report.get('recovery_required') is False and
             report.get('owner') == OWNER and all(report.get(k) == v for k,v in metadata(row).items()) and
             original_reference(attempt, prepared/f'{lane}.tgz'), 'unverified_predraw_handback')
        journal = frozen.record(attempt/'device-progress.json')
        if reason := report.get('refused'):
            need(re.fullmatch('[a-z_:]{1,120}', reason) is not None and valid_journal(journal, row['label']) and
                 journal['load_pending'] is None, 'invalid_predraw_operation_refusal')
            stopped = stopped_visit(lane, report, reason)
            continue
        capture = attempt/metric.RECEIPT
        if not os.path.lexists(capture):
            stopped = stopped_visit(lane, report, 'missing_predraw_read_receipt')
            continue
        receipt = frozen.record(capture)
        try:
            observed, acquired, returned, problem = checked_result(row, baseline, report, journal, receipt, plan['archive_bytes'][lane])
            need(acquired >= previous_end, 'overlapping_predraw_visits')
            if problem:
                stopped = stopped_visit(lane, report, problem, receipt)
                continue
            submit = receipt['submission']
            info = observed['existing_driver_observation']
            need(previous_monotonic is None or submit['synthetic_release_ns'][0] > previous_monotonic,
                 'reset_or_overlapping_predraw_clock')
            if results:
                a = results[0]['trace']['existing_driver_observation']
                need((info['rotation'],info['statusbar_stopped']) == (a['rotation'],a['statusbar_stopped']), 'different_predraw_display_path')
        except (ValueError, KeyError, TypeError, Refused, StopIteration) as error:
            reason = str(error)
            stopped = stopped_visit(lane, report, reason if re.fullmatch('[a-z_]{1,65}', reason) else 'invalid_predraw_receipt')
            continue
        results.append(dict(lane=lane, released_at_utc=returned.isoformat(), trace=observed))
        previous_end, previous_monotonic = returned, max(info['driver_wait_ns'], submit['observed_ns'])
    return dict(state='predraw_collected_and_returned' if len(results) == 2 else 'predraw_incomplete',
                visits=results, stopped=stopped, performance_samples=0, optical_completion_measured=False)


def validation(work, bound, elf, busybox):
    frozen.isolated()
    plan, _, _, prepared = bound
    need(not any(os.path.lexists(at(work,row)/'attempt') for row in plan['slots']), 'predraw_preflight_requires_fresh_visits')
    with tempfile.TemporaryDirectory(dir=work, prefix='byte-check-') as name:
        rebuilt = Path(name)
        trace.prepare(rebuilt, Path(plan['material']), elf, busybox)
        for lane in 'AB':
            path = rebuilt/'pre-draw'/f'{lane}.tgz'
            need(same(path, prepared/path.name), 'rebuilt_predraw_archive_differs')
    for row, body in zip(plan['slots'], bound[2], strict=True):
        trace.check_shells(body, busybox)
        one(work, bound, row['slot'], preflight=True)
    record = preflight_record(work, plan)
    marker = work/VALIDATED
    if os.path.lexists(marker):
        need(locked_record(marker) == record, 'changed_predraw_validation')
    else:
        frozen.save(marker, frozen.json_bytes(record))


def preflight_record(work, plan):
    prepared = Path(plan['verified'])/'pre-draw'
    archives = {row['lane']:[sealed_file(path, 180*frozen.MIB) for path in
                             (at(work,row)/'inputs.tgz', prepared/f"{row['lane']}.tgz")] for row in plan['slots']}
    return dict(plan=plan, archives=archives, byte_reproduction_passed=True, all_slots_preflight_passed=True)


def assert_validation(work, plan):
    need(locked_record(work/VALIDATED) == preflight_record(work, plan), 'predraw_preflight_required')
    proof = locked_record(work/REHEARSED)
    need(proof.get('plan') == plan and proof.get('archives') == locked_record(work/VALIDATED)['archives'] and
         proof.get('physical_access') is False and proof.get('lease_requested') is False and
         all(proof.get(name) == ['A', 'B'] for name in ('exact_install', 'loopback_read', 'firmware_read', 'closed_transactions')) and
         proof.get('host_regressions') is True, 'predraw_rehearsal_required')


def interruptible():
    resource.setrlimit(resource.RLIMIT_CORE, (0,0))

    def interrupt(*_):
        raise KeyboardInterrupt

    for signum in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, interrupt)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('seal','preflight','visit','recover','report'))
    parser.add_argument('--work', type=Path, required=True)
    parser.add_argument('--verified', type=Path)
    parser.add_argument('--returned', type=Path)
    parser.add_argument('--busybox', type=Path)
    parser.add_argument('--elf', type=Path)
    parser.add_argument('--readback', type=Path)
    parser.add_argument('--superseded', type=Path)
    parser.add_argument('--slot', type=int)
    parser.add_argument('--handoff-confirmed', action='store_true')
    args = parser.parse_args()
    work = args.work.absolute()
    os.umask(0o077)
    try:
        need(private_directory(work) and HERE == work/'src/tools/startup-observer/portrait-notification', 'wrong_predraw_worker')
        with controller_guard(work):
            if args.action == 'recover':
                need(args.handoff_confirmed and args.slot in (0, 1), 'specific_predraw_handoff_and_slot_required')
                interruptible()
                return recover(work, args.slot)
            need(args.verified is not None and args.returned is not None, 'predraw_source_work_required')
            verified, returned = args.verified.absolute(), args.returned.absolute()
            original = {key:value.absolute() if value else None
                        for key,value in (('readback', args.readback), ('superseded', args.superseded))}
            if args.action == 'seal':
                need(args.busybox is not None, 'reviewed_busybox_required')
                seal(work, verified, returned, args.busybox.absolute(), **original)
                print(json.dumps(dict(state='predraw_sealed', slots=2, device_accessed=False, lease_requested=False)))
                return 0
            if not any(original.values()):
                previous = locked_record(work/PLAN)
                original = {key:Path(previous[key]) if previous[key] else None for key in original}
            bound = read_plan(work, verified, returned, **original)
            plan = bound[0]
            if args.action == 'preflight':
                need(args.elf is not None and args.busybox is not None, 'predraw_verified_elf_and_busybox_required')
                validation(work, bound, args.elf.absolute(), args.busybox.absolute())
                return 0
            if args.action == 'report':
                print(json.dumps(prefix(work, bound)))
                return 0
            index = args.slot
            need(args.handoff_confirmed and index in (0, 1), 'specific_predraw_handoff_and_slot_required')
            assert_validation(work, plan)
            need(not os.path.lexists(work/STOP), 'predraw_stop_latched')
            need(not any(os.path.lexists(at(work,row)/'attempt') for row in plan['slots'][index:]) and
                 len(prefix(work,bound)['visits']) == index, 'not_the_next_predraw_slot')
            interruptible()
            result = one(work, bound, index)
            if result not in (0, 1):
                return result
            outcome = prefix(work, bound)
            print(json.dumps(outcome))
            return int(result != 0 or len(outcome['visits']) != index + 1)
    except BlockingIOError:
        print(json.dumps(dict(state='predraw_controller_busy')))
        return 3
    except (OSError, ValueError, TypeError, KeyError, RuntimeError, Refused, subprocess.SubprocessError,
            tarfile.TarError, EOFError, zlib.error, KeyboardInterrupt) as error:
        reason = str(error)
        if not re.fullmatch('[a-z_]{1,100}', reason):
            reason = type(error).__name__
        print(json.dumps(dict(state='predraw_halted', reason=reason)))
        return 2 if args.action in ('visit','recover') else 1


if __name__ == '__main__':
    raise SystemExit(main())
