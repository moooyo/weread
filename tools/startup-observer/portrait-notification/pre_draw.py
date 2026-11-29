"""Prepare an offline-only, same-launch trace from release to Library draw."""

import argparse
import gzip
import io
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tarfile

if __name__ == '__main__':
    directory = Path(__file__).resolve().parent
    sys.path[:0] = [str(directory), str(directory.parent)]

import driver_ab as driver
import first_screen as frame
import freeze_first_screen as frozen
from portrait_read_wire import PortraitReadRefusal
from prepare import replace, source
from run_daily_render import Refused
from run_driver_ab import checked_material
from run_stock_ab_visit import MAX_HEADER, PORTRAIT_READ, invocation
from stock_ab_freeze import same


APP_STAGES = ('main_enter', 'backend_ready', 'application_attach_begin', 'store_open_begin', 'store_open_end',
              'application_attach_end', 'startup_feedback_finished', 'software_ready', 'backend_event_loop_enter',
              'touch_opened', 'portrait_opened')
SHELL_STAGES = ('selector_enter', 'launcher_entry', 'display_ready')
MISSING = driver.MISSING | {b'predraw_trace_unavailable'}
SHELL = re.compile(rb'WEREAD_SHELL ([1-9][0-9]{0,18}) ([a-z_]+)')
SNAPSHOT = b'WEREAD_PRE_DRAW_SNAPSHOT'
WIRE_LIMIT = driver.WIRE_LIMIT + (len(APP_STAGES) + len(SHELL_STAGES)) * 101
FENCE = '# Offline pre-draw diagnostic; no physical dispatch.\nexit 64\n'
SHEBANG = '#!/bin/sh\n'
LAUNCHER_HOOKS = (
    ('        WEREAD_TRIAL_HANDOFF_ENTRY_STARTED=1\n',
     '        weread_predraw_mark launcher_entry\n        WEREAD_TRIAL_HANDOFF_ENTRY_STARTED=1\n'),
    ('    weread_handoff_sample\n    weread_handoff_append "$1"\n',
     '    weread_handoff_sample\n    if [ "$1" = display_ready ]; then weread_predraw_mark display_ready; fi\n'
     '    weread_handoff_append "$1"\n'),
)


def launcher(text):
    """Add two same-clock samples without enabling general startup logging."""
    entry = '\nweread_handoff_entry() {\n'
    text = replace(text, entry, '\n' + source(frame.HERE/'pre-draw.sh') + entry)
    for anchor, patch in LAUNCHER_HOOKS:
        text = replace(text,anchor,patch)
    return text


def collector_program(driver_program):
    """Add the fixed pre-draw rows without changing stage, install or close."""
    text = driver_program.decode('ascii')
    # The existing ELF writes these rows with the qualified frame, after WAIT.
    # Read the file once; never poll separately for the pre-draw records.
    draw = 'rotation_0|rotation_180|library_draw_begin|library_draw_end|framebuffer_write_end|library_send_accepted|library_wait_complete'
    text = replace(text, f'$3~/^({draw})$/', f'$3~/^({"|".join(APP_STAGES)}|{draw})$/')
    total = len(APP_STAGES) + 6
    text = replace(text, '++count>6', f'++count>{total}')
    text = replace(text, 'last!=1 || count!=6', f'last!=1 || count!={total}')
    head = '\ndriver_read_refused() {\n'
    text = replace(text, head, '''
read_predraw_shell() (
    for tag in selector_enter launcher_entry display_ready; do
        case "$tag" in selector_enter) path=startup-shell;; *) path=startup-predraw-$tag;; esac
        read_driver_startup_log "$stage/$path" "^WEREAD_SHELL [1-9][0-9]{0,18} $tag$" 96 1 || return 1
    done
)
''' + head)
    tail = '    driver_read_phase final_gui || return 1\n'
    text = replace(text, tail, '''    if ! early=$(read_predraw_shell); then
        driver_startup_unavailable predraw_trace_unavailable; return
    fi
''' + tail)
    text = replace(text, '''\\n%s\\n%s\\n%s\\n' "$label" "$portrait_submitted" "$portrait_observed" "$rows" "$handoff" "$portrait"''',
                   '''\\n%s\\n%s\\n%s\\n%s\\n' "$label" "$portrait_submitted" "$portrait_observed" "$rows" "$handoff" "$portrait" "$early"''')
    frame.require(text.count(driver.SNAPSHOT.decode('ascii')) == 2, 'unrecognized_predraw_envelope')
    text = text.replace(driver.SNAPSHOT.decode('ascii'), SNAPSHOT.decode('ascii'))
    frame.require(text.startswith(SHEBANG) and len(text) <= MAX_HEADER, 'invalid_predraw_program')
    return text.encode('ascii')


def device_program(first_screen_program):
    """Use the same collector with an unconditional offline dispatch fence."""
    code = collector_program(driver.device_program(first_screen_program)).decode('ascii')
    text = replace(code, frozen.FENCE, FENCE)
    frame.require(text.startswith(SHEBANG + FENCE) and len(text) <= MAX_HEADER, 'invalid_predraw_program')
    return text.encode('ascii')


def stamps(rows, pattern, names):
    frame.require(len(rows) == len(names), 'missing_predraw_marker')
    values = {}
    for row, name in zip(rows, names, strict=True):
        match = pattern.fullmatch(row)
        frame.require(match is not None and match[2] == name.encode('ascii') and
                      (pattern is SHELL or match[3] is None) and int(match[1]) < 2**63,
                      'invalid_or_out_of_order_predraw_marker')
        values[name] = int(match[1])
    return values


def snapshot(raw, submission, lane):
    """Require both the existing matched frame and the complete monotonic chain."""
    frame.require(type(raw) is bytes and 0 < len(raw) <= WIRE_LIMIT and raw.endswith(b'\n'), 'invalid_predraw_snapshot_size')
    rows = raw[:-1].split(b'\n')
    app_end = 3 + len(APP_STAGES)
    shell_start = len(rows) - len(SHELL_STAGES)
    frame.require(shell_start >= app_end + 6 and rows[0].startswith(SNAPSHOT + b' '), 'not_a_predraw_snapshot')
    # Leave all original release, orientation, notice, SEND/WAIT and launcher
    # checks in the normal parser. The diagnostic envelope is not a sample.
    original = [driver.SNAPSHOT + rows[0][len(SNAPSHOT):], *rows[1:3], *rows[app_end:shell_start]]
    observed = driver.snapshot(b'\n'.join(original) + b'\n', submission, lane)
    launch = stamps(rows[shell_start:], SHELL, SHELL_STAGES)
    app = stamps(rows[3:app_end], frame.APP, APP_STAGES)
    draw = int(frame.APP.fullmatch(rows[app_end + 1])[1])
    before, after = submission['synthetic_release_ns']
    times = (before, *launch.values(), *app.values(), draw)
    frame.require(all(a <= b for a,b in zip(times,times[1:])) and draw - before < frame.MAX_NS,
                  'predraw_outside_same_launch')
    selector, entry, ready = launch.values()
    main = app['main_enter']

    def since_release(stamp):
        # The selector may see the event before XSync closes the input bracket.
        return [max(0, stamp - after), stamp - before]

    app['library_draw_begin'] = draw
    return {'clock': 'CLOCK_MONOTONIC', 'release_to_selector_ns': since_release(selector),
            'release_to_launcher_entry_ns': since_release(entry), 'selector_to_launcher_entry_ns': entry - selector,
            'launcher_entry_to_display_ready_ns': ready - entry, 'display_ready_to_main_enter_ns': main - ready,
            'main_enter_to_library_draw_ns': draw - main, 'release_to_library_draw_ns': since_release(draw),
            'application_spans_ns': {f'{a}_to_{b}': app[b] - app[a] for a,b in zip(app, tuple(app)[1:])},
            'existing_driver_observation': observed, 'optical_completion_measured': False, 'performance_sample': False}


def collect(transport, submission):
    try:
        raw = transport.read_portrait_diagnostic(WIRE_LIMIT)
        header = SNAPSHOT + f" {submission['label']} {submission['submitted_ns']} {submission['observed_ns']}\n".encode('ascii')
        refusal = header + b'WEREAD_DRIVER_UNAVAILABLE '
        if raw.startswith(refusal) and raw.endswith(b'\n'):
            reason = raw[len(refusal):-1]
            frame.require(reason in MISSING, 'unrecognized_predraw_refusal')
            return {'status': 'unavailable', 'reason': reason.decode('ascii')}
        # The device forwards only fixed rows. Validate their wire shape here
        # without calculating durations during the physical operation.
        frame.require(len(raw) <= WIRE_LIMIT and raw.startswith(header) and raw.endswith(b'\n'), 'unbound_predraw_capture')
        rows = raw[:-1].split(b'\n')
        for row in rows[1:]:
            handoff = row.removeprefix(b'WEREAD_HANDOFF ') if row.startswith(b'WEREAD_HANDOFF ') else None
            portrait = row.removeprefix(b'WEREAD_PORTRAIT_SHELL ') if row.startswith(b'WEREAD_PORTRAIT_SHELL ') else None
            frame.require(len(row) <= 100 and (row == frame.PATH or frame.NOTICE.fullmatch(row) or frame.APP.fullmatch(row)
                          or SHELL.fullmatch(row) or (handoff is not None and driver.STAMP.fullmatch(handoff))
                          or (portrait is not None and driver.STAMP.fullmatch(portrait))), 'unexpected_predraw_wire_record')
    except PortraitReadRefusal as problem:
        return {'status': 'unavailable', 'reason': str(problem), 'read_evidence': problem.evidence}
    except Refused as problem:
        return {'status': 'unavailable', 'reason': str(problem)}
    except (ValueError, KeyError, TypeError):
        return {'status': 'unavailable', 'reason': 'invalid_same_launch_predraw_snapshot'}
    return {'status': 'collected', 'submission': submission, 'records': raw.decode('ascii').splitlines()}


def members(text):
    start = "    cat <<'WEREAD_OUTER'\n"
    stop = '\nWEREAD_OUTER\n'
    frame.require(text.count(start) == text.count(stop) == 1, 'unrecognized_archive_manifest')
    rows = text.split(start,1)[1].split(stop,1)[0].splitlines()
    result = {}
    for row in rows:
        match = re.fullmatch(r'([A-Za-z0-9/._+-]{1,100}) ([1-9][0-9]{0,8}) -r(?:w-r--r--|wxr-xr-x)',row)
        frame.require(match is not None, 'invalid_archive_manifest_member')
        name,size = match.groups()
        frame.require(name not in result and not name.startswith('/') and
                      not {'', '.', '..'} & set(name.split('/')) and int(size) <= 112*frozen.MIB,
                      'invalid_archive_manifest_member')
        result[name] = int(size)
    frame.require(0 < len(result) <= 110 and list(result) == sorted(result) and frozen.LAUNCHER in result,
                  'invalid_archive_manifest')
    return result


def bundles(material, output, tables, elf, busybox):
    """Copy only known regular members; the launchers are the sole changes."""
    a,b = (tables[lane] for lane in 'AB')
    frame.require(a.keys() == b.keys() and all(a[name] == b[name] for name in a if name != frozen.LAUNCHER),
                  'unmatched_predraw_members')
    frame.require(all(table[frozen.LAUNCHER] <= 256*1024 for table in (a,b)) and
                  sum(max(a[name],b[name]) for name in a) <= 256*frozen.MIB, 'oversized_predraw_bundle')
    files = {lane:{} for lane in 'AB'}
    for lane in files:
        with gzip.open(material/f'{lane}.tgz','rb') as stream:
            for name,size in tables[lane].items():
                frozen.read_item(stream,name,size)
                value = stream.read(size)
                frame.require(len(value) == size, 'truncated_predraw_member')
                if lane == 'A' or name == frozen.LAUNCHER:
                    files[lane][name] = value
                else:
                    frame.require(value == files['A'][name], 'different_predraw_member_bytes')
                frozen.exact(stream,bytes(-size%512))
            frozen.exact(stream,bytes(1024))
            tail = stream.read(tarfile.RECORDSIZE+1)
            frame.require(len(tail) <= tarfile.RECORDSIZE and len(tail)%512 == 0 and not any(tail), 'extra_predraw_archive_data')
    trial_app = files['A'].get(frozen.APP)
    frame.require(trial_app is not None and same(trial_app,elf), 'different_buffered_milestone_elf')
    frozen.check_arm_elf(trial_app,static=True)
    scripts = [files[lane][frozen.LAUNCHER].decode('ascii') for lane in 'AB']
    frame.matched_launchers(*scripts)
    patched = [launcher(text) for text in scripts]
    frame.matched_launchers(*patched)
    frame.require(all('\x00' not in text and '\r' not in text and text.startswith(SHEBANG) for text in patched),
                  'invalid_predraw_launcher')
    sizes = {}
    for lane,text in zip('AB',patched,strict=True):
        body = text.encode('ascii')
        check_shells(body,busybox)
        items = files['A'] | {frozen.LAUNCHER:body}
        bundle = output/f'{lane}.tgz'
        # Preserve the frozen helper-reference modes (the general stock
        # writer covers only its own manifest).
        with bundle.open('xb') as file, gzip.GzipFile(filename='',fileobj=file,mode='wb',mtime=0,compresslevel=1) as stream, \
             tarfile.open(fileobj=stream,mode='w|',format=tarfile.USTAR_FORMAT) as archive:
            for name,value in items.items():
                member = tarfile.TarInfo(name)
                member.size = len(value)
                member.mode = frozen.member_mode(name)
                archive.addfile(member,io.BytesIO(value))
        bundle.chmod(0o400)
        sizes[lane] = len(text)
    return sizes


def check_shells(body, busybox):
    for shell in (['sh'], [str(busybox),'sh']):
        subprocess.run([*shell,'-n'],input=body,check=True,timeout=10)


def prepare(work, material, elf, busybox):
    frozen.isolated()
    plan, slots, _ = checked_material(work,material)
    frozen.regular(elf,110*frozen.MIB)
    originals = {}
    for slot in slots[:2]:
        path = material/slot['visit']/'device.sh'
        frozen.regular(path,MAX_HEADER)
        text = source(path)
        size = len(invocation(text.encode('ascii'),'install',slot['label'])[1])
        frame.require(text.startswith(SHEBANG+frozen.FENCE) and size == plan['header_bytes'][slot['slot']],
                      'different_frozen_predraw_input')
        originals[slot['lane']] = text
    tables = {lane:members(text) for lane,text in originals.items()}
    output = work/'pre-draw'
    output.mkdir(mode=0o700)
    sizes = bundles(material,output,tables,elf,busybox)
    evidence = {}
    seen = {slot['label'] for slot in slots}
    for slot in slots[:2]:
        lane = slot['lane']
        label = secrets.token_hex(8)
        while label in seen:
            label = secrets.token_hex(8)
        seen.add(label)
        archive = frozen.regular(output/f'{lane}.tgz',180*frozen.MIB)
        original_size = str(plan['archive_bytes'][lane])
        text = originals[lane]
        frame.require(text.count(original_size) == text.count(slot['label']) == 3 and label not in text,
                      'unmatched_predraw_template')
        text = text.replace(slot['label'],label).replace(original_size,str(archive))
        text = replace(text, f'{frozen.LAUNCHER} {tables[lane][frozen.LAUNCHER]} -rwxr-xr-x',
                       f'{frozen.LAUNCHER} {sizes[lane]} -rwxr-xr-x')
        code = device_program(text.encode('ascii'))
        _,header = invocation(code,PORTRAIT_READ,label)
        check_shells(code,busybox)
        frozen.save(output/f'{lane}.device.sh',code)
        evidence[lane] = dict(label=label, archive_bytes=archive, header_bytes=len(header))
    record = dict(purpose='predraw_offline_diagnostic', source_commit=plan['source_commit'], arms=evidence,
                  matched_members=len(tables['A']), same_trial_elf=True, physical_dispatch_available=False,
                  performance_samples=0, optical_completion_measured=False)
    frozen.save(output/'offline-verified.json',frozen.json_bytes(record))
    return record


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('work','material','elf','busybox'):
        parser.add_argument('--'+name,required=True,type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    record = prepare(args.work.absolute(),args.material.absolute(),args.elf.absolute(),args.busybox.absolute())
    print(frozen.json_bytes(record).decode('ascii'),end='')
