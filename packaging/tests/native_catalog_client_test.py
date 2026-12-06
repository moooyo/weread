"""Validate the bounded catalog client against an isolated loopback service."""

import copy
import ctypes
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

REPO_ROOT = Path(__file__).resolve().parents[2]
SOURCE = REPO_ROOT / "third_party/kindle-dev-kit/c/catalog_client"
IDENTITY = "00000000-0000-4000-8000-000000000001"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        server = self.server
        length = int(self.headers["Content-Length"])
        request = json.loads(self.rfile.read(length))
        server.requests.append((self.path, request))
        server.headers_valid &= self.headers.get("AuthToken") == "test-session-token"
        if server.scenario == "timeout":
            time.sleep(1.0)
        if self.path == "/query":
            entries = [copy.deepcopy(server.entry)]
            if server.scenario == "duplicate": entries *= 2
            if server.scenario == "missing": entries = []
            if server.scenario == "readback" and any(p == "/change" for p, _ in server.requests):
                entries[0]["uuid"] = "00000000-0000-4000-8000-000000000002"
            response = {"type": "QueryResponse", "values": entries}
        elif self.path == "/change":
            update = request["commands"][0]["update"]
            server.update_shape_valid &= (
                set(request).issubset({"type", "commands", "noNotify"})
                and {"type", "commands"}.issubset(request)
                and len(request["commands"]) == 1
                and set(update) == {"uuid", "lastAccess", "percentFinished"}
                and update["uuid"] == IDENTITY
                and update["percentFinished"] == 0
            )
            if server.scenario != "rejected":
                server.entry["lastAccess"] = update["lastAccess"]
            response = {"type": "ChangeResponse", "ok": server.scenario != "rejected", "changes": 1}
        else:
            self.send_error(404)
            return
        data = json.dumps(response).encode()
        if server.scenario == "trailing": data += b" {}"
        if server.scenario == "oversize": data = b" " * 40000
        status = 503 if server.scenario == "unavailable" else 200
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data) + (1 if server.scenario == "short-body" else 0)))
        if server.scenario == "duplicate-length": self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


CJSON_SHIM = r'''
#include <ctype.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

typedef enum { J_NULL, J_BOOL, J_NUM, J_STR, J_ARR, J_OBJ } jtype;
typedef struct cJSON {
    jtype type;
    int bval;
    double nval;
    char *sval;
    char *key;
    struct cJSON *child;
    struct cJSON *next;
} cJSON;

static void skip_ws(const char **p) {
    while (**p == ' ' || **p == '\t' || **p == '\r' || **p == '\n') (*p)++;
}

void cJSON_Delete(cJSON *item) {
    while (item) {
        cJSON *next = item->next;
        cJSON_Delete(item->child);
        free(item->sval);
        free(item->key);
        free(item);
        item = next;
    }
}

static char *parse_str(const char **p) {
    if (**p != '"') return NULL;
    (*p)++;
    size_t cap = 32, len = 0;
    char *out = malloc(cap);
    if (!out) return NULL;
    while (**p && **p != '"') {
        char c = *(*p)++;
        if (c == '\\') {
            c = *(*p)++;
            if (!c) { free(out); return NULL; }
            if (c == 'n') c = '\n';
            else if (c == 'r') c = '\r';
            else if (c == 't') c = '\t';
            else if (c == 'b') c = '\b';
            else if (c == 'f') c = '\f';
            else if (c != '"' && c != '\\' && c != '/') { free(out); return NULL; }
        }
        if (len + 2 > cap) {
            cap *= 2;
            char *tmp = realloc(out, cap);
            if (!tmp) { free(out); return NULL; }
            out = tmp;
        }
        out[len++] = c;
    }
    if (**p != '"') { free(out); return NULL; }
    (*p)++;
    out[len] = '\0';
    return out;
}

static cJSON *parse_val(const char **p, int depth);

static cJSON *parse_arr(const char **p, int depth) {
    (*p)++;
    cJSON *node = calloc(1, sizeof(cJSON));
    if (!node) return NULL;
    node->type = J_ARR;
    skip_ws(p);
    if (**p == ']') { (*p)++; return node; }
    cJSON **tail = &node->child;
    for (;;) {
        skip_ws(p);
        cJSON *el = parse_val(p, depth + 1);
        if (!el) { cJSON_Delete(node); return NULL; }
        *tail = el;
        tail = &el->next;
        skip_ws(p);
        if (**p == ',') { (*p)++; continue; }
        if (**p == ']') { (*p)++; return node; }
        cJSON_Delete(node);
        return NULL;
    }
}

static cJSON *parse_obj(const char **p, int depth) {
    (*p)++;
    cJSON *node = calloc(1, sizeof(cJSON));
    if (!node) return NULL;
    node->type = J_OBJ;
    skip_ws(p);
    if (**p == '}') { (*p)++; return node; }
    cJSON **tail = &node->child;
    for (;;) {
        skip_ws(p);
        char *key = parse_str(p);
        if (!key) { cJSON_Delete(node); return NULL; }
        skip_ws(p);
        if (**p != ':') { free(key); cJSON_Delete(node); return NULL; }
        (*p)++;
        skip_ws(p);
        cJSON *val = parse_val(p, depth + 1);
        if (!val) { free(key); cJSON_Delete(node); return NULL; }
        val->key = key;
        *tail = val;
        tail = &val->next;
        skip_ws(p);
        if (**p == ',') { (*p)++; continue; }
        if (**p == '}') { (*p)++; return node; }
        cJSON_Delete(node);
        return NULL;
    }
}

static cJSON *parse_val(const char **p, int depth) {
    if (depth > 32) return NULL;
    skip_ws(p);
    if (**p == '{') return parse_obj(p, depth);
    if (**p == '[') return parse_arr(p, depth);
    if (**p == '"') {
        char *s = parse_str(p);
        if (!s) return NULL;
        cJSON *n = calloc(1, sizeof(cJSON));
        if (!n) { free(s); return NULL; }
        n->type = J_STR; n->sval = s;
        return n;
    }
    if (strncmp(*p, "true", 4) == 0) {
        *p += 4;
        cJSON *n = calloc(1, sizeof(cJSON));
        if (n) { n->type = J_BOOL; n->bval = 1; }
        return n;
    }
    if (strncmp(*p, "false", 5) == 0) {
        *p += 5;
        cJSON *n = calloc(1, sizeof(cJSON));
        if (n) { n->type = J_BOOL; n->bval = 0; }
        return n;
    }
    if (strncmp(*p, "null", 4) == 0) {
        *p += 4;
        cJSON *n = calloc(1, sizeof(cJSON));
        if (n) n->type = J_NULL;
        return n;
    }
    if (**p == '-' || isdigit((unsigned char)**p)) {
        char *end = NULL;
        double v = strtod(*p, &end);
        if (!end || end == *p) return NULL;
        *p = end;
        cJSON *n = calloc(1, sizeof(cJSON));
        if (n) { n->type = J_NUM; n->nval = v; }
        return n;
    }
    return NULL;
}

cJSON *cJSON_ParseWithOpts(const char *value, const char **return_parse_end, int require_null_terminated) {
    if (!value) return NULL;
    const char *p = value;
    cJSON *root = parse_val(&p, 0);
    if (!root) return NULL;
    skip_ws(&p);
    if (require_null_terminated && *p != '\0') { cJSON_Delete(root); return NULL; }
    if (return_parse_end) *return_parse_end = p;
    return root;
}

cJSON *cJSON_GetObjectItemCaseSensitive(const cJSON *object, const char *string) {
    if (!object || object->type != J_OBJ || !string) return NULL;
    for (cJSON *c = object->child; c; c = c->next) {
        if (c->key && strcmp(c->key, string) == 0) return c;
    }
    return NULL;
}

int cJSON_GetArraySize(const cJSON *array) {
    if (!array || array->type != J_ARR) return 0;
    int n = 0;
    for (cJSON *c = array->child; c; c = c->next) n++;
    return n;
}

cJSON *cJSON_GetArrayItem(const cJSON *array, int index) {
    if (!array || array->type != J_ARR || index < 0) return NULL;
    cJSON *c = array->child;
    while (c && index-- > 0) c = c->next;
    return c;
}

char *cJSON_GetStringValue(const cJSON *item) {
    return (item && item->type == J_STR) ? item->sval : NULL;
}

double cJSON_GetNumberValue(const cJSON *item) {
    return (item && item->type == J_NUM) ? item->nval : NAN;
}

int cJSON_IsObject(const cJSON *item) { return item && item->type == J_OBJ; }
int cJSON_IsArray(const cJSON *item) { return item && item->type == J_ARR; }
int cJSON_IsTrue(const cJSON *item) { return item && item->type == J_BOOL && item->bval; }
'''


@unittest.skipUnless(sys.platform.startswith("linux"), "Run only through ssh test-env")
class CatalogClientTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temporary = tempfile.TemporaryDirectory(prefix="weread-catalog-client-")
        cls.root = Path(cls.temporary.name)
        cls.document = cls.root / "weread.sh"
        cls.binary = cls.root / "client"
        cls.library = cls.root / "token.so"
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        source = cls.root / "token.c"
        source.write_text('#include <stdlib.h>\n#include <unistd.h>\nchar *get_lab126_session_token(void){if(getenv("TEST_TOKEN_HANG"))sleep(10);char *v=getenv("TEST_TOKEN");return v?v:"test-session-token";}\n')
        common = ["cc", "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"]
        subprocess.run([*common, "-fPIC", "-shared", str(source), "-o", str(cls.library)], check=True)
        defines = [
            "-DKINDLE_CATALOG_DOCUMENT_PATH=" + json.dumps(str(cls.document)),
            "-DCATALOG_UTILS_LIBRARY=" + json.dumps(str(cls.library)),
            "-DCATALOG_PORT=" + str(cls.server.server_port),
        ]
        try:
            ctypes.CDLL("libcjson.so.1")
        except OSError:
            cjson_source = cls.root / "cjson.c"
            cjson_library = cls.root / "cjson.so"
            cjson_source.write_text(CJSON_SHIM, encoding="utf-8")
            subprocess.run([*common, "-fPIC", "-shared", str(cjson_source), "-o", str(cjson_library)], check=True)
            defines.append("-DCATALOG_JSON_LIBRARY=" + json.dumps(str(cjson_library)))
        subprocess.run([*common, *defines,
                        str(SOURCE / "kindle_catalog_client.c"), "-ldl", "-o", str(cls.binary)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.temporary.cleanup()

    def setUp(self):
        if self.document.is_symlink(): self.document.unlink()
        self.document.write_text("#!/bin/sh\n# Catalog client fixture\nexit 0\n")
        os.utime(self.document, (30, 30))
        self.server.entry = {
            "uuid": IDENTITY, "location": str(self.document), "mimeType": "text/x-shellscript",
            "modificationTime": 30, "contentSize": self.document.stat().st_size,
            "lastAccess": 20, "displayTags": [],
        }
        self.server.requests = []
        self.server.scenario = "normal"
        self.server.headers_valid = True
        self.server.update_shape_valid = True

    def execute(self, operation="--touch", success=True, environment=None):
        result = subprocess.run([str(self.binary), operation], capture_output=True, text=True,
                                timeout=3, env=environment)
        output = json.loads(result.stdout)
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        self.assertEqual(output["success"], success)
        self.assertNotIn("test-session-token", result.stdout + result.stderr)
        self.assertNotIn(IDENTITY, result.stdout + result.stderr)
        self.assertTrue(self.server.headers_valid)
        self.assertTrue(self.server.update_shape_valid)
        return output

    def assert_no_change(self):
        self.assertNotIn("/change", [path for path, _ in self.server.requests])

    def test_probe_is_read_only(self):
        self.execute("--probe")
        self.assert_no_change()

    def test_embedded_cover_document_fits_the_fixed_client_budget(self):
        document = REPO_ROOT / "packaging/kindle/document-launcher.sh"
        payload = document.read_bytes()
        self.assertGreater(len(payload), 4096)
        self.assertLessEqual(len(payload), 65536)
        self.document.write_bytes(payload)
        os.utime(self.document, (30, 30))
        self.server.entry["contentSize"] = len(payload)
        self.execute("--touch-quiet")
        self.assertEqual(self.document.read_bytes(), payload)
        self.assertEqual(self.document.stat().st_mtime, 30)

    def test_oversized_document_is_rejected_before_catalog_access(self):
        self.document.write_bytes(b"x" * 65537)
        os.utime(self.document, (30, 30))
        self.server.entry["contentSize"] = self.document.stat().st_size
        self.execute(success=False)
        self.assertEqual(self.server.requests, [])

    def test_notification_preserves_the_original_access_time(self):
        self.execute("--notify")
        self.assertEqual(self.server.entry["lastAccess"], 20)
        request = next(body for path, body in self.server.requests if path == "/change")
        self.assertNotIn("noNotify", request)

    def test_launcher_notification_has_a_fixed_bounded_record(self):
        result = subprocess.run([str(self.binary), "--notify-protocol"], capture_output=True, timeout=3)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"NOTIFIED\n")
        self.assertEqual(self.server.entry["lastAccess"], 20)

    def test_quiet_diagnostic_only_changes_notification_flag(self):
        self.execute("--touch-quiet")
        request = next(body for path, body in self.server.requests if path == "/change")
        self.assertIs(request["noNotify"], True)
        self.assertGreater(self.server.entry["lastAccess"], 20)
        self.assertEqual(self.document.stat().st_mtime, 30)

    def test_touch_updates_only_recent_access_and_checks_readback(self):
        self.execute()
        self.assertEqual([p for p, _ in self.server.requests], ["/query", "/change", "/query"])
        self.assertEqual(self.document.stat().st_mtime, 30)
        self.assertGreater(self.server.entry["lastAccess"], 20)
        request = next(body for path, body in self.server.requests if path == "/change")
        self.assertNotIn("noNotify", request)

    def test_duplicate_identity_is_rejected(self):
        self.server.scenario = "duplicate"
        self.execute(success=False)
        self.assert_no_change()

    def test_missing_identity_is_rejected(self):
        self.server.scenario = "missing"
        self.execute(success=False)
        self.assert_no_change()

    def test_mismatched_entry_or_file_is_rejected(self):
        for field, value in [("location", "/unrelated.sh"), ("mimeType", "application/pdf"),
                             ("uuid", "invalid"), ("modificationTime", 31), ("contentSize", 1),
                             ("lastAccess", "not-a-number")]:
            with self.subTest(field=field):
                original = self.server.entry[field]
                self.server.entry[field] = value
                self.execute(success=False)
                self.assert_no_change()
                self.server.entry[field] = original

    def test_new_tag_retains_legacy_first_open_behavior(self):
        self.server.entry["displayTags"] = ["NEW"]
        self.execute(success=False)
        self.assert_no_change()

    def test_failed_acknowledgement_is_not_success(self):
        self.server.scenario = "rejected"
        self.execute(success=False)

    def test_changed_identity_at_readback_is_not_success(self):
        self.server.scenario = "readback"
        self.execute(success=False)

    def test_unavailable_service_preserves_existing_entry(self):
        self.server.scenario = "unavailable"
        self.execute(success=False)
        self.assert_no_change()

    def test_malformed_http_or_json_is_rejected(self):
        for scenario in ["trailing", "short-body", "duplicate-length", "oversize"]:
            with self.subTest(scenario=scenario):
                self.server.scenario = scenario
                self.execute(success=False)
                self.assert_no_change()

    def test_slow_service_obeys_whole_operation_deadline(self):
        self.server.scenario = "timeout"
        started = time.monotonic()
        self.execute(success=False)
        self.assertLess(time.monotonic() - started, 1.5)
        self.assert_no_change()
        time.sleep(0.3)

    def test_token_header_injection_is_rejected(self):
        self.execute(success=False, environment=dict(os.environ, TEST_TOKEN="bad\r\nheader"))
        self.assertEqual(self.server.requests, [])

    def test_alarm_bounds_a_blocked_firmware_token_reader(self):
        started = time.monotonic()
        result = subprocess.run([str(self.binary), "--probe"], capture_output=True,
                                env=dict(os.environ, TEST_TOKEN_HANG="1"), timeout=3)
        self.assertEqual(result.returncode, -signal.SIGALRM)
        self.assertLess(time.monotonic() - started, 2.8)
        self.assertEqual(self.server.requests, [])

    def test_symlink_document_is_rejected(self):
        target = self.root / "other.sh"
        target.write_bytes(self.document.read_bytes())
        self.document.unlink()
        self.document.symlink_to(target)
        self.execute(success=False)
        self.assert_no_change()


if __name__ == "__main__":
    unittest.main(verbosity=2)
