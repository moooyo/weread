"""Prepare, or explicitly operate, one untimed A-lane collection check."""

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
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
if __name__ == '__main__':
    sys.path[:0] = [str(HERE), str(HERE.parent)]

import driver_ab as metric
import first_screen as frame
import freeze_first_screen as frozen
import run_driver_ab as driver
from load_progress import DIAGNOSTIC_INSTALL_SECONDS, DIAGNOSTIC_RECEIVE_SECONDS
from portrait_read_wire import PHASES, REFUSALS
from qualified_submit import PORTRAIT_COLLECTION_CHECK_PURPOSE as PURPOSE
from run_daily_render import LABEL, Refused
from run_stock_ab_range import LEASE_TOOL, controller_guard
from run_stock_ab_visit import MAX_HEADER, PORTRAIT_READ, execute, invocation, references
from stock_ab_freeze import same
from stock_ab_report import time_value
from stock_ab_transaction import CLAIM_PROTOCOL, valid_installation_receipt


OWNER = 'weread-portrait-collection-check'
PLAN = 'collection-check'
VALIDATED = 'offline-verified.json'
RESULT = 'collection-result.json'
SLOT = dict(lane='A', slot=0, role='collection_check', pair=0)
BUDGETS = dict(receive_deadline_s=DIAGNOSTIC_RECEIVE_SECONDS, host_install_deadline_s=DIAGNOSTIC_INSTALL_SECONDS)


def need(ok, reason):
    if not ok:
        raise Refused(reason)


def latest_original(returned, material, source_plan, baseline):
    """Use a complete, byte-audited return, never the missing read as a sample."""
    prior = driver.locked_record(returned/driver.APPROVAL)
    slots = frame.checked_schedule(prior['schedule'])
    need(prior == driver.approval(material, source_plan, slots) and
         driver.locked_record(returned/'installation-baseline.json') == baseline, 'different_returned_material')
    attempted = [slot for slot in slots if os.path.lexists(returned/slot['visit']/'attempt')]
    need(bool(attempted) and attempted == slots[:len(attempted)], 'incomplete_returned_sequence')
    released = None
    for slot in attempted:
        attempt = returned/slot['visit']/'attempt'
        need(driver.private_directory(attempt) and not any(os.path.lexists(attempt/key) for key in ('private-token','recovery.json')),
             'unclosed_prior_visit')
        report = frozen.record(attempt/'operations.json')
        journal = frozen.record(attempt/'device-progress.json')
        need(report.get('purpose') == metric.PURPOSE and report.get('owner') == driver.OWNER and
             all(type(report.get(key)) is type(slot[key]) and report[key] == slot[key] for key in SLOT.keys() | {'label'}),
             'foreign_prior_visit')
        _, acquired, handback = frame.closed_submission(report, journal, baseline)
        need(released is None or acquired >= released,'overlapping_prior_visits')
        released = handback
        audit = attempt/'original-audit-input'
        frozen.regular(audit, frozen.MIB)
        need(audit.read_bytes() == references(material/f"{slot['lane']}.tgz"), 'different_prior_audit_bytes')
    return released.isoformat(), {slot['label'] for slot in slots}


def configuration(label, width, material, source_plan, released):
    return SLOT | BUDGETS | dict(label=label, purpose=PURPOSE, owner=OWNER, claim_protocol=CLAIM_PROTOCOL,
                                 material=str(material), model=source_plan['scope']['device'], firmware=source_plan['scope']['firmware'],
                                 source_commit=source_plan['source_commit'], archive_bytes=source_plan['archive_bytes']['A'],
                                 header_bytes=width, baseline_returned_at_utc=released,
                                 startup_timing_eligible=False, optical_completion_measured=False)


def rendered(material, source_plan, label):
    slot = source_plan['schedule'][0]
    body = driver.request_program(material/slot['visit']/'device.sh', SLOT | {'label':label}, slot['label'], source_plan['header_bytes'][0])
    width = len(invocation(body, PORTRAIT_READ, label)[1])
    need(body.count(label.encode('ascii')) == 3 and width <= MAX_HEADER, 'unbound_collection_program')
    return body, width


def seal(work, material, returned, busybox, *, excluded=()):
    frozen.isolated()
    source_plan, originals, baseline = driver.checked_material(work, material)
    released, previous = latest_original(returned, material, source_plan, baseline)
    seen = previous | {slot['label'] for slot in originals} | set(excluded)
    label = secrets.token_hex(8)
    while label in seen:
        label = secrets.token_hex(8)
    body, width = rendered(material, source_plan, label)
    for shell in (['sh'], [str(busybox), 'sh']):
        subprocess.run([*shell, '-n'], input=body, check=True, timeout=10)
    plan = work/PLAN
    plan.mkdir(mode=0o700)
    archive = plan/'inputs.tgz'
    with (material/'A.tgz').open('rb') as src, archive.open('xb') as out:
        shutil.copyfileobj(src, out, frozen.MIB)
    archive.chmod(0o400)
    need(same(archive, material/'A.tgz'), 'different_collection_archive')
    frozen.save(plan/'installation-baseline.json', frozen.json_bytes(baseline))
    frozen.save(plan/'device.sh', body)
    frozen.save(plan/'plan.json', frozen.json_bytes(configuration(label, width, material, source_plan, released)))


def read_plan(work, material):
    plan = work/PLAN
    need(driver.private_directory(plan), 'unsafe_collection_plan')
    meta = driver.locked_record(plan/'plan.json')
    baseline = driver.locked_record(plan/'installation-baseline.json')
    source_plan, originals, expected = driver.checked_material(work, material)
    label = meta.get('label')
    need(type(label) is str and LABEL.fullmatch(label) and label not in {slot['label'] for slot in originals} and
         valid_installation_receipt(baseline, 'original') and baseline == expected, 'invalid_collection_plan')
    body, width = rendered(material, source_plan, label)
    released = time_value(meta['baseline_returned_at_utc']).isoformat()
    need(meta == configuration(label, width, material, source_plan, released), 'changed_collection_plan')
    script = plan/'device.sh'
    need(frozen.regular(script, MAX_HEADER) == len(body) and stat.S_IMODE(script.stat().st_mode) == 0o400 and
         script.stat().st_nlink == 1 and script.read_bytes() == body, 'changed_collection_program')
    return meta, baseline, body


def one(work, material, *, preflight=False, recovery=False):
    plan = work/PLAN
    meta, baseline, body = read_plan(work, material)
    if not recovery:
        archive = plan/'inputs.tgz'
        need(frozen.regular(archive,180*frozen.MIB) == meta['archive_bytes'] and stat.S_IMODE(archive.stat().st_mode) == 0o400 and
             archive.stat().st_nlink == 1 and same(archive, material/'A.tgz'), 'changed_collection_archive')
    args = SimpleNamespace(work=work, plan=plan, owner=OWNER, lease_tool=Path(LEASE_TOOL), preflight=preflight,
                           recover=plan/'attempt' if recovery else None, expected_installation=baseline)

    def verify(found_work, found_plan, *, recovery):
        need((found_work,found_plan)==(work,plan),'foreign_collection_visit')
        return meta,body

    return execute(args, diagnostic_verifier=verify,
                   collect_diagnostic=lambda transport, submission:metric.collect(transport, submission, 'A'))


def result(work, material):
    """Prove this collection, not a startup sample, after independent handback."""
    meta, baseline, _ = read_plan(work,material)
    attempt = work/PLAN/'attempt'
    need(driver.private_directory(attempt) and not any(os.path.lexists(attempt/k) for k in ('private-token','recovery.json')),
         'unconfirmed_collection_handback')
    report, journal, snapshot = (frozen.record(attempt/k) for k in ('operations.json','device-progress.json',metric.RECEIPT))
    submission, _, returned = frame.closed_submission(report,journal,baseline)
    original_audit = attempt/'original-audit-input'
    frozen.regular(original_audit, frozen.MIB)
    need(original_audit.read_bytes() == references(material/'A.tgz'), 'different_collection_audit_bytes')
    for key in SLOT.keys() | {'label','purpose','owner','claim_protocol','receive_deadline_s','host_install_deadline_s'}:
        need(type(report.get(key)) is type(meta[key]) and report[key] == meta[key], 'foreign_collection_receipt')
    need(report.get('primary') == 'not_timed' and report.get('measurement_build') == 'temporary_diagnostic_build' and
         report.get('fixture') == 'disposable_public' and report.get('protocol') == 'isolated_stock_launch' and 'qualified' not in report and
         snapshot.get('label') == meta['label'] and snapshot.get('purpose') == PURPOSE and snapshot.get('released') is True and
         snapshot.get('startup_timing_eligible') is False, 'unbound_collection_receipt')
    out = SLOT | dict(purpose=PURPOSE, released=True, released_at_utc=returned.isoformat(),
                      formal_pairs=0, startup_timing_eligible=False, optical_completion_measured=False)
    if snapshot.get('status') == 'unavailable':
        reason = snapshot.get('reason')
        need(type(reason) is str and re.fullmatch(r'[a-z_]{1,65}',reason), 'invalid_collection_reason')
        failure = out | {'result':'returned_without_collection', 'reason':reason}
        if 'read_evidence' in snapshot:
            evidence = snapshot['read_evidence']
            need(type(evidence) is dict and evidence.keys() == {'phase','ssh_returncode','device_returncode','refusal','framing_valid',
                                                               'device_elapsed_cs','host_elapsed_ms'} and
                 evidence['phase'] in ('not_seen', *PHASES) and type(evidence['framing_valid']) is bool and
                 (evidence['refusal'] is None or type(evidence['refusal']) is str and evidence['refusal'] in
                  {code.decode('ascii') for code in REFUSALS}) and
                 all(evidence[k] is None or type(evidence[k]) is int and low <= evidence[k] <= 255
                     for k,low in (('ssh_returncode',-255),('device_returncode',0))) and
                 all(evidence[k] is None or type(evidence[k]) is int and evidence[k] >= 0
                     for k in ('device_elapsed_cs','host_elapsed_ms')), 'invalid_collection_read_evidence')
            failure['read_evidence'] = evidence
        return failure
    rows = snapshot.get('records')
    need(snapshot.get('status') == 'collected' and snapshot.get('submission') == submission and
         type(rows) is list and 9 < len(rows) <= 43 and all(type(row) is str and 0 < len(row) <= 100 and
         row.isascii() and '\n' not in row for row in rows), 'incomplete_collection_snapshot')
    observed = metric.snapshot(('\n'.join(rows)+'\n').encode('ascii'), submission, 'A')
    need(observed == snapshot.get('observed'), 'different_collection_observation')
    return out | {'result':'collected_and_returned', 'endpoints_present':list(metric.ENDPOINTS)}


def assert_validation(work, meta):
    path = work/VALIDATED
    need(os.path.lexists(path), 'collection_check_offline_validation_required')
    evidence = driver.locked_record(path)
    need(evidence.get('plan') == meta and evidence.get('qualified') is True and
         evidence.get('physical_access') is False and evidence.get('lease_requested') is False and
         evidence.get('stage_install_replay') is True and evidence.get('read_replay') is True and
         evidence.get('transaction_controls') is True and evidence.get('firmware_read_replay') is True,
         'collection_check_offline_validation_required')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action',choices=('seal','preflight','visit','recover','report'))
    parser.add_argument('--work',type=Path,required=True)
    parser.add_argument('--material',type=Path,required=True)
    parser.add_argument('--returned-work',type=Path)
    parser.add_argument('--busybox',type=Path)
    parser.add_argument('--handoff-confirmed',action='store_true')
    args = parser.parse_args()
    work,material = args.work.absolute(),args.material.absolute()
    os.umask(0o077)
    try:
        need(driver.private_directory(work) and HERE == work/'src/tools/startup-observer/portrait-notification', 'wrong_collection_worker')
        with controller_guard(work):
            plan = work/PLAN
            if args.action == 'seal':
                need(args.returned_work is not None and args.busybox is not None, 'returned_worker_and_busybox_required')
                seal(work,material,args.returned_work.absolute(),args.busybox.absolute())
                print(json.dumps(dict(result='sealed_collection_check',visits=1,physical_access=False,lease_requested=False)))
                return 0
            if args.action == 'preflight':
                frozen.isolated()
                need(not os.path.lexists(plan/'attempt'), 'collection_already_attempted')
                return one(work,material,preflight=True)
            if args.action == 'report':
                print(json.dumps(result(work,material)))
                return 0
            need(args.handoff_confirmed, 'explicit_collection_handoff_required')
            if args.action == 'visit':
                meta, _, _ = read_plan(work,material)
                need(not os.path.lexists(plan/'attempt'), 'collection_already_attempted')
                assert_validation(work,meta)
            resource.setrlimit(resource.RLIMIT_CORE,(0,0))

            def interrupt(*_):
                raise KeyboardInterrupt
            for signum in (signal.SIGHUP,signal.SIGINT,signal.SIGTERM):
                signal.signal(signum,interrupt)
            status = one(work,material,recovery=args.action=='recover')
            if status or args.action=='recover':
                return status
            outcome = result(work,material)
            frozen.save(plan/'attempt'/RESULT,frozen.json_bytes(outcome))
            print(json.dumps(outcome))
            return int(outcome['result'] != 'collected_and_returned')
    except BlockingIOError:
        print(json.dumps(dict(result='collection_controller_busy')))
        return 3
    except (OSError,ValueError,TypeError,KeyError,RuntimeError,Refused,subprocess.SubprocessError,KeyboardInterrupt) as error:
        reason = str(error) if isinstance(error,Refused) and re.fullmatch('[a-z_:]{1,120}',str(error)) else type(error).__name__
        print(json.dumps(dict(result='collection_halted',reason=reason)))
        return 2 if args.action in ('visit','recover') else 1


if __name__ == '__main__':
    raise SystemExit(main())
