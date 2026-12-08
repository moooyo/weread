#!/usr/bin/env python3
"""Offline integration tests for the Stage 1 native C WeRead supervisor."""

from __future__ import annotations

import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time
import unittest


ROOT = Path(__file__).resolve().parents[2]
LAUNCHER_C = ROOT / "packaging/kindle/weread_launcher.c"
SUPERVISOR_C = ROOT / "packaging/kindle/weread_supervisor.c"
HOT_PAGES_DIR = ROOT / "third_party/kindle-dev-kit/c/hot_pages"
HOT_PAGES_C = HOT_PAGES_DIR / "kindle_hot_pages.c"
KIT_LAUNCHER_DIR = ROOT / "third_party/kindle-dev-kit/c/launcher"
KIT_LAUNCHER_C = KIT_LAUNCHER_DIR / "kindle_launcher.c"
KIT_SUPERVISOR_C = KIT_LAUNCHER_DIR / "kindle_supervisor.c"
KIT_SUPERVISOR_RUNNER_C = KIT_LAUNCHER_DIR / "kindle_supervisor_runner.c"
KIT_IPC_SOCK_C = KIT_LAUNCHER_DIR / "kindle_ipc_sock.c"
KIT_DISPLAY_CTL_C = KIT_LAUNCHER_DIR / "kindle_display_ctl.c"
KIT_COVER_SLEEP_C = KIT_LAUNCHER_DIR / "kindle_cover_sleep.c"
KIT_DBUS_DIR = ROOT / "third_party/kindle-dev-kit/c/dbus_lipc"
KIT_DBUS_C = KIT_DBUS_DIR / "kindle_dbus.c"
KIT_UPSTART_DBUS_C = KIT_DBUS_DIR / "kindle_upstart_dbus.c"
KIT_POWER_OBS_C = KIT_DBUS_DIR / "kindle_power_observer.c"
KIT_NQ_DIR = ROOT / "third_party/kindle-dev-kit/c/native_query"
KIT_NQ_C = KIT_NQ_DIR / "kindle_native_query.c"
KIT_EVDEV_C = KIT_NQ_DIR / "kindle_evdev_probe.c"
KIT_SS_C = KIT_NQ_DIR / "kindle_startup_snapshot.c"
DOCUMENT_SH = ROOT / "packaging/kindle/document-launcher.sh"


def _align(buf: bytearray, alignment: int) -> None:
    while len(buf) % alignment != 0:
        buf.append(0)


def _dbus_str(buf: bytearray, text: str) -> None:
    raw = text.encode("utf-8")
    _align(buf, 4)
    buf.extend(struct.pack("<I", len(raw)))
    buf.extend(raw)
    buf.append(0)


def _hdr_field(buf: bytearray, code: int, sig: str, value) -> None:
    _align(buf, 8)
    buf.append(code)
    buf.append(len(sig))
    buf.extend(sig.encode("ascii"))
    buf.append(0)
    if sig == "u":
        _align(buf, 4)
        buf.extend(struct.pack("<I", value))
    elif sig in ("s", "o"):
        _dbus_str(buf, value)
    elif sig == "g":
        raw = value.encode("ascii")
        buf.append(len(raw))
        buf.extend(raw)
        buf.append(0)


def encode_dbus_frame(
    mtype: int,
    serial: int,
    fields: list[tuple[int, str, object]],
    body: bytes = b"",
) -> bytes:
    arr = bytearray()
    for code, sig, val in fields:
        _hdr_field(arr, code, sig, val)
    hdr = bytearray(struct.pack("<BBBBIII", ord("l"), mtype, 0, 1, len(body), serial, len(arr)))
    hdr.extend(arr)
    _align(hdr, 8)
    hdr.extend(body)
    return bytes(hdr)


def read_exact(conn: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            raise EOFError("EOF")
        buf.extend(chunk)
    return bytes(buf)


def read_sasl_line(conn: socket.socket) -> bytes:
    buf = bytearray()
    while not buf.endswith(b"\r\n"):
        buf.extend(read_exact(conn, 1))
    return bytes(buf)


def read_dbus_call(conn: socket.socket) -> dict[str, object]:
    hdr = read_exact(conn, 16)
    endian, mtype, _flags, ver, body_len, serial, fields_len = struct.unpack("<BBBBIII", hdr)
    assert endian == ord("l") and ver == 1
    fields_padded = (fields_len + 7) & ~7
    payload = read_exact(conn, fields_padded + body_len)
    pos = 0
    meta: dict[str, object] = {"mtype": mtype, "serial": serial}
    while pos < fields_len:
        pos = (pos + 7) & ~7
        code = payload[pos]
        siglen = payload[pos + 1]
        vsig = chr(payload[pos + 2])
        pos += 2 + siglen + 1
        if vsig in ("s", "o"):
            pos = (pos + 3) & ~3
            slen = struct.unpack_from("<I", payload, pos)[0]
            pos += 4
            val = payload[pos : pos + slen].decode("utf-8")
            pos += slen + 1
            if code == 2:
                meta["interface"] = val
            elif code == 3:
                meta["member"] = val
            elif code == 6:
                meta["dest"] = val
        elif vsig == "g":
            slen = payload[pos]
            pos += 1
            meta["sig"] = payload[pos : pos + slen].decode("ascii")
            pos += slen + 1
        elif vsig == "u":
            pos = (pos + 3) & ~3
            pos += 4
    body = payload[fields_padded:]
    if meta.get("sig") == "s" and len(body) >= 5:
        slen = struct.unpack_from("<I", body, 0)[0]
        meta["arg_s"] = body[4 : 4 + slen].decode("utf-8")
    elif meta.get("sig") == "i" and len(body) >= 4:
        meta["arg_i"] = struct.unpack_from("<i", body, 0)[0]
    return meta


class MockDbusServer:
    def __init__(self, sock_path: Path) -> None:
        self.sock_path = sock_path
        self.power_state = "active"
        self.blanket_load = "ad_screensaver"
        self.epdc_mode = "Y8"
        self.accelerometer = "U"
        self.active_app = "com.lab126.booklet.home"
        self.active_view = "library"
        self.matches: list[str] = []
        self.calls: list[dict[str, object]] = []
        self._stop = threading.Event()
        self._connected = threading.Event()
        self._matches_ready = threading.Event()
        self._conn: socket.socket | None = None
        self._send_lock = threading.Lock()
        self._serial = 100
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(str(sock_path))
        self._srv.listen(4)
        self._srv.settimeout(0.2)
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _next_serial(self) -> int:
        self._serial += 1
        return self._serial

    def emit_power_signal(self, member: str) -> None:
        assert self._matches_ready.wait(timeout=5.0)
        with self._send_lock:
            assert self._conn is not None
            frame = encode_dbus_frame(
                4,
                self._next_serial(),
                [
                    (1, "o", "/default"),
                    (2, "s", "com.lab126.powerd"),
                    (3, "s", member),
                ],
            )
            self._conn.sendall(frame)

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                self._conn = conn
                self._connected.set()
                try:
                    assert read_exact(conn, 1) == b"\x00"
                    assert read_sasl_line(conn).startswith(b"AUTH EXTERNAL ")
                    conn.sendall(b"OK deadbeef\r\n")
                    assert read_sasl_line(conn) == b"BEGIN\r\n"
                    while not self._stop.is_set():
                        call = read_dbus_call(conn)
                        self.calls.append(call)
                        member = str(call.get("member", ""))
                        if member == "Hello":
                            body = bytearray()
                            _dbus_str(body, ":1.42")
                            with self._send_lock:
                                conn.sendall(
                                    encode_dbus_frame(
                                        2,
                                        self._next_serial(),
                                        [(5, "u", call["serial"]), (8, "g", "s")],
                                        bytes(body),
                                    )
                                )
                        elif member == "AddMatch":
                            self.matches.append(str(call.get("arg_s", "")))
                            with self._send_lock:
                                conn.sendall(
                                    encode_dbus_frame(
                                        2, self._next_serial(), [(5, "u", call["serial"])]
                                    )
                                )
                            if len(self.matches) >= 4:
                                self._matches_ready.set()
                        elif member in (
                            "getstateStr",
                            "getloadStr",
                            "getepdcModeStr",
                            "getaccelerometerStr",
                            "getactiveAppStr",
                            "getactiveViewStr",
                        ):
                            val_map = {
                                "getstateStr": self.power_state,
                                "getloadStr": self.blanket_load,
                                "getepdcModeStr": self.epdc_mode,
                                "getaccelerometerStr": self.accelerometer,
                                "getactiveAppStr": self.active_app,
                                "getactiveViewStr": self.active_view,
                            }
                            body = bytearray(struct.pack("<I", 0))
                            _dbus_str(body, val_map[member])
                            with self._send_lock:
                                conn.sendall(
                                    encode_dbus_frame(
                                        2,
                                        self._next_serial(),
                                        [(5, "u", call["serial"]), (8, "g", "us")],
                                        bytes(body),
                                    )
                                )
                        elif member == "setdoFullScanInt":
                            with self._send_lock:
                                conn.sendall(
                                    encode_dbus_frame(
                                        2,
                                        self._next_serial(),
                                        [(5, "u", call["serial"]), (8, "g", "u")],
                                        struct.pack("<I", 0),
                                    )
                                )
                except (EOFError, OSError):
                    pass
                finally:
                    self._conn = None

    def close(self) -> None:
        self._stop.set()
        try:
            self._srv.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)


def write_executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


KIPC_V2_PRELUDE = """import array, os, socket, struct, sys
EPDC_NAMES = {0: "NONE", 1: "Y8", 2: "Y8INV", 3: "FRAMEBUFFER"}
MODE_NAMES = {0: "normal", 1: "resume", 2: "native-return"}
LEGACY_HANDSHAKE_FILES = (
    "native-snapshot", "display-ready", "display-ready-signal", "lifecycle-ready",
    "sleep-request", "sleep-ack", "wake-snapshot", "wake-request", "wake-ack", "ordinary-exit",
)
_ipc_sock = socket.socket(fileno=int(os.environ["KINDLE_SUP_IPC_FD"]))
_ipc_sock.settimeout(10.0)
def _close_anc_fds(ancdata):
    for cmsg_level, cmsg_type, cmsg_data in ancdata:
        if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
            arr = array.array("i")
            usable = len(cmsg_data) - (len(cmsg_data) % arr.itemsize)
            arr.frombytes(cmsg_data[:usable])
            for fd in arr:
                os.close(fd)
def encode_kipc(mtype, flags, gen, cycle=0, payload=b""):
    return struct.pack("<4sBBHQQHH", b"KIPC", 2, mtype, flags, gen, cycle, len(payload), 0) + payload
def recv_kipc():
    cmsg_len = socket.CMSG_SPACE(array.array("i").itemsize * 8)
    if sys.platform.startswith("linux"):
        data, ancdata, _fl, _addr = _ipc_sock.recvmsg(284, cmsg_len)
        _close_anc_fds(ancdata)
        assert data and len(data) >= 28, f"short KIPC frame: {len(data)}"
        magic, ver, mtype, flags, gen, cycle, plen, res = struct.unpack("<4sBBHQQHH", data[:28])
        assert magic == b"KIPC" and ver == 2 and res == 0
        payload = data[28:]
        assert len(payload) == plen
        return mtype, flags, gen, cycle, payload
    hdr = bytearray()
    while len(hdr) < 28:
        chunk, ancdata, _fl, _addr = _ipc_sock.recvmsg(28 - len(hdr), cmsg_len)
        _close_anc_fds(ancdata)
        assert chunk, "unexpected EOF on KIPC stream"
        hdr.extend(chunk)
    magic, ver, mtype, flags, gen, cycle, plen, res = struct.unpack("<4sBBHQQHH", hdr)
    assert magic == b"KIPC" and ver == 2 and res == 0
    payload = bytearray()
    while len(payload) < plen:
        chunk, ancdata, _fl, _addr = _ipc_sock.recvmsg(plen - len(payload), cmsg_len)
        _close_anc_fds(ancdata)
        assert chunk, "unexpected EOF in KIPC payload"
        payload.extend(chunk)
    return mtype, flags, gen, cycle, bytes(payload)
def send_ordinary_exit(gen):
    _ipc_sock.sendall(encode_kipc(8, 0, gen, 0, struct.pack("<I", os.getpid())))
"""


class WereadNativeSupervisorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="weread-sup-bin-")
        cls.bin = Path(cls._tmp.name) / "weread-launcher"
        subprocess.run(
            [
                "cc",
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-pthread",
                "-DWEREAD_LAUNCHER_TEST_FIXTURE",
                "-I",
                str(HOT_PAGES_DIR),
                "-I",
                str(KIT_LAUNCHER_DIR),
                "-I",
                str(KIT_DBUS_DIR),
                "-I",
                str(KIT_NQ_DIR),
                str(LAUNCHER_C),
                str(SUPERVISOR_C),
                str(HOT_PAGES_C),
                str(KIT_LAUNCHER_C),
                str(KIT_SUPERVISOR_C),
                str(KIT_SUPERVISOR_RUNNER_C),
                str(KIT_IPC_SOCK_C),
                str(KIT_DISPLAY_CTL_C),
                str(KIT_COVER_SLEEP_C),
                str(KIT_DBUS_C),
                str(KIT_UPSTART_DBUS_C),
                str(KIT_POWER_OBS_C),
                str(KIT_NQ_C),
                str(KIT_EVDEV_C),
                str(KIT_SS_C),
                "-o",
                str(cls.bin),
            ],
            check=True,
        )

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def _make_fixture(self, root: Path, *, cover_sleep: int = 0, wm_pids: str = "none") -> dict[str, object]:
        home = root / "weread"
        app = home / "app"
        data = home / "data"
        bin_dir = root / "bin"
        lock_dir = root / "lock"
        cache_dir = root / "cache"
        trace = root / "trace.log"
        pretty = root / "prettyversion.txt"
        fb = root / "fb0"
        doc = root / "weread.sh"
        sock = root / "d.sock"

        app.mkdir(parents=True)
        data.mkdir(parents=True)
        bin_dir.mkdir(parents=True)
        (data / "device-profile").write_text("scribe\n", encoding="utf-8")
        (data / "device-allowlist").write_text("scribe 5.20.1\n", encoding="utf-8")
        pretty.write_text("Kindle 5.20.1 (4567890001)\n", encoding="utf-8")
        fb.write_bytes(b"\x00" * 64)
        doc.write_text("#!/bin/sh\n", encoding="utf-8")

        # Mock status / stop / start / xrefresh
        write_executable(
            bin_dir / "status",
            f'#!/bin/sh\necho "status:$*" >>"{trace}"\necho "statusbar start/running, process 999"\n',
        )
        write_executable(
            bin_dir / "stop",
            f'#!/bin/sh\necho "stop:$*" >>"{trace}"\n',
        )
        write_executable(
            bin_dir / "start",
            f'#!/bin/sh\necho "start:$*" >>"{trace}"\n',
        )
        write_executable(
            bin_dir / "xrefresh",
            f'#!/bin/sh\necho "xrefresh" >>"{trace}"\n',
        )

        # Synthetic /proc, /dev/input, and /sys/class/input for Stage 2 in-process snapshot
        fake_proc = root / "proc"
        fake_proc.mkdir()
        fake_dev_input = root / "dev-input"
        fake_dev_input.mkdir()
        fake_sysfs = root / "sysfs-input"
        fake_sysfs.mkdir()
        if wm_pids != "none":
            for pid_str in wm_pids.split():
                pdir = fake_proc / pid_str
                pdir.mkdir(exist_ok=True)
                (pdir / "stat").write_text(
                    f"{pid_str} (awesome) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n",
                    encoding="utf-8",
                )
        else:
            # Always present a synthetic awesome entry so wm_state=running enables theme/portrait
            # calibration, while pointing to a non-existent PID skipped cleanly by pause check.
            pdir = fake_proc / "999999"
            pdir.mkdir()
            (pdir / "stat").write_text(
                "999999 (awesome) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n",
                encoding="utf-8",
            )
        # Mock pressure-only trusted bma4xy_feature sensor
        ev0 = fake_dev_input / "event0"
        ev0.write_text("8 1000000 bma4xy_feature\n", encoding="utf-8")

        # Mock weread-frame-guard supporting startup ready + capture/align commands
        write_executable(
            app / "weread-frame-guard",
            f"""#!/usr/bin/python3 -I
import os, pathlib, sys
args = dict(zip(sys.argv[1::2], sys.argv[2::2]))
ctx = pathlib.Path(args["--context"])
token = args["--token"]
cmd_fd = int(args["--command-fd"])
pid = os.getpid()
stat_fields = pathlib.Path(f"/proc/{{pid}}/stat").read_text().rsplit(")", 1)[1].split()
birth = stat_fields[19]
(ctx / "frame-guard-window").write_text(f"{{token}}:{{pid}}:{{birth}}:0x1234\\n")
(ctx / "frame-guard-ready").write_text(f"0:0:{{token}}:{{pid}}:{{birth}}\\n")
with os.fdopen(cmd_fd, "r") as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        parts = line.split(":")
        seq, gen, action = parts[0], parts[1], parts[6]
        with open("{trace}", "a") as tf:
            tf.write(f"fg:{{action}}:{{seq}}\\n")
        (ctx / "frame-guard-ready").write_text(f"{{seq}}:{{gen}}:{{token}}:{{pid}}:{{birth}}\\n")
""",
        )

        dbus = MockDbusServer(sock)
        dbus.blanket_load = "splash screensaver" if cover_sleep else "ad_screensaver"
        self.addCleanup(dbus.close)

        env = os.environ | {
            "WEREAD_HOME": str(home),
            "WEREAD_CACHE_DIR": str(cache_dir),
            "WEREAD_DISABLE_READAHEAD": "1",
            "WEREAD_TEST_LOCK_DIR": str(lock_dir),
            "WEREAD_TEST_PRETTYVERSION": str(pretty),
            "WEREAD_TEST_FB_PATH": str(fb),
            "WEREAD_TEST_FB_ROTATE": "0",
            "WEREAD_TEST_PROC_ROOT": str(fake_proc),
            "WEREAD_TEST_DEV_INPUT": str(fake_dev_input),
            "WEREAD_TEST_SYSFS_INPUT": str(fake_sysfs),
            "WEREAD_TEST_EVDEV_MOCK": "1",
            "WEREAD_TEST_DOCUMENT_PATH": str(doc),
            "WEREAD_TEST_DBUS_SOCKET": str(sock),
            "WEREAD_TEST_WAKE_POLL_MS": "50",
            "WEREAD_TEST_NATIVE_POLL_MS": "20",
            "WEREAD_TEST_NATIVE_QUIET_CHECKS": "2",
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
        }
        return {
            "home": home,
            "app": app,
            "data": data,
            "bin": bin_dir,
            "lock": lock_dir,
            "trace": trace,
            "dbus": dbus,
            "env": env,
        }

    def test_preflight_rejects_unapproved_firmware(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-preflight-") as tmp:
            fx = self._make_fixture(Path(tmp))
            write_executable(fx["app"] / "weread", "#!/bin/sh\nexit 0\n")
            (fx["data"] / "device-allowlist").write_text("pw6 5.18.0\n", encoding="utf-8")
            proc = subprocess.run(
                [str(self.bin), "--detached"],
                env=fx["env"],
                capture_output=True,
                text=True,
                timeout=5,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("not been accepted", proc.stderr)
            self.assertFalse(fx["lock"].exists())

    def test_cold_start_ancestry_display_ready_and_clean_restore(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-start-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            report = root / "app-report.json"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import json, pathlib
{KIPC_V2_PRELUDE}
lock = pathlib.Path(os.environ["KINDLE_SUP_DIR"])
mtype, flags, gen, _cycle, _payload = recv_kipc()
assert mtype == 1, f"expected HELLO_SNAPSHOT, got {{mtype}}"
epdc = EPDC_NAMES[flags & 0x0003]
lmode = MODE_NAMES[(flags & 0x0180) >> 7]
wait_display = bool(flags & 0x4000)
assert wait_display
dmtype, _dflags, dgen, _dcycle, _dpayload = recv_kipc()
assert dmtype == 2 and dgen == gen, f"expected DISPLAY_READY, got {{dmtype}} gen={{dgen}}"
me = os.getpid()
parent = int(pathlib.Path(f"/proc/{{me}}/stat").read_text().rsplit(")", 1)[1].split()[1])
lock_pid = int((lock / "pid").read_text().strip())
app_pid = int((lock / "app-pid").read_text().strip())
legacy_present = [name for name in LEGACY_HANDSHAKE_FILES if (lock / name).exists()]
data = {{
    "args": sys.argv[1:],
    "env": {{k: os.environ.get(k) for k in (
        "WEREAD_APPROVED_PROFILE", "WEREAD_APPROVED_FIRMWARE",
        "KINDLE_SUP_WAIT_DISPLAY", "KINDLE_SUP_MODE"
    )}},
    "ancestry_ok": (me == app_pid and parent == lock_pid),
    "epdc": epdc,
    "mode": lmode,
    "display_ready_gen": dgen,
    "legacy_present": legacy_present,
}}
send_ordinary_exit(gen)
pathlib.Path("{report}").write_text(json.dumps(data))
""",
            )
            proc = subprocess.run(
                [str(self.bin), "--detached"],
                env=fx["env"],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertFalse(fx["lock"].exists())
            info = json.loads(report.read_text(encoding="utf-8"))
            self.assertTrue(info["ancestry_ok"])
            self.assertEqual(info["env"]["WEREAD_APPROVED_PROFILE"], "scribe")
            self.assertEqual(info["env"]["WEREAD_APPROVED_FIRMWARE"], "5.20.1")
            self.assertEqual(info["env"]["KINDLE_SUP_WAIT_DISPLAY"], "1")
            self.assertEqual(info["env"]["KINDLE_SUP_MODE"], "normal")
            self.assertEqual(info["epdc"], "Y8")
            self.assertEqual(info["mode"], "normal")
            self.assertEqual(info["display_ready_gen"], 1)
            self.assertEqual(info["legacy_present"], [])
            trace = fx["trace"].read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                trace,
                ["status:statusbar", "stop:statusbar", "status:statusbar", "start:statusbar", "xrefresh"],
            )

    def test_managed_sleep_and_wake_with_frame_guard_capture_and_align(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-msleep-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root, cover_sleep=0)
            events = root / "app-events.log"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib
{KIPC_V2_PRELUDE}
log = pathlib.Path("{events}")
mtype, flags, gen, _cycle, _payload = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
_ipc_sock.sendall(encode_kipc(3, 0x2000, gen))
with log.open("a") as fp:
    fp.write("ready\\n")
smtype, sflags, sgen, scycle, _sp = recv_kipc()
assert smtype == 4 and sgen == gen, f"expected SLEEP_REQ, got {{smtype}}"
with log.open("a") as fp:
    fp.write(f"slept:{{scycle}}\\n")
_ipc_sock.sendall(encode_kipc(5, 0x0400, gen, scycle))
wmtype, _wflags, wgen, wcycle, _wp = recv_kipc()
assert wmtype == 6 and wgen == gen and wcycle == scycle, f"expected WAKE_REQ, got {{wmtype}}"
_ipc_sock.sendall(encode_kipc(7, 0x0400, gen, wcycle))
with log.open("a") as fp:
    fp.write(f"woke:{{wcycle}}\\n")
send_ordinary_exit(gen)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--detached"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if events.is_file() and "ready" in events.read_text():
                        break
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("goingToScreenSaver")
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if fx["trace"].is_file() and "fg:capture:1" in fx["trace"].read_text():
                        break
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("outOfScreenSaver")
                fx["dbus"].emit_power_signal("exitingScreenSaver")
                out, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertEqual(proc.returncode, 0, err)
            self.assertFalse(fx["lock"].exists())
            ev_lines = events.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any(line.startswith("slept:") for line in ev_lines))
            self.assertTrue(any(line.startswith("woke:") for line in ev_lines))
            tr_lines = fx["trace"].read_text(encoding="utf-8").splitlines()
            self.assertIn("fg:capture:1", tr_lines)
            self.assertIn("fg:align:2", tr_lines)

    def test_usb_configured_exits_cleanly_and_restores_display(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-usb-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            ready = root / "ready"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib, time
{KIPC_V2_PRELUDE}
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
pathlib.Path("{ready}").write_text("ok\\n")
time.sleep(30)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--detached"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while not ready.is_file() and time.monotonic() < deadline:
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("usbConfigured")
                _, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertEqual(proc.returncode, 0, err)
            self.assertFalse(fx["lock"].exists())
            tr = fx["trace"].read_text(encoding="utf-8").splitlines()
            self.assertIn("start:statusbar", tr)

    def test_library_mode_detaches_and_forwards_sigterm(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-lib-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            ready = root / "ready"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib, time
{KIPC_V2_PRELUDE}
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
pathlib.Path("{ready}").write_text("ok\\n")
time.sleep(30)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--library"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while not ready.is_file() and time.monotonic() < deadline:
                    time.sleep(0.02)
                worker_pid = int((fx["lock"] / "pid").read_text().strip())
                self.assertNotEqual(worker_pid, proc.pid)
                self.assertEqual(os.getsid(worker_pid), worker_pid)
                proc.send_signal(signal.SIGTERM)
                _, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertEqual(proc.returncode, 143, err)
            self.assertFalse(fx["lock"].exists())

    def test_document_launcher_respects_native_and_shell_mode(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-doc-mode-") as tmp:
            home = Path(tmp) / "home"
            (home / "app").mkdir(parents=True)
            write_executable(home / "launch.sh", '#!/bin/sh\necho "shell:$*"\n')
            write_executable(home / "app/weread-launcher", '#!/bin/sh\necho "native:$*"\n')

            nat = subprocess.run(
                ["sh", str(DOCUMENT_SH)],
                env={"WEREAD_HOME": str(home), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(nat.stdout.strip(), "native:--library")

            sh_mode = subprocess.run(
                ["sh", str(DOCUMENT_SH)],
                env={
                    "WEREAD_HOME": str(home),
                    "WEREAD_LAUNCHER_MODE": "shell",
                    "PATH": "/usr/bin:/bin",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(sh_mode.stdout.strip(), "shell:--library")

    def test_cover_sleep_keeps_display_owned_and_resumes_directly(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-cover-") as tmp:
            root = Path(tmp)
            fake_wm = subprocess.Popen(["sleep", "30"])
            self.addCleanup(lambda: (fake_wm.kill(), fake_wm.wait()))
            fx = self._make_fixture(root, cover_sleep=1, wm_pids=str(fake_wm.pid))
            fx["env"]["WEREAD_TEST_SKIP_DISPLAY_TAKEOVER"] = "1"
            events = root / "app-events.log"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib
{KIPC_V2_PRELUDE}
log = pathlib.Path("{events}")
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
_ipc_sock.sendall(encode_kipc(3, 0x2000, gen))
with log.open("a") as fp:
    fp.write("ready\\n")
smtype, sflags, sgen, scycle, _sp = recv_kipc()
assert smtype == 4 and sgen == gen
allow_cover = 1 if (sflags & 0x1000) else 0
with log.open("a") as fp:
    fp.write(f"cover_slept:{{scycle}}:{{allow_cover}}\\n")
_ipc_sock.sendall(encode_kipc(5, 0x0C00 if allow_cover else 0x0400, gen, scycle))
wmtype, _wf, wgen, wcycle, _wp = recv_kipc()
assert wmtype == 6 and wgen == gen and wcycle == scycle
_ipc_sock.sendall(encode_kipc(7, 0x0400, gen, wcycle))
with log.open("a") as fp:
    fp.write(f"cover_woke:{{wcycle}}\\n")
send_ordinary_exit(gen)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--detached"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if events.is_file() and "ready" in events.read_text():
                        break
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("goingToScreenSaver")
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if events.is_file() and "cover_slept:" in events.read_text():
                        break
                    time.sleep(0.02)
                time.sleep(0.1)
                fx["dbus"].emit_power_signal("outOfScreenSaver")
                _, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertEqual(proc.returncode, 0, err)
            self.assertFalse(fx["lock"].exists())
            ev = events.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any(l.startswith("cover_slept:1:1") for l in ev), ev)
            self.assertTrue(any(l.startswith("cover_woke:") for l in ev), ev)
            # Display stayed owned across cover sleep: no fg capture/align.
            tr = fx["trace"].read_text(encoding="utf-8").splitlines() if fx["trace"].is_file() else []
            self.assertFalse(any(l.startswith("fg:") for l in tr), tr)

    def test_cold_sleep_restarts_with_resume_mode(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-cold-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root, cover_sleep=0)
            fx["env"]["WEREAD_TEST_SUSPEND_TIMEOUT_MS"] = "300"
            gens = root / "gens.log"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib, time
{KIPC_V2_PRELUDE}
mode = os.environ["KINDLE_SUP_MODE"]
wait = os.environ["KINDLE_SUP_WAIT_DISPLAY"]
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
with open("{gens}", "a") as fp:
    fp.write(f"mode={{mode}} wait={{wait}}\\n")
if mode == "resume":
    send_ordinary_exit(gen)
    sys.exit(0)
time.sleep(30)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--detached"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if gens.is_file() and "mode=normal" in gens.read_text():
                        break
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("goingToScreenSaver")
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if fx["trace"].is_file() and "start:statusbar" in fx["trace"].read_text():
                        break
                    time.sleep(0.02)
                fx["dbus"].emit_power_signal("outOfScreenSaver")
                fx["dbus"].emit_power_signal("exitingScreenSaver")
                _, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertEqual(proc.returncode, 0, err)
            self.assertFalse(fx["lock"].exists())
            self.assertEqual(
                gens.read_text(encoding="utf-8").splitlines(),
                ["mode=normal wait=1", "mode=resume wait=0"],
            )

    def test_lock_exclusivity_and_frame_guard_crash_restore(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-crash-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            ready = root / "ready"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib, time
{KIPC_V2_PRELUDE}
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
pathlib.Path("{ready}").write_text("ok\\n")
time.sleep(30)
""",
            )
            proc = subprocess.Popen(
                [str(self.bin), "--detached"],
                env=fx["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while not ready.is_file() and time.monotonic() < deadline:
                    time.sleep(0.02)
                # Second instance must exit cleanly without touching the live lock.
                dup = subprocess.run(
                    [str(self.bin), "--detached"],
                    env=fx["env"],
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(dup.returncode, 0)
                self.assertTrue(fx["lock"].is_dir())
                # Kill frame-guard to verify crash detection and full display restore.
                fg_rec = (fx["lock"] / "frame-guard-window").read_text().strip()
                fg_pid = int(fg_rec.split(":")[1])
                os.kill(fg_pid, signal.SIGKILL)
                _, err = proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)
            self.assertFalse(fx["lock"].exists())
            tr = fx["trace"].read_text(encoding="utf-8").splitlines()
            self.assertEqual(tr[-2:], ["start:statusbar", "xrefresh"])

    def test_inprocess_snapshot_maps_scribe_landscape_and_y8inv_without_helper_binary(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-inproc-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root, cover_sleep=1)
            self.assertFalse((fx["app"] / "weread-native-query").exists())
            fx["dbus"].epdc_mode = "Y8INV"
            fx["dbus"].accelerometer = "L"  # Scribe L -> U
            fx["env"]["WEREAD_TEST_FB_ROTATE"] = "2"
            report = root / "snap.json"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import json, pathlib
{KIPC_V2_PRELUDE}
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
pathlib.Path("{report}").write_text(json.dumps({{
    "epdc": EPDC_NAMES[flags & 0x0003],
    "portrait": (flags & 0x001C) >> 2,
    "rot": (flags & 0x0060) >> 5,
}}))
send_ordinary_exit(gen)
""",
            )
            proc = subprocess.run(
                [str(self.bin), "--detached"],
                env=fx["env"],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            info = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(info["epdc"], "Y8INV")

    def test_native_wifi_settings_handoff_and_return_cycle(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-wifi-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            xwin_state = root / "xwin-state.txt"
            xwin_state.write_text("baseline", encoding="utf-8")
            write_executable(
                fx["bin"] / "lipc-set-prop",
                f"""#!/usr/bin/python3 -I
import pathlib, sys
with open("{fx['trace']}", "a") as tf:
    tf.write("lipc-set:" + " ".join(sys.argv[1:]) + "\\n")
pathlib.Path("{xwin_state}").write_text("open", encoding="utf-8")
""",
            )
            xwin_count = root / "xwin-open-count.txt"
            write_executable(
                fx["bin"] / "xwininfo",
                f"""#!/usr/bin/python3 -I
import pathlib
st = pathlib.Path("{xwin_state}").read_text().strip()
print('0x100 "L:A_N:application_ID:com.lab126.booklet.home": MapState=IsViewable')
if st == "open":
    cnt_p = pathlib.Path("{xwin_count}")
    c = int(cnt_p.read_text()) if cnt_p.is_file() else 0
    cnt_p.write_text(str(c + 1))
    print('0x200 "L:D_N:dialog_ID:pillow-wifi-wizard-dialog": MapState=IsViewable')
    if c >= 1:
        pathlib.Path("{xwin_state}").write_text("closed", encoding="utf-8")
""",
            )
            gens = root / "wifi-gens.log"
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
import pathlib
{KIPC_V2_PRELUDE}
lock = pathlib.Path(os.environ["KINDLE_SUP_DIR"])
tok = os.environ["KINDLE_SUP_NONCE"]
mode = os.environ["KINDLE_SUP_MODE"]
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
with open("{gens}", "a") as fp:
    fp.write(f"gen={{gen}} mode={{mode}} ret={{os.environ.get('WEREAD_NATIVE_RETURN')}} res={{os.environ.get('WEREAD_NATIVE_RETURN_RESULT')}}\\n")
if gen == 1:
    (lock / "native-wifi-request").write_text(f"{{gen}} {{tok}}\\n")
    sys.exit(0)
send_ordinary_exit(gen)
""",
            )
            proc = subprocess.run(
                [str(self.bin), "--detached"],
                env=fx["env"],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertFalse(fx["lock"].exists())
            self.assertEqual(
                gens.read_text(encoding="utf-8").splitlines(),
                [
                    "gen=1 mode=normal ret=None res=None",
                    "gen=2 mode=native-return ret=1 res=closed",
                ],
            )
            tr = fx["trace"].read_text(encoding="utf-8")
            self.assertIn("wifi_wizard_dialog", tr)

    def test_statusbar_stop_waiting_skips_stop_and_start(self) -> None:
        with tempfile.TemporaryDirectory(prefix="weread-sup-sbwait-") as tmp:
            root = Path(tmp)
            fx = self._make_fixture(root)
            write_executable(
                fx["bin"] / "status",
                f'#!/bin/sh\necho "status:$*" >>"{fx["trace"]}"\necho "statusbar stop/waiting"\n',
            )
            write_executable(
                fx["app"] / "weread",
                f"""#!/usr/bin/python3 -I
{KIPC_V2_PRELUDE}
mtype, flags, gen, _c, _p = recv_kipc()
assert mtype == 1
if flags & 0x4000:
    dmtype, _df, dgen, _dc, _dp = recv_kipc()
    assert dmtype == 2 and dgen == gen
send_ordinary_exit(gen)
""",
            )
            proc = subprocess.run(
                [str(self.bin), "--detached"],
                env=fx["env"],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertFalse(fx["lock"].exists())
            self.assertEqual(
                fx["trace"].read_text(encoding="utf-8").splitlines(),
                ["status:statusbar", "xrefresh"],
            )


if __name__ == "__main__":
    unittest.main()
