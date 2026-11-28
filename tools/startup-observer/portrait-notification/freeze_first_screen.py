"""Seal or verify a network-isolated, non-runnable first-screen A/B engineering batch."""

import argparse
import gzip
import io
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile

if __name__ == '__main__':
    directory = Path(__file__).resolve().parent
    sys.path[:0] = [str(directory), str(directory.parent)]

from first_screen import PURPOSE, checked_schedule, closed_submission, device_program, matched_launchers, require, schedule
from load_progress import DIAGNOSTIC_INSTALL_SECONDS, DIAGNOSTIC_RECEIVE_SECONDS
from prepare import replace, source
from prepare_daily_render import check_arm_elf
from qualified_submit import PORTRAIT_DIAGNOSTIC_PURPOSE
from run_stock_ab_visit import invocation, references
from run_daily_render import LABEL
from stock_ab_device import manifest
from stock_ab_freeze import same, seed, write_bundle
from stock_ab_report import private_record
from stock_ab_transaction import CLAIM_PROTOCOL


MIB = 1024**2
REVISION = re.compile(r'[0-9a-f]{40}')
REFERENCE = frozenset(('weread-frame-guard-reference', 'weread-native-query-reference'))
LAUNCHER = 'arm/launch.sh'
APP = 'arm/app/weread'
HELPER = 'arm/app/weread-native-query'
FENCE = "# Offline preflight only: no route to a physical operation.\nexit 64\n"
SCOPE = dict(device='Kindle Scribe 2022', firmware='5.19.5', clock='CLOCK_MONOTONIC',
             entry='ordinary_stock_weread_tile', fixture='public_normal_15', selector_strategy='single-file-bind-v1',
             claim_protocol=CLAIM_PROTOCOL)


def isolated():
    paths = {row.split(':', 1)[0].strip() for row in Path('/proc/net/dev').read_text('ascii').splitlines()[2:]}
    require(sys.platform == 'linux' and paths == {'lo'}, 'use_a_network_isolated_linux_worker')


def regular(path, cap):
    info = path.lstat()
    require(path.resolve(strict=True) == path and stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
            and not info.st_mode & 0o022 and 0 < info.st_size <= cap, 'unsafe_frozen_file:' + path.name)
    return info.st_size


def record(path):
    regular(path, 128 * 1024)
    return private_record(path)


def save(path, data):
    with path.open('xb') as output:
        output.write(data)
    path.chmod(0o400)


def json_bytes(value):
    return (json.dumps(value, indent=2, allow_nan=False) + '\n').encode('ascii')


def compared_return(plan):
    meta = record(plan/'plan.json')
    attempt = plan/'attempt'
    operations, journal = (record(attempt/name) for name in ('operations.json', 'device-progress.json'))
    original = record(plan/'installation-baseline.json')
    closed_submission(operations, journal, original)
    require(meta.get('purpose') == operations.get('purpose') == PORTRAIT_DIAGNOSTIC_PURPOSE
            and meta.get('label') == operations['label'] and operations['primary'] == 'not_timed'
            and not any(os.path.lexists(attempt/name) for name in ('private-token','recovery.json')),
            'unbound_returned_diagnostic')
    audit = attempt/'original-audit-input'
    regular(audit, MIB)
    regular(plan/'inputs.tgz', 180 * MIB)
    require(audit.read_bytes() == references(plan/'inputs.tgz'), 'returned_original_byte_audit_mismatch')
    return original, audit.read_bytes(), operations['released_at_utc'], operations['label']


def normalized(text, configuration):
    """Normalize only the known label, archive length, manifest and arm tag."""
    lane = configuration['lane']
    label = configuration['label']
    size = str(configuration['archive_bytes'])
    launcher = configuration['members'][LAUNCHER]
    require(LABEL.fullmatch(label) and lane in ('A','B') and text.count(label) == text.count(size) == 3
            and re.fullmatch(r'[1-9][0-9]{0,8}', size), 'unknown_material_template')
    text = text.replace(label, '@LABEL@').replace(size, '@ARCHIVE_BYTES@')
    for tag in ('fixed arm-name ', 'record_once arm-name ', 'matches "$stage/arm-name" '):
        text = replace(text, tag+lane+' &&', tag+'@LANE@ &&')
    return replace(text, f'{LAUNCHER} {launcher} -rwxr-xr-x', f'{LAUNCHER} @LAUNCHER_SIZE@ -rwxr-xr-x')


def arm_template(retained, seed_sizes):
    root = retained/'native-portrait-notify-comparison'
    plans = [root/'visits'/visit for visit in ('00-A','01-B')]
    tables, sources = {}, []
    for lane, visit in zip('AB', plans, strict=True):
        row = record(visit/'plan.json')
        cfg = row['configuration']
        require(all(row.get(k) == v for k,v in SCOPE.items()) and row['lane'] == cfg['lane'] == lane and
                row['label'] == cfg['label'] and cfg['seed_members'] == seed_sizes and
                cfg['claim_protocol'] == CLAIM_PROTOCOL and cfg['selector_strategy'] == SCOPE['selector_strategy'],
                'unmatched_arm_configuration')
        require(REFERENCE <= cfg['members'].keys(), 'missing_original_helper_references')
        core = {k:v for k,v in cfg['members'].items() if k not in REFERENCE}
        outer = sorted(manifest(core).splitlines() + [f'{k} {cfg["members"][k]} -rw-r--r--' for k in REFERENCE])
        for name in REFERENCE:
            require(type(cfg['members'][name]) is int and 0 < cfg['members'][name] <= MIB, 'invalid_original_helper_size')
        regular(visit/'device.sh', 96 * 1024)
        text = source(visit/'device.sh')
        require("cat <<'WEREAD_OUTER'\n" + '\n'.join(outer) + '\nWEREAD_OUTER' in text and
                "cat <<'WEREAD_SEED'\n" + manifest(seed_sizes, seed=True) + '\nWEREAD_SEED' in text,
                'template_manifest_mismatch')
        sources.append(normalized(text, cfg))
        require(regular(root/f'{lane}.tgz', 180*MIB) == cfg['archive_bytes'], 'retained_archive_size_mismatch')
        tables[lane] = cfg
    require(sources[0] == sources[1], 'different_normalized_device_templates')
    return tables, sources[0]


def read_item(stream, name, size):
    block = stream.read(tarfile.BLOCKSIZE)
    require(len(block) == tarfile.BLOCKSIZE and block[257:265] == b'ustar\x0000', 'invalid_trial_ustar_header')
    item = tarfile.TarInfo.frombuf(block, 'ascii', 'strict')
    mode = 0o644 if name in REFERENCE or name in ('document-reference','launch-reference','arm-seed.tar.gz') or name.startswith('tile/models/') else 0o755
    require((item.name, item.size, item.mode, item.type, item.uid, item.gid, item.linkname, item.mtime) ==
            (name, size, mode, tarfile.REGTYPE, 0, 0, '', 0), 'invalid_trial_member:' + name)
    return block


def exact(stream, expected):
    require(stream.read(len(expected)) == expected, 'different_trial_member_bytes')


def compare_archives(paths, tables, launchers, shared_app, helper, packed_seed, audit):
    """Compare all payload bytes without extracting members into the worker."""
    a, b = (tables[lane]['members'] for lane in 'AB')
    require(a.keys() == b.keys() and all(a[name] == b[name] for name in a if name != LAUNCHER), 'different_arm_archive_layout')
    require(len(audit) == a['document-reference'] + a['launch-reference'], 'wrong_original_reference_length')
    fixed = {'document-reference':audit[:a['document-reference']], 'launch-reference':audit[a['document-reference']:],
             'arm-seed.tar.gz':packed_seed, HELPER:helper}
    require(all(a[name] == len(data) for name, data in fixed.items()) and
            a[APP] == regular(shared_app,110*MIB), 'incorrect_frozen_member_size')
    frame_guard = 'arm/app/weread-frame-guard'
    require(a[frame_guard] == a['weread-frame-guard-reference'] <= MIB, 'incorrect_frame_guard_reference_size')
    guard = None
    with gzip.open(paths['A'],'rb') as left, gzip.open(paths['B'],'rb') as right, shared_app.open('rb') as app:
        for name in sorted(a):
            left_header, right_header = read_item(left, name, a[name]), read_item(right, name, b[name])
            if name == LAUNCHER:
                for stream, lane, size in ((left,'A',a[name]), (right,'B',b[name])):
                    require(len(launchers[lane]) == size, 'different_frozen_launcher_size')
                    exact(stream, launchers[lane])
            else:
                require(left_header == right_header, 'different_trial_member_metadata:' + name)
                remaining = a[name]
                offset = 0
                while remaining:
                    count = min(MIB, remaining)
                    chunk = left.read(count)
                    require(len(chunk) == count, 'truncated_trial_archive')
                    exact(right, chunk)
                    if name in fixed:
                        require(chunk == fixed[name][offset:offset+count], 'unbound_trial_member:' + name)
                    elif name == APP:
                        if not offset:
                            check_arm_elf(chunk)
                        exact(app, chunk)
                    elif name == frame_guard:
                        check_arm_elf(chunk)
                        guard = chunk
                    elif name == 'weread-frame-guard-reference':
                        require(chunk == guard, 'changed_trial_frame_guard')
                    remaining -= count
                    offset += count
            exact(left, bytes(-a[name] % 512)); exact(right, bytes(-b[name] % 512))
        for stream in (left,right):
            exact(stream, bytes(1024))
            padding = stream.read(tarfile.RECORDSIZE+1)
            require(len(padding) <= tarfile.RECORDSIZE and len(padding) % 512 == 0 and not any(padding),
                    'trailing_trial_archive_data')
        require(not app.read(1), 'different_shared_application_length')
    return len(a)


def program(template, tables, slot, receiver):
    cfg = tables[slot['lane']]
    text = template.replace('@LABEL@', slot['label']).replace('@LANE@', slot['lane']).replace(
        '@ARCHIVE_BYTES@', str(cfg['archive_bytes'])).replace('@LAUNCHER_SIZE@', str(cfg['members'][LAUNCHER]))
    # The retained template is reviewed material only. This command never
    # emits a runnable physical visit, even with a valid new label and owner.
    shebang = '#!/bin/sh\n'
    require(text.startswith(shebang) and not re.search(r'@[A-Z_]+@', text), 'unresolved_first_screen_template')
    body = device_program((shebang + FENCE + text[len(shebang):]).encode('ascii'), receiver)
    _, header = invocation(body, 'install', slot['label'])
    return body, len(header)


def preflight(args):
    isolated()
    work = args.work.absolute()
    require(work.resolve(strict=True) == work and work.is_dir() and work.stat().st_uid == os.geteuid()
            and stat.S_IMODE(work.stat().st_mode) == 0o700, 'use_a_fresh_private_work_directory')
    root = work/'first-screen-ab'
    retained, returned = args.retained.absolute(), args.returned.absolute()
    original, audit, returned_at, past_label = compared_return(returned)
    build = record(retained/'bin/build.json')
    require(type(build.get('base')) is str and REVISION.fullmatch(build['base']) and
            build['provenance'] == 'one-shared-portrait-witness' and build['features'].split(',') ==
            ['kindle','bundled-font-preflight','startup-orientation-reuse','trial-library-frame'], 'unbound_shared_trial_build')
    shared_app = retained/'bin/weread'
    require(regular(shared_app,110*MIB) == build['elf']['bytes'], 'different_shared_trial_build_size')
    helper_path = retained/'code/weread-native-query'
    regular(helper_path,MIB)
    helper = helper_path.read_bytes()
    check_arm_elf(helper)
    origin = {lane:retained/'native-portrait-notify-comparison'/f'{lane}.tgz' for lane in 'AB'}
    for visit in ('00-A','01-B'):
        require(record(next(iter(origin.values())).parent/'visits'/visit/'plan.json')['source_commit'] == build['base'],
                'different_trial_source_revision')
    launchers = {lane:source(retained/'launchers'/f'{lane}.sh') for lane in 'AB'}
    matched_launchers(launchers['A'], launchers['B'])
    regular(retained/'inputs/public-seed.tgz',16*MIB)
    fixture = seed(retained)
    packed = io.BytesIO(); write_bundle(packed,fixture,inner=True)
    tables, template = arm_template(retained, {name:len(data) for name,data in fixture.items()})
    receiver_path = args.receiver.absolute()
    regular(receiver_path,64*1024)
    receiver = receiver_path.read_bytes()
    count = compare_archives(origin,tables,{lane:body.encode('ascii') for lane,body in launchers.items()},
                             shared_app,helper,packed.getvalue(),audit)
    excluded = {past_label, *(slot['label'] for slot in
                              record(origin['A'].parent/'batch.json')['schedule'])}
    if args.action == 'seal':
        labels = []
        while len(labels) < 10:
            label = secrets.token_hex(8)
            if label not in excluded:
                labels.append(label); excluded.add(label)
        excluded.difference_update(labels)
        slots = schedule(labels)
        root.mkdir(mode=0o700)
        (root/'visits').mkdir(mode=0o700)
    else:
        slots = checked_schedule(record(root/'preflight.json')['schedule'])
    require(not any(slot['label'] in excluded for slot in slots), 'reused_first_screen_label')
    for lane in 'AB':
        frozen = root/f'{lane}.tgz'
        if args.action == 'seal':
            with origin[lane].open('rb') as src, frozen.open('xb') as dest:
                shutil.copyfileobj(src,dest,MIB)
            frozen.chmod(0o400)
        regular(frozen,180*MIB)
        require(same(origin[lane],frozen), 'changed_frozen_arm_archive')
    outputs = {'installation-baseline.json':json_bytes(original), 'receive-progress-arm':receiver}
    lengths = []
    for slot in slots:
        directory = root/slot['visit']
        require(not os.path.lexists(directory/'attempt'), 'unexpected_first_screen_attempt')
        if args.action == 'seal':
            directory.mkdir(mode=0o700)
        code, size = program(template,tables,slot,receiver)
        subprocess.run(['sh','-n'], input=code, check=True, timeout=10)
        if args.busybox:
            subprocess.run([args.busybox,'sh','-n'], input=code, check=True, timeout=10)
        outputs[f"{slot['visit']}/device.sh"] = code
        lengths.append(size)
    proof = dict(purpose=PURPOSE, scope=SCOPE, source_commit=build['base'], schedule=slots,
                 archive_bytes={lane:tables[lane]['archive_bytes'] for lane in 'AB'}, outer_members=count,
                 public_seed_members=len(fixture), header_bytes=lengths, install_receive_s=DIAGNOSTIC_RECEIVE_SECONDS,
                 install_ssh_s=DIAGNOSTIC_INSTALL_SECONDS, original_reference_return_at=returned_at,
                 busybox_syntax_checked=bool(args.busybox), matched_materials=True, offline_only=True,
                 physical_dispatch_available=False, device_accessed=False, lease_requested=False,
                 optical_capture_qualified=False, performance_samples=0, baseline_rechecked_on_device=False)
    outputs['preflight.json'] = json_bytes(proof)
    for name,data in outputs.items():
        path = root/name
        if args.action == 'seal':
            save(path,data)
        else:
            require(regular(path,len(data)) == len(data) and path.read_bytes() == data,
                    'changed_frozen_first_screen_output:' + path.name)
    print(json.dumps({key:value for key,value in proof.items() if key != 'schedule'}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action',choices=('seal','verify'))
    for name in ('work','retained','returned','receiver'):
        parser.add_argument('--'+name,required=True,type=Path)
    parser.add_argument('--busybox',type=Path)
    os.umask(0o077)
    preflight(parser.parse_args())
