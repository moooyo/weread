"""Seal and operate a fixed, driver-only portrait notification A/B batch."""

import argparse
import json
import os
from pathlib import Path
import re
import resource
import secrets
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
import freeze_first_screen as offline
from prepare import replace
from run_daily_render import Refused
from run_stock_ab_range import LEASE_TOOL, controller_guard
from run_stock_ab_visit import execute, invocation
from stock_ab_freeze import same
from stock_ab_transaction import valid_installation_receipt


OWNER = 'weread-portrait-driver-ab'
APPROVAL = 'driver-preflight.json'
VALIDATED = 'driver-validated.json'
STOP = 'stop-before-next-slot'
LIVE_NOTE = '# Driver-only A/B; use only the shared stock visit operator.\n'
DEADLINE = "exec timeout -s KILL 240 /bin/sh -c '"


def need(ok, reason):
    if not ok:
        raise Refused(reason)


def private_directory(path):
    info = path.lstat()
    return path.resolve(strict=True) == path and stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700


def locked_record(path):
    info = path.lstat()
    need(stat.S_IMODE(info.st_mode) == 0o400 and info.st_nlink == 1, 'unsealed_driver_plan')
    return offline.record(path)


def request_program(path, slot, source_label, expected_width):
    offline.regular(path,frame.stock.MAX_HEADER)
    code = path.read_bytes()
    start = ('#!/bin/sh\n'+offline.FENCE).encode('ascii')
    original, fresh = source_label.encode('ascii'), slot['label'].encode('ascii')
    need(code.startswith(start) and code.count(offline.FENCE.encode('ascii')) == 1 and
         code.count(DEADLINE.encode('ascii')) == 1 and code.count(original) == 3 and fresh not in code and
         len(invocation(code,'install',source_label)[1]) == expected_width, 'unmatched_offline_device_program')
    body = metric.device_program(code.replace(original,fresh))
    return replace(body.decode('ascii'),offline.FENCE,LIVE_NOTE).encode('ascii')


def checked_material(work, material):
    """Use the already verified archives and offline headers, not an earlier live runner."""
    need(work != material and private_directory(work) and private_directory(material), 'unsafe_driver_worker')
    plan = locked_record(material/'preflight.json')
    need(plan['purpose'] == frame.PURPOSE and plan['scope'] == offline.SCOPE and
         plan['offline_only'] is True and plan['physical_dispatch_available'] is False and
         plan['optical_capture_qualified'] is False and plan['matched_materials'] is True and
         plan['performance_samples'] == 0 and plan['busybox_syntax_checked'] is True and
         (plan['install_receive_s'],plan['install_ssh_s']) == (240,330), 'not_the_verified_offline_material')
    slots = frame.checked_schedule(plan['schedule'])
    need(len(plan['header_bytes']) == len(slots) and all(type(n) is int for n in plan['header_bytes']), 'unbound_driver_headers')
    baseline = locked_record(material/'installation-baseline.json')
    need(valid_installation_receipt(baseline,'original'), 'invalid_driver_original')
    for lane in 'AB':
        need(offline.regular(material/f'{lane}.tgz',180*offline.MIB) == plan['archive_bytes'][lane], 'invalid_driver_archive')
    for slot in slots:
        need(not os.path.lexists(material/slot['visit']/'attempt'), 'offline_material_already_attempted')
    return plan, slots, baseline


def fresh_schedule(source_slots):
    seen = {slot['label'] for slot in source_slots}
    labels = []
    while len(labels) < len(source_slots):
        label = secrets.token_hex(8)
        if label not in seen:
            labels.append(label)
            seen.add(label)
    return frame.schedule(labels)


def approval(material, plan, slots):
    return dict(purpose=metric.PURPOSE, material=str(material), model=plan['scope']['device'], firmware=plan['scope']['firmware'],
                source_commit=plan['source_commit'], schedule=slots, archive_bytes=plan['archive_bytes'],
                receive_deadline_s=240, host_install_deadline_s=330, owner=OWNER, optical_completion_measured=False)


def seal(work, material, busybox):
    offline.isolated()
    plan, originals, baseline = checked_material(work,material)
    slots = fresh_schedule(originals)
    (work/'visits').mkdir(mode=0o700)
    offline.save(work/'installation-baseline.json',offline.json_bytes(baseline))
    for lane in 'AB':
        copy = work/f'{lane}.tgz'
        with (material/f'{lane}.tgz').open('rb') as src, copy.open('xb') as dst:
            while block := src.read(1024**2):
                dst.write(block)
        copy.chmod(0o400)
        need(same(copy,material/f'{lane}.tgz'),'changed_driver_archive_copy')
    for slot in slots:
        directory = work/slot['visit']
        directory.mkdir(mode=0o700)
        index = slot['slot']
        body = request_program(material/slot['visit']/'device.sh',slot,originals[index]['label'],plan['header_bytes'][index])
        invocation(body,'install',slot['label'])
        for shell in (['sh'],[str(busybox),'sh']):
            subprocess.run([*shell,'-n'],input=body,check=True,timeout=10)
        offline.save(directory/'device.sh',body)
        os.link(work/f"{slot['lane']}.tgz",directory/'inputs.tgz')
    receipt = approval(material,plan,slots)
    offline.save(work/APPROVAL,offline.json_bytes(receipt))
    emit(state='sealed_driver_only', slots=len(slots), device_accessed=False, lease_requested=False)


def pinned(work, material):
    plan, originals, baseline = checked_material(work,material)
    record = locked_record(work/APPROVAL)
    slots = frame.checked_schedule(record['schedule'])
    need(not {slot['label'] for slot in slots} & {slot['label'] for slot in originals} and
         record == approval(material,plan,slots) and locked_record(work/'installation-baseline.json') == baseline and
         private_directory(work/'visits'), 'changed_driver_preflight')
    return plan, slots, baseline


def leaf(work, material, plan, slot, *, recovery=False):
    directory = work/slot['visit']
    need(private_directory(directory),'unsafe_driver_visit')
    script = directory/'device.sh'
    offline.regular(script,frame.stock.MAX_HEADER)
    need(stat.S_IMODE(script.stat().st_mode) == 0o400 and script.stat().st_nlink == 1, 'unsealed_driver_program')
    body = script.read_bytes()
    index = slot['slot']
    need(body == request_program(material/slot['visit']/'device.sh',slot,plan['schedule'][index]['label'],
                                 plan['header_bytes'][index]), 'changed_sealed_driver_program')
    if not recovery:
        archive = directory/'inputs.tgz'
        need(offline.regular(archive,180*offline.MIB) == plan['archive_bytes'][slot['lane']] and
             archive.samefile(work/f"{slot['lane']}.tgz") and stat.S_IMODE(archive.stat().st_mode) == 0o400,
             'changed_sealed_driver_archive')
    keys = ('label','lane','slot','pair','role')
    meta = {key:slot[key] for key in keys} | dict(purpose=metric.PURPOSE, claim_protocol=offline.SCOPE['claim_protocol'],
                                                  receive_deadline_s=240, host_install_deadline_s=330)
    return meta, body


def one(work, material, plan, slot, baseline, *, preflight=False, recovery=False):
    directory = work/slot['visit']
    args = SimpleNamespace(work=work, plan=directory, owner=OWNER, lease_tool=Path(LEASE_TOOL), preflight=preflight,
                           recover=directory/'attempt' if recovery else None, expected_installation=baseline)
    def verify(found_work, found_plan, *, recovery):
        need((found_work,found_plan)==(work,directory),'foreign_driver_visit')
        return leaf(work,material,plan,slot,recovery=recovery)
    return execute(args, diagnostic_verifier=verify,
                   collect_diagnostic=lambda transport, submission:metric.collect(transport,submission,slot['lane']))


def returned_prefix(work, slots, baseline, *, summarize=False):
    output = []
    refusal = None
    previous_return = previous_wait = None
    gap = False
    for slot in slots:
        attempt = work/slot['visit']/'attempt'
        if not os.path.lexists(attempt):
            gap = True
            continue
        need(not gap and private_directory(attempt) and not any(os.path.lexists(attempt/key) for key in ('private-token','recovery.json')),
             'unclosed_or_reordered_driver_visit')
        report = offline.record(attempt/'operations.json')
        journal = offline.record(attempt/'device-progress.json')
        receipt = offline.record(attempt/metric.RECEIPT)
        if summarize and receipt.get('status') == 'unavailable':
            submission, acquired, _ = frame.closed_submission(report,journal,baseline)
            need((previous_return is None or acquired >= previous_return) and
                 (previous_wait is None or submission['synthetic_release_ns'][0] > previous_wait) and
                 all(report.get(key) == slot[key] for key in ('slot','pair','role','lane')) and
                 report.get('label') == receipt.get('label') == slot['label'] and report.get('owner') == OWNER and
                 receipt.get('purpose') == report.get('purpose') == metric.PURPOSE and receipt.get('released') is True,
                 'foreign_driver_refusal')
            reason = receipt.get('reason')
            need(type(reason) is str and re.fullmatch('[a-z_]{1,65}',reason), 'invalid_driver_refusal_reason')
            refusal = dict(slot=slot['slot'],lane=slot['lane'],reason=reason,released=True)
            gap = True
            continue
        result, acquired, returned = metric.checked_record(slot,OWNER,baseline,report,journal,receipt)
        need(previous_return is None or acquired >= previous_return, 'overlapping_driver_visits')
        need(previous_wait is None or result['synthetic_release_ns'][0] > previous_wait, 'reset_or_overlapping_driver_clock')
        previous_return, previous_wait = returned, result['driver_wait_ns']
        output.append(result)
    report = metric.report_pairs(slots,output)
    if summarize:
        return report | {'stopped':refusal}
    return output


def emit(**data):
    print(json.dumps(data,allow_nan=False),flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action',choices=('seal','preflight','visit','recover','report'))
    parser.add_argument('--work',type=Path,required=True)
    parser.add_argument('--material',type=Path,required=True)
    parser.add_argument('--busybox',type=Path)
    parser.add_argument('--slot',type=int)
    parser.add_argument('--handoff-confirmed',action='store_true')
    args = parser.parse_args()
    work,material = args.work.absolute(),args.material.absolute()
    os.umask(0o077)
    try:
        need(private_directory(work) and HERE == work/'src/tools/startup-observer/portrait-notification', 'wrong_driver_worker')
        with controller_guard(work):
            if args.action == 'seal':
                need(args.busybox is not None, 'reviewed_busybox_required')
                return seal(work,material,args.busybox)
            plan, slots, baseline = pinned(work,material)
            if args.action == 'preflight':
                offline.isolated()
                for lane in 'AB':
                    need(same(work/f'{lane}.tgz',material/f'{lane}.tgz'), 'changed_driver_bundle')
                for slot in slots:
                    need(not os.path.lexists(work/slot['visit']/'attempt'), 'driver_preflight_requires_fresh_roster')
                    one(work,material,plan,slot,baseline,preflight=True)
                validated = approval(material,plan,slots) | {'all_slots_preflight_passed':True}
                marker = work/VALIDATED
                if os.path.lexists(marker):
                    need(locked_record(marker) == validated, 'changed_driver_validation')
                else:
                    offline.save(marker,offline.json_bytes(validated))
                emit(state='driver_preflight_passed',slots=len(slots),device_accessed=False,lease_requested=False)
                return 0
            if args.action == 'report':
                emit(**returned_prefix(work,slots,baseline,summarize=True))
                return 0
            need(args.handoff_confirmed and type(args.slot) is int and 0 <= args.slot < len(slots), 'specific_handoff_and_slot_required')
            chosen = slots[args.slot]
            recovery = args.action == 'recover'
            if not recovery:
                marker = work/VALIDATED
                validated = approval(material,plan,slots) | {'all_slots_preflight_passed':True}
                need(os.path.lexists(marker) and locked_record(marker) == validated, 'driver_preflight_required')
                need(not os.path.lexists(work/STOP), 'driver_stop_latched')
                need(len(returned_prefix(work,slots,baseline)) == args.slot, 'not_the_next_driver_slot')
                need(same(work/f"{chosen['lane']}.tgz",material/f"{chosen['lane']}.tgz"),'different_driver_archive_bytes')
            resource.setrlimit(resource.RLIMIT_CORE,(0,0))
            # SIGHUP/SIGINT are handled by the same transaction interruption
            # path as SIGTERM. The shared operation is never held by this
            # controller between slots.
            def interrupt(*_):
                raise KeyboardInterrupt
            for signum in (signal.SIGHUP,signal.SIGINT,signal.SIGTERM):
                signal.signal(signum,interrupt)
            result = one(work,material,plan,chosen,baseline,recovery=recovery)
            if result == 0 and not recovery:
                receipt = offline.record(work/chosen['visit']/'attempt'/metric.RECEIPT)
                if receipt.get('status') != 'collected':
                    reason = receipt.get('reason')
                    if type(reason) is not str or not re.fullmatch('[a-z_]{1,65}',reason):
                        reason = 'driver_snapshot_unavailable'
                    emit(state='returned_without_driver_sample',slot=args.slot,role=chosen['role'],lane=chosen['lane'],reason=reason)
                    return 1
                measured = returned_prefix(work,slots,baseline)
                need(len(measured) == args.slot+1,'driver_slot_has_no_admitted_sample')
                emit(state='qualified_and_returned',slot=args.slot,role=chosen['role'],lane=chosen['lane'],
                     sample=measured[-1],optical_completion_measured=False)
            return result
    except BlockingIOError:
        emit(state='driver_controller_busy')
        return 3
    except (OSError,ValueError,TypeError,KeyError,RuntimeError,Refused,subprocess.SubprocessError,KeyboardInterrupt) as error:
        reason = str(error) if isinstance(error,Refused) and re.fullmatch('[a-z_:]{1,120}',str(error)) else type(error).__name__
        emit(state='driver_halted',reason=reason)
        return 2 if args.action in ('visit','recover') else 1


if __name__ == '__main__':
    raise SystemExit(main())
