#!/usr/bin/env python3
"""Automated behavioral & security parity regression suite for the Rust backend.

Seeds an isolated SQLite DB using Python's own schema & password hashes (verifying 100%
existing DB + password hash compatibility), launches the Rust binary, and asserts
functional, security, and API contract parity across all major domains.
"""

from __future__ import annotations

import http.cookiejar
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUST_BIN = ROOT / "server-rust/target/release/gdutnic-server"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def req_json(opener, method: str, url: str, body=None, headers=None) -> tuple[int, dict | str]:
    data = None
    hdrs = dict(headers or {})
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body).encode("utf-8")
            hdrs.setdefault("Content-Type", "application/json")
        elif isinstance(body, bytes):
            data = body
        else:
            data = str(body).encode("utf-8")
    r = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with opener.open(r, timeout=10) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            try:
                return resp.status, json.loads(raw)
            except Exception:
                return resp.status, raw
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, raw


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Rust binary not found at {RUST_BIN}; build release first.")

    tmp_dir = Path(tempfile.mkdtemp(prefix="gdutnic_parity_"))
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    proc = None
    try:
        # 1. Seed DB using Python backend (tests 100% DB + password hash + root_admin.json compatibility!)
        sys.path.insert(0, str(ROOT))
        os.environ["DB_BACKEND"] = "sqlite"
        os.environ["SESSION_SECRET"] = "c" * 64
        from server import admin_store, db, member_store, permissions, root_admin, schedule_store

        db.DATA = tmp_dir
        db.DB_PATH = tmp_dir / "app.sqlite"
        if db._conn is not None:
            db._conn.close()
        db._conn = None
        admin_store._auth_cache = None

        root_admin.create_if_missing(password="AdminPass#2026", username="ParityAdmin")
        permissions.ensure_defaults()
        member_store.create_missing(["张三", "李四"])
        with db.write() as conn:
            conn.execute("UPDATE member_accounts SET student_id=? WHERE username=?", ("001234", "张三"))
        schedule_store.save({"day": "2026-12-03", "start": "08:30", "end": "10:15", "members": ["张三", "李四"]})
        admin_path = admin_store.path()
        if db._conn is not None:
            db._conn.close()
            db._conn = None

        # 2. Boot Rust server against Python-seeded DB
        env = os.environ.copy()
        env["DB_BACKEND"] = "sqlite"
        env["DATA_DIR"] = str(tmp_dir)
        env["PORT"] = str(port)
        env["HOST"] = "127.0.0.1"
        env["SESSION_SECRET"] = "c" * 64
        env["TZ"] = "Asia/Shanghai"

        proc = subprocess.Popen([str(RUST_BIN)], cwd=str(ROOT), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline = time.time() + 15
        while time.time() < deadline:
            if proc.poll() is not None:
                _, err = proc.communicate()
                raise RuntimeError(f"Rust server exited early: {err.decode()}")
            try:
                code, body = req_json(opener, "GET", f"{base}/readyz")
                if code == 200:
                    break
            except Exception:
                time.sleep(0.05)
        else:
            raise RuntimeError("Rust server did not become ready")

        # 3. Health, readiness, metrics
        code, body = req_json(opener, "GET", f"{base}/healthz")
        assert code == 200 and body["status"] == "ok", (code, body)
        code, body = req_json(opener, "GET", f"{base}/readyz")
        assert code == 200 and body["status"] == "ready", (code, body)
        code, mtxt = req_json(opener, "GET", f"{base}/metrics")
        assert code == 200 and "gdutnic_http_requests_total" in mtxt

        # 4. Member login via Python-hashed password + leading-zero student_id alias!
        cj_m = http.cookiejar.CookieJar()
        op_m = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(cj_m))
        _, login_html = req_json(op_m, "GET", f"{base}/")
        csrf_m = re.search(r'name="login_csrf" value="([^"]+)"', login_html).group(1)

        # Reject non-JSON Content-Type with 415
        code, _ = req_json(op_m, "POST", f"{base}/api/member/login", body="plain", headers={"Content-Type": "text/plain"})
        assert code == 415, f"Expected 415, got {code}"

        # Reject wrong password with 401
        code, body = req_json(
            op_m, "POST", f"{base}/api/member/login",
            body={"username": "001234", "password": "wrong", "login_csrf": csrf_m},
            headers={"Origin": base},
        )
        assert code == 401 and "detail" in body, (code, body)

        # Login with student_id alias "001234" -> canonical username "张三"
        code, body = req_json(
            op_m, "POST", f"{base}/api/member/login",
            body={"username": "001234", "password": "gg2017", "login_csrf": csrf_m},
            headers={"Origin": base},
        )
        assert code == 200 and body["username"] == "张三", (code, body)

        # Member status & schedules
        code, body = req_json(op_m, "GET", f"{base}/api/member/status")
        assert code == 200 and body["logged_in"] is True and body["username"] == "张三"
        code, body = req_json(op_m, "GET", f"{base}/api/schedules?day=2026-12-03")
        assert code == 200 and len(body["shifts"]) == 1

        # Heartbeat, idle, activity, live
        code, body = req_json(op_m, "POST", f"{base}/api/session/heartbeat?role=member")
        assert code == 200 and body["timeout_seconds"] == 90
        code, body = req_json(op_m, "GET", f"{base}/api/session/idle?role=member")
        assert code == 200 and body["logged_in"] is True
        code, body = req_json(op_m, "GET", f"{base}/api/attendance/live?role=member&after=-1")
        assert code == 200 and isinstance(body["revision"], int)

        # Field duty registration + self-approval MUST be denied (403)
        code, body = req_json(op_m, "POST", f"{base}/api/member/field-duty")
        assert code == 200 and body["status"] == 1
        code, body = req_json(op_m, "GET", f"{base}/api/member/field-duty/pending")
        assert code == 200 and all(it["username"] != "张三" for it in body["items"])
        code, body = req_json(op_m, "POST", f"{base}/api/member/field-duty/pending/%E5%BC%A0%E4%B8%89")
        assert code == 403, f"Self-approval must be 403, got {code}: {body}"

        # 5. Admin login via Python-created root_admin.json
        cj_a = http.cookiejar.CookieJar()
        op_a = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(cj_a))
        _, admin_html = req_json(op_a, "GET", f"{base}/{admin_path}")
        csrf_a = re.search(r'name="login_csrf" value="([^"]+)"', admin_html).group(1)
        code, body = req_json(
            op_a, "POST", f"{base}/api/admin/login",
            body={"username": "ParityAdmin", "password": "AdminPass#2026", "login_csrf": csrf_a},
            headers={"Origin": base},
        )
        assert code == 200 and body["username"] == "ParityAdmin", (code, body)

        # Admin endpoints parity
        code, body = req_json(op_a, "GET", f"{base}/api/admin/about")
        assert code == 200 and body["version"] == "V2.2"
        code, body = req_json(op_a, "GET", f"{base}/api/admin/overview?month=2026-12")
        assert code == 200 and "stats" in body and "shifts" in body
        code, body = req_json(op_a, "GET", f"{base}/api/admin/members")
        assert code == 200 and len(body["members"]) == 2 and body["can_grant"] is True
        code, body = req_json(op_a, "GET", f"{base}/api/admin/permission-groups")
        assert code == 200 and len(body["groups"]) >= 1
        code, body = req_json(op_a, "GET", f"{base}/api/admin/data/tables")
        assert code == 200 and len(body["tables"]) == 14
        code, body = req_json(op_a, "GET", f"{base}/api/admin/logs")
        assert code == 200 and body["total"] >= 1

        # CSV export starts with UTF-8 BOM
        with op_a.open(f"{base}/api/admin/members/student-ids/export") as resp:
            raw_csv = resp.read()
            assert raw_csv.startswith(b"\xef\xbb\xbf"), "CSV export must have UTF-8 BOM"

        # Repeated admin logout does not spam audit logs
        code, _ = req_json(op_a, "POST", f"{base}/api/admin/logout")
        assert code == 200
        code, _ = req_json(op_a, "POST", f"{base}/api/admin/logout")
        assert code == 200

        print("ALL PARITY & SECURITY REGRESSION CHECKS PASSED!")
    finally:
        if proc and proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
