#!/usr/bin/env python3
"""Exercise the single-process portrait calibration helper against host mocks."""

from pathlib import Path
import os
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import unittest

SOURCE = Path(__file__).resolve().parents[1] / "kindle/native_query.c"
DBUS_DIR = Path(__file__).resolve().parents[2] / "third_party/kindle-dev-kit/c/dbus_lipc"
DBUS_SOURCE = DBUS_DIR / "kindle_dbus.c"
NQ_DIR = Path(__file__).resolve().parents[2] / "third_party/kindle-dev-kit/c/native_query"
NQ_SOURCE = NQ_DIR / "kindle_native_query.c"
EVDEV_SOURCE = NQ_DIR / "kindle_evdev_probe.c"
SNAPSHOT_SOURCE = NQ_DIR / "kindle_startup_snapshot.c"
MOCK = r'''
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static int handle;
static int power_call = 0;
static int accel_call = 0;
static void record(const char *text) {
    const char *path = getenv("WEREAD_TEST_TRACE");
    if (!path || !*path) return;
    FILE *file = fopen(path, "a");
    if (file) { fprintf(file, "%s\n", text); fclose(file); }
}
static const char *nth_token(const char *spec, int idx, char *buf, size_t cap) {
    if (!spec || !*spec) return NULL;
    int cur = 0;
    const char *p = spec;
    while (*p) {
        const char *comma = strchr(p, ',');
        size_t len = comma ? (size_t)(comma - p) : strlen(p);
        if (cur == idx) {
            if (len >= cap) len = cap - 1;
            memcpy(buf, p, len);
            buf[len] = '\0';
            return buf;
        }
        if (!comma) break;
        p = comma + 1;
        ++cur;
    }
    return NULL;
}
void *LipcOpenNoName(void) {
    record("open");
    return getenv("WEREAD_TEST_NO_CONNECTION") ? NULL : &handle;
}
void LipcClose(void *value) { (void)value; record("close"); }
int LipcGetStringProperty(void *value, const char *service, const char *name, char **output) {
    (void)value;
    char row[128]; snprintf(row, sizeof(row), "%s:%s", service, name); record(row);
    const char *mode = getenv("WEREAD_TEST_MODE");
    if (mode && !strcmp(mode, "null")) { *output = NULL; return 0; }
    if (mode && !strcmp(mode, "long")) {
        *output = malloc(130); memset(*output, 'x', 129); (*output)[129] = 0;
        return 0;
    }
    if (mode && !strcmp(mode, "reject")) {
        *output = strdup("ignored");
        return 1;
    }
    /* Optional hook: mutate sysfs between first and second accelerometer read. */
    const char *mutate = getenv("WEREAD_TEST_MUTATE_ON_ACCEL1");
    if (mutate && !strcmp(name, "accelerometer") && accel_call == 0) {
        FILE *f = fopen(mutate, "w");
        if (f) { fprintf(f, "mutated_device\n"); fclose(f); }
    }
    char buf[128];
    if (!strcmp(service, "com.lab126.blanket") && !strcmp(name, "load")) {
        const char *val = getenv("WEREAD_TEST_BLANKET_LOAD");
        if (val && !strcmp(val, "__FAIL__")) { *output = NULL; return 1; }
        *output = strdup(val ? val : "splash screensaver");
        return 0;
    }
    if (!strcmp(service, "com.lab126.winmgr") && !strcmp(name, "epdcMode")) {
        const char *val = getenv("WEREAD_TEST_EPDC_MODE");
        if (val && !strcmp(val, "__FAIL__")) { *output = NULL; return 1; }
        *output = strdup(val ? val : "Y8");
        return 0;
    }
    if (!strcmp(name, "state")) {
        const char *tok = nth_token(getenv("WEREAD_TEST_POWER_SEQ"), power_call++, buf, sizeof(buf));
        *output = strdup(tok ? tok : "active");
        return 0;
    }
    const char *tok = nth_token(getenv("WEREAD_TEST_ACCEL_SEQ"), accel_call++, buf, sizeof(buf));
    *output = strdup(tok ? tok : "U");
    return 0;
}
void LipcFreeString(char *value) { record("free"); free(value); }
'''


class NativeQueryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="weread-native-query-test-")
        cls.addClassCleanup(cls.temporary.cleanup)
        cls.root = Path(cls.temporary.name)
        source = cls.root / "library.c"
        source.write_text(MOCK)
        cls.library = cls.root / "libquery-fixture.so"
        subprocess.run(
            ["cc", "-std=c11", "-D_GNU_SOURCE", "-O2", "-Wall", "-Wextra", "-Werror",
             "-shared", "-fPIC", str(source), "-o", str(cls.library)],
            check=True,
        )
        cls.worker = cls.root / "worker"
        cls.missing = cls.root / "missing-library-worker"
        for output, library in [(cls.worker, cls.library), (cls.missing, cls.root / "absent.so")]:
            subprocess.run(
                ["cc", "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror",
                 "-DWEREAD_QUERY_TEST_FIXTURE=1",
                 f'-DWEREAD_QUERY_TEST_LIBRARY="{library}"',
                 "-I", str(DBUS_DIR),
                 "-I", str(NQ_DIR),
                 str(SOURCE), str(DBUS_SOURCE), str(NQ_SOURCE), str(EVDEV_SOURCE), str(SNAPSHOT_SOURCE), "-ldl", "-o", str(output)],
                check=True,
            )

    def setUp(self):
        self.case_dir = self.root / self.id().split(".")[-1]
        if self.case_dir.exists():
            shutil.rmtree(self.case_dir)
        self.case_dir.mkdir()
        self.dev_dir = self.case_dir / "dev_input"
        self.sys_dir = self.case_dir / "sys_input"
        self.dev_dir.mkdir()
        self.sys_dir.mkdir()
        self.trace = self.case_dir / "lipc.log"
        self.sensor_trace = self.case_dir / "sensor.log"
        self.fb_seq = self.case_dir / "fb_rotate.txt"
        self.fb_seq.write_text("3\n3\n")
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("WEREAD_TEST_")}
        self.env.update(
            WEREAD_TEST_TRACE=str(self.trace),
            WEREAD_TEST_SENSOR_TRACE=str(self.sensor_trace),
            WEREAD_TEST_DEV_INPUT=str(self.dev_dir),
            WEREAD_TEST_SYSFS_INPUT=str(self.sys_dir),
            WEREAD_TEST_EVDEV_MOCK="1",
            WEREAD_TEST_FB_ROTATE_FILE=str(self.fb_seq),
        )

    def add_event(self, index, ev_hex, abs_hex, name, sysfs_name=None, sysfs_dev=None, with_sysfs=True):
        dev_node = self.dev_dir / f"event{index}"
        dev_node.write_text(f"{ev_hex} {abs_hex} {name}\n")
        if with_sysfs:
            sdir = self.sys_dir / f"event{index}"
            (sdir / "device").mkdir(parents=True, exist_ok=True)
            (sdir / "dev").write_text(sysfs_dev if sysfs_dev is not None else f"13:{64 + index}\n")
            (sdir / "device" / "name").write_text(f"{sysfs_name if sysfs_name is not None else name}\n")

    def run_calibrator(self, args=None, binary=None, **extra_env):
        cmd = [str(binary or self.worker)] + (["--calibrate-portrait", "--device", "scribe"] if args is None else args)
        return subprocess.run(cmd, capture_output=True, env=self.env | extra_env, timeout=7)

    def lipc_records(self):
        return self.trace.read_text().splitlines() if self.trace.exists() else []

    def sensor_records(self):
        return self.sensor_trace.read_text().splitlines() if self.sensor_trace.exists() else []

    def test_scribe_fast_path_opens_and_closes_sensor_only_once(self):
        self.add_event(0, "3", "0", "gpio-keys")
        self.add_event(3, "8", "1000000", "bma4xy_feature")
        result = self.run_calibrator(WEREAD_TEST_ACCEL_SEQ="L,L")
        self.assertEqual((result.returncode, result.stdout), (0, b"U:3\n"))
        # Single LIPC connection, 4 exact read-only queries, 4 frees, 1 close.
        self.assertEqual(self.lipc_records().count("open"), 1)
        self.assertEqual(self.lipc_records().count("close"), 1)
        self.assertEqual(self.lipc_records().count("free"), 4)
        self.assertEqual(
            [row for row in self.lipc_records() if row.startswith("com.")],
            ["com.lab126.powerd:state", "com.lab126.winmgr:accelerometer",
             "com.lab126.winmgr:accelerometer", "com.lab126.powerd:state"],
        )
        # Sensor opened ONCE, reverified without closing, closed ONCE at exit.
        self.assertEqual(self.sensor_records(), [
            "open_event",
            "fast_path_accepted",
            "reverify_fast_path_ok",
            "close_event",
        ])

    def test_scribe_and_non_scribe_direction_mapping(self):
        self.add_event(1, "8", "1000000", "KX132 accelerometer")
        for device, accel, expected in [
            ("scribe", "U,U", (0, b"U:3\n")),
            ("scribe", "D,D", (0, b"D:3\n")),
            ("scribe", "L,L", (0, b"U:3\n")),
            ("scribe", "R,R", (0, b"D:3\n")),
            ("pw6", "U,U", (0, b"U:3\n")),
            ("pw6", "D,D", (0, b"D:3\n")),
            ("pw6", "L,L", (1, b"")),
            ("pw6", "R,R", (1, b"")),
            ("pw5", "L,L", (1, b"")),
            ("scribe2025", "R,R", (1, b"")),
        ]:
            with self.subTest(device=device, accel=accel):
                result = self.run_calibrator(
                    ["--calibrate-portrait", "--device", device],
                    WEREAD_TEST_ACCEL_SEQ=accel,
                )
                self.assertEqual((result.returncode, result.stdout), expected)

    def test_fixed_device_without_sensor_skips_accelerometer_queries(self):
        self.add_event(0, "3", "0", "gpio-keys")
        self.fb_seq.write_text("1\n1\n")
        result = self.run_calibrator(["--calibrate-portrait", "--device", "pw6"])
        self.assertEqual((result.returncode, result.stdout), (0, b"FIXED:1\n"))
        self.assertEqual(
            [row for row in self.lipc_records() if row.startswith("com.")],
            ["com.lab126.powerd:state", "com.lab126.powerd:state"],
        )
        self.assertEqual(self.lipc_records().count("free"), 2)

    def test_topology_change_between_samples_is_rejected_and_closes_sensor(self):
        self.add_event(0, "3", "0", "gpio-keys")
        self.add_event(2, "8", "1000000", "bma4xy_feature")
        target = self.sys_dir / "event0" / "device" / "name"
        result = self.run_calibrator(
            WEREAD_TEST_ACCEL_SEQ="U,U",
            WEREAD_TEST_MUTATE_ON_ACCEL1=str(target),
        )
        self.assertEqual((result.returncode, result.stdout), (1, b""))
        self.assertEqual(self.sensor_records().count("open_event"), 1)
        self.assertEqual(self.sensor_records().count("close_event"), 1)

    def test_missing_sysfs_falls_back_to_descriptor_scan_and_still_reuses_sensor(self):
        self.add_event(0, "3", "0", "gpio-keys", with_sysfs=False)
        self.add_event(4, "8", "1000000", "bma4xy_feature", with_sysfs=False)
        result = self.run_calibrator(WEREAD_TEST_ACCEL_SEQ="D,D")
        self.assertEqual((result.returncode, result.stdout), (0, b"D:3\n"))
        self.assertIn("descriptor_fallback", self.sensor_records())
        self.assertEqual(
            self.sensor_records().count("open_event"),
            self.sensor_records().count("close_event"),
        )

    def test_multiple_trusted_sensors_are_rejected_as_ambiguous(self):
        self.add_event(1, "8", "1000000", "bma4xy_feature")
        self.add_event(2, "8", "1000000", "KX132 sensor")
        result = self.run_calibrator(WEREAD_TEST_ACCEL_SEQ="U,U")
        self.assertEqual((result.returncode, result.stdout), (1, b""))
        self.assertEqual(
            self.sensor_records().count("open_event"),
            self.sensor_records().count("close_event"),
        )

    def test_mismatched_direction_rotation_or_inactive_power_is_rejected(self):
        self.add_event(1, "8", "1000000", "bma4xy_feature")
        cases = [
            ("direction_drift", {"WEREAD_TEST_ACCEL_SEQ": "U,D"}, "3\n3\n"),
            ("rotation_drift", {"WEREAD_TEST_ACCEL_SEQ": "U,U"}, "3\n1\n"),
            ("rotation_oob", {"WEREAD_TEST_ACCEL_SEQ": "U,U"}, "4\n4\n"),
            ("power_before", {"WEREAD_TEST_POWER_SEQ": "screenSaver,active"}, "3\n3\n"),
            ("power_after", {"WEREAD_TEST_POWER_SEQ": "active,readyToSuspend"}, "3\n3\n"),
            ("lipc_null", {"WEREAD_TEST_MODE": "null"}, "3\n3\n"),
            ("lipc_long", {"WEREAD_TEST_MODE": "long"}, "3\n3\n"),
            ("lipc_reject", {"WEREAD_TEST_MODE": "reject"}, "3\n3\n"),
        ]
        for label, extra, fb_text in cases:
            with self.subTest(label=label):
                self.fb_seq.write_text(fb_text)
                result = self.run_calibrator(**extra)
                self.assertEqual((result.returncode, result.stdout), (1, b""))

    def test_unavailable_library_or_initial_connection_exits_69_silently(self):
        missing = self.run_calibrator(binary=self.missing)
        denied = self.run_calibrator(WEREAD_TEST_NO_CONNECTION="1")
        for result in [missing, denied]:
            self.assertEqual((result.returncode, result.stdout), (69, b""))

    def test_invalid_arguments_exit_64_without_touching_lipc_or_sensors(self):
        for bad_args in [
            [],
            ["--session"],
            ["--calibrate-portrait"],
            ["--calibrate-portrait", "--device", "unknown"],
            ["com.lab126.powerd", "state"],
            ["--calibrate-portrait", "--device", "scribe", "--extra"],
            ["--startup-snapshot"],
            ["--startup-snapshot", "--device", "unknown"],
            ["--startup-snapshot", "--device", "scribe", "--with-cover-sleep", "--with-cover-sleep"],
            ["--startup-snapshot", "--device", "scribe", "--bogus"],
        ]:
            with self.subTest(args=bad_args):
                result = self.run_calibrator(args=bad_args)
                self.assertEqual((result.returncode, result.stdout), (64, b""))
                self.assertEqual(self.lipc_records(), [])
                self.assertEqual(self.sensor_records(), [])

    def add_proc(self, proc_root, pid, comm, state):
        pdir = proc_root / str(pid)
        pdir.mkdir(parents=True, exist_ok=True)
        (pdir / "stat").write_text(f"{pid} ({comm}) {state} 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 0 1 0 12345 0 0\n")

    def test_startup_snapshot_collects_wm_cover_epdc_and_portrait_in_one_session(self):
        proc_dir = self.case_dir / "proc"
        proc_dir.mkdir()
        self.add_proc(proc_dir, 4201, "awesome", "S")
        self.add_proc(proc_dir, 9999, "statusbar", "S")
        self.add_event(0, "3", "0", "gpio-keys")
        self.add_event(2, "8", "1000000", "bma4xy_feature")
        self.fb_seq.write_text("1\n1\n")
        result = self.run_calibrator(
            args=["--startup-snapshot", "--device", "scribe", "--with-cover-sleep", "--with-native-theme"],
            WEREAD_TEST_PROC_ROOT=str(proc_dir),
            WEREAD_TEST_BLANKET_LOAD="splash screensaver",
            WEREAD_TEST_EPDC_MODE="Y8INV",
            WEREAD_TEST_ACCEL_SEQ="D,D",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode(),
            "wm_state=running\nwm_pids=4201\ncover_sleep=1\nepdc=Y8INV\nportrait=D:1\n",
        )
        records = self.lipc_records()
        self.assertEqual(records.count("open"), 1)
        self.assertEqual(records.count("close"), 1)
        self.assertEqual(
            [row for row in records if row.startswith("com.")],
            [
                "com.lab126.blanket:load",
                "com.lab126.winmgr:epdcMode",
                "com.lab126.powerd:state",
                "com.lab126.winmgr:accelerometer",
                "com.lab126.winmgr:accelerometer",
                "com.lab126.powerd:state",
            ],
        )

    def test_startup_snapshot_skips_winmgr_when_awesome_is_stopped_and_rejects_ads(self):
        proc_dir = self.case_dir / "proc"
        proc_dir.mkdir()
        self.add_proc(proc_dir, 4201, "awesome", "T")
        result = self.run_calibrator(
            args=["--startup-snapshot", "--device", "scribe", "--with-cover-sleep", "--with-native-theme"],
            WEREAD_TEST_PROC_ROOT=str(proc_dir),
            WEREAD_TEST_BLANKET_LOAD="splash ad_screensaver",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode(),
            "wm_state=stopped\nwm_pids=4201\ncover_sleep=0\nepdc=skipped\nportrait=skipped\n",
        )
        self.assertEqual(
            [row for row in self.lipc_records() if row.startswith("com.")],
            ["com.lab126.blanket:load"],
        )

    def test_startup_snapshot_for_pw6_skips_native_theme_and_reports_cover_sleep(self):
        proc_dir = self.case_dir / "proc"
        proc_dir.mkdir()
        self.add_proc(proc_dir, 500, "awesome", "S")
        result = self.run_calibrator(
            args=["--startup-snapshot", "--device", "pw6", "--with-cover-sleep"],
            WEREAD_TEST_PROC_ROOT=str(proc_dir),
            WEREAD_TEST_BLANKET_LOAD="screensaver",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode(),
            "wm_state=running\nwm_pids=500\ncover_sleep=1\nepdc=skipped\nportrait=skipped\n",
        )
        self.assertEqual(
            [row for row in self.lipc_records() if row.startswith("com.")],
            ["com.lab126.blanket:load"],
        )

    @staticmethod
    def _dbus_pad(buf: bytearray, align: int) -> None:
        rem = len(buf) % align
        if rem:
            buf.extend(b"\x00" * (align - rem))

    @classmethod
    def _dbus_encode_reply(cls, msg_type: int, serial: int, reply_serial: int, body: bytes, signature: str = "") -> bytes:
        fields = bytearray()
        # REPLY_SERIAL (code 5, 'u')
        fields.extend(bytes([5, 1, ord("u"), 0]))
        cls._dbus_pad(fields, 4)
        fields.extend(struct.pack("<I", reply_serial))
        if signature:
            cls._dbus_pad(fields, 8)
            sig_bytes = signature.encode("ascii")
            fields.extend(bytes([8, 1, ord("g"), 0, len(sig_bytes)]) + sig_bytes + b"\x00")
        header = bytearray(struct.pack("<BBBBIII", ord("l"), msg_type, 0, 1, len(body), serial, len(fields)))
        header.extend(fields)
        cls._dbus_pad(header, 8)
        header.extend(body)
        return bytes(header)

    @classmethod
    def _dbus_encode_signal(cls, serial: int) -> bytes:
        fields = bytearray()
        path = b"/org/freedesktop/DBus"
        fields.extend(bytes([1, 1, ord("o"), 0]))
        cls._dbus_pad(fields, 4)
        fields.extend(struct.pack("<I", len(path)) + path + b"\x00")
        cls._dbus_pad(fields, 8)
        member = b"NameAcquired"
        fields.extend(bytes([3, 1, ord("s"), 0]))
        cls._dbus_pad(fields, 4)
        fields.extend(struct.pack("<I", len(member)) + member + b"\x00")
        body = struct.pack("<I", 4) + b":1.9\x00"
        header = bytearray(struct.pack("<BBBBIII", ord("l"), 4, 0, 1, len(body), serial, len(fields)))
        header.extend(fields)
        cls._dbus_pad(header, 8)
        header.extend(body)
        return bytes(header)

    @staticmethod
    def _dbus_lipc_body(status: int, value: str) -> bytes:
        raw = value.encode("utf-8")
        return struct.pack("<II", status, len(raw)) + raw + b"\x00"

    @staticmethod
    def _dbus_recv_exact(conn: socket.socket, n: int) -> bytes:
        chunks = bytearray()
        while len(chunks) < n:
            part = conn.recv(n - len(chunks))
            if not part:
                raise EOFError
            chunks.extend(part)
        return bytes(chunks)

    @classmethod
    def _dbus_parse_call(cls, conn: socket.socket):
        hdr = cls._dbus_recv_exact(conn, 16)
        endian, msg_type, _flags, version, body_len, serial, fields_len = struct.unpack("<BBBBIII", hdr)
        assert endian == ord("l") and msg_type == 1 and version == 1
        padded_fields = (fields_len + 7) & ~7
        payload = cls._dbus_recv_exact(conn, padded_fields + body_len)
        fields = payload[:fields_len]
        pos = 0
        parsed = {}
        while pos < fields_len:
            pos = (pos + 7) & ~7
            if pos >= fields_len:
                break
            code = fields[pos]
            sig_len = fields[pos + 1]
            sig = fields[pos + 2 : pos + 2 + sig_len].decode("ascii")
            pos += 3 + sig_len
            if sig in ("s", "o"):
                pos = (pos + 3) & ~3
                slen = struct.unpack_from("<I", fields, pos)[0]
                pos += 4
                parsed[code] = fields[pos : pos + slen].decode("utf-8")
                pos += slen + 1
            else:
                raise AssertionError(f"Unexpected header field signature: {sig}")
        return serial, parsed.get(6, ""), parsed.get(3, "")

    def start_mock_dbus_server(self, handler):
        sock_dir = Path(tempfile.mkdtemp(prefix="wrdbus-", dir="/tmp"))
        self.addCleanup(shutil.rmtree, sock_dir, True)
        sock_path = sock_dir / "bus"
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock_path))
        srv.listen(4)
        srv.settimeout(5.0)
        received = []
        errors = []

        def worker():
            try:
                conn, _ = srv.accept()
                conn.settimeout(5.0)
                with conn:
                    # Read SASL NUL + AUTH EXTERNAL <hex>\r\n
                    nul = self._dbus_recv_exact(conn, 1)
                    assert nul == b"\x00"
                    line = bytearray()
                    while not line.endswith(b"\r\n"):
                        line.extend(self._dbus_recv_exact(conn, 1))
                    expected_hex = str(os.geteuid()).encode("ascii").hex().encode("ascii")
                    assert line == b"AUTH EXTERNAL " + expected_hex + b"\r\n", line
                    conn.sendall(b"OK 0123456789abcdef\r\n")
                    begin = bytearray()
                    while not begin.endswith(b"\r\n"):
                        begin.extend(self._dbus_recv_exact(conn, 1))
                    assert begin == b"BEGIN\r\n", begin
                    handler(conn, received)
            except Exception as exc:
                errors.append(exc)
            finally:
                srv.close()

        thread = threading.Thread(target=worker, daemon=True)
        thread.start()
        return sock_path, received, errors, thread

    def test_direct_dbus_pipelined_startup_snapshot_handles_signals_and_reordered_replies(self):
        proc_dir = self.case_dir / "proc"
        proc_dir.mkdir()
        self.add_proc(proc_dir, 4201, "awesome", "S")
        self.add_event(0, "3", "0", "gpio-keys")
        self.add_event(2, "8", "1000000", "bma4xy_feature")
        self.fb_seq.write_text("3\n3\n")

        def handle(conn, received):
            # Connect handshake: BEGIN + Hello
            s_hello, d_hello, m_hello = self._dbus_parse_call(conn)
            received.append((d_hello, m_hello))
            conn.sendall(
                self._dbus_encode_signal(99)
                + self._dbus_encode_reply(2, 100, s_hello, struct.pack("<I", 4) + b":1.9\x00", "s")
            )
            # Batch 1: blanket:load + winmgr:epdcMode + powerd:state pipelined together
            batch1 = [self._dbus_parse_call(conn) for _ in range(3)]
            received.append([(d, m) for _s, d, m in batch1])
            s_blanket, s_epdc, s_power = [item[0] for item in batch1]
            # Interleave a NameAcquired signal and return Batch 1 replies out of order
            out = bytearray()
            out.extend(self._dbus_encode_signal(101))
            out.extend(self._dbus_encode_reply(2, 102, s_power, self._dbus_lipc_body(0, "active"), "us"))
            out.extend(self._dbus_encode_reply(2, 103, s_epdc, self._dbus_lipc_body(0, "Y8INV"), "us"))
            out.extend(self._dbus_encode_reply(2, 104, s_blanket, self._dbus_lipc_body(0, "screensaver usb"), "us"))
            conn.sendall(out)

            # Accelerometer #1, Accelerometer #2, Power #2
            for idx, reply_val in enumerate(["U", "U", "active"], start=200):
                serial, dest, member = self._dbus_parse_call(conn)
                received.append((dest, member))
                conn.sendall(self._dbus_encode_reply(2, idx, serial, self._dbus_lipc_body(0, reply_val), "us"))

        sock_path, received, errors, thread = self.start_mock_dbus_server(handle)
        result = self.run_calibrator(
            args=["--startup-snapshot", "--device", "scribe", "--with-cover-sleep", "--with-native-theme"],
            WEREAD_TEST_DBUS_SOCKET=str(sock_path),
            WEREAD_TEST_PROC_ROOT=str(proc_dir),
        )
        thread.join(timeout=5.0)
        self.assertEqual(errors, [])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode(),
            "wm_state=running\nwm_pids=4201\ncover_sleep=1\nepdc=Y8INV\nportrait=U:3\n",
        )
        # Mock liblipc must not have been touched at all on the direct D-Bus fast path.
        self.assertEqual(self.lipc_records(), [])
        self.assertEqual(
            received,
            [
                ("org.freedesktop.DBus", "Hello"),
                [
                    ("com.lab126.blanket", "getloadStr"),
                    ("com.lab126.winmgr", "getepdcModeStr"),
                    ("com.lab126.powerd", "getstateStr"),
                ],
                ("com.lab126.winmgr", "getaccelerometerStr"),
                ("com.lab126.winmgr", "getaccelerometerStr"),
                ("com.lab126.powerd", "getstateStr"),
            ],
        )

    def test_direct_dbus_rejects_oversized_and_error_replies_without_hanging(self):
        proc_dir = self.case_dir / "proc"
        proc_dir.mkdir()
        self.add_proc(proc_dir, 4201, "awesome", "S")

        def handle(conn, _received):
            s_hello, _d_hello, _m_hello = self._dbus_parse_call(conn)
            conn.sendall(self._dbus_encode_reply(2, 100, s_hello, struct.pack("<I", 4) + b":1.9\x00", "s"))
            batch1 = [self._dbus_parse_call(conn) for _ in range(3)]
            s_blanket, s_epdc, s_power = [item[0] for item in batch1]
            out = bytearray()
            # Oversized (>1024 byte max_len) reply for blanket:load must be drained and rejected cleanly.
            out.extend(self._dbus_encode_reply(2, 101, s_blanket, self._dbus_lipc_body(0, "x" * 2048), "us"))
            # D-Bus ERROR reply for epdcMode
            out.extend(self._dbus_encode_reply(3, 102, s_epdc, struct.pack("<I", 4) + b"fail\x00", "s"))
            # Non-zero LIPC status (2 = no such property) for powerd:state
            out.extend(self._dbus_encode_reply(2, 103, s_power, self._dbus_lipc_body(2, ""), "us"))
            conn.sendall(out)

        sock_path, _received, errors, thread = self.start_mock_dbus_server(handle)
        result = self.run_calibrator(
            args=["--startup-snapshot", "--device", "scribe", "--with-cover-sleep", "--with-native-theme"],
            WEREAD_TEST_DBUS_SOCKET=str(sock_path),
            WEREAD_TEST_PROC_ROOT=str(proc_dir),
        )
        thread.join(timeout=5.0)
        self.assertEqual(errors, [])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.decode(),
            "wm_state=running\nwm_pids=4201\ncover_sleep=0\nepdc=unavailable\nportrait=unavailable\n",
        )
        self.assertEqual(self.lipc_records(), [])


if __name__ == "__main__":
    unittest.main()
