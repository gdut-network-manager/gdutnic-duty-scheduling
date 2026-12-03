#!/usr/bin/env python3
"""Standalone automated functional & security regression suite for the Rust backend.

Seeds an isolated SQLite DB using standard-library `sqlite3` + `hashlib.pbkdf2_hmac`
(zero dependency on any Python backend code), launches `server/target/release/gdutnic-server`,
and verifies API contracts, authentication, password hash compatibility, RBAC, and security invariants.
"""

from __future__ import annotations

import hashlib
import http.cookiejar
import json
import os
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUST_BIN = ROOT / "server/target/release/gdutnic-server"


def pbkdf2_hash(password: str) -> str:
    salt = secrets.token_bytes(16)
    dk = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, 180_000, dklen=32)
    return f"{salt.hex()}${dk.hex()}"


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


def seed_isolated_db(data_dir: Path) -> str:
    admin_path = "a1b2c3d4"
    (data_dir / "root_admin.json").write_text(
        json.dumps(
            {
                "username": "ParityAdmin",
                "password": pbkdf2_hash("AdminPass#2026"),
                "created_at": "2026-12-03T00:00:00Z",
                "updated_at": "2026-12-03T00:00:00Z",
            }
        ),
        encoding="utf-8",
    )
    conn = sqlite3.connect(data_dir / "app.sqlite")
    conn.executescript(
        """
        CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS permission_groups (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, permissions TEXT NOT NULL DEFAULT '');
        CREATE TABLE IF NOT EXISTS member_accounts (
            username TEXT PRIMARY KEY, password TEXT NOT NULL, student_id TEXT NOT NULL DEFAULT '',
            active INTEGER NOT NULL DEFAULT 1, permissions TEXT NOT NULL DEFAULT '',
            group_id TEXT NOT NULL DEFAULT '', sso_id TEXT NOT NULL DEFAULT '',
            sso_auto_link_blocked INTEGER NOT NULL DEFAULT 0, must_change_password INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS shifts (
            id INTEGER PRIMARY KEY AUTOINCREMENT, day TEXT NOT NULL, start TEXT NOT NULL,
            end TEXT NOT NULL, location TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
            special INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS attendance (
            shift_id INTEGER NOT NULL, name TEXT NOT NULL, checked_at TEXT,
            status_override TEXT NOT NULL DEFAULT '', final_status TEXT NOT NULL DEFAULT '',
            PRIMARY KEY(shift_id, name)
        );
        """
    )
    conn.execute("INSERT OR REPLACE INTO settings(key, value) VALUES('path', ?)", (json.dumps(admin_path),))
    conn.execute(
        "INSERT OR REPLACE INTO permission_groups(id, name, permissions) VALUES('member', '普通成员', 'duty,field_confirm,member_field')"
    )
    for name, sid in [("张三", "001234"), ("李四", "")]:
        conn.execute(
            "INSERT INTO member_accounts(username, password, student_id, active, permissions, group_id) VALUES(?,?,?,1,'','member')",
            (name, pbkdf2_hash("gg2017"), sid),
        )
    cur = conn.execute(
        "INSERT INTO shifts(day, start, end, location, note, special) VALUES('2026-12-03','08:30','10:15','','',0)"
    )
    shift_id = cur.lastrowid
    for name in ("张三", "李四"):
        conn.execute("INSERT INTO attendance(shift_id, name) VALUES(?, ?)", (shift_id, name))
    conn.commit()
    conn.close()
    return admin_path


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Rust binary not found at {RUST_BIN}; run `cd server && cargo build --release` first.")

    tmp_dir = Path(tempfile.mkdtemp(prefix="gdutnic_parity_"))
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    proc = None
    try:
        admin_path = seed_isolated_db(tmp_dir)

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
                code, _ = req_json(opener, "GET", f"{base}/readyz")
                if code == 200:
                    break
            except Exception:
                time.sleep(0.05)
        else:
            raise RuntimeError("Rust server did not become ready")

        # 1. Health, readiness, metrics
        code, body = req_json(opener, "GET", f"{base}/healthz")
        assert code == 200 and body["status"] == "ok", (code, body)
        code, body = req_json(opener, "GET", f"{base}/readyz")
        assert code == 200 and body["status"] == "ready", (code, body)
        code, mtxt = req_json(opener, "GET", f"{base}/metrics")
        assert code == 200 and "gdutnic_http_requests_total" in mtxt

        # 2. Member login via legacy PBKDF2 hash + leading-zero student_id alias
        cj_m = http.cookiejar.CookieJar()
        op_m = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(cj_m))
        _, login_html = req_json(op_m, "GET", f"{base}/")
        csrf_m = re.search(r'name="login_csrf" value="([^"]+)"', login_html).group(1)

        code, _ = req_json(op_m, "POST", f"{base}/api/member/login", body="plain", headers={"Content-Type": "text/plain"})
        assert code == 415, f"Expected 415, got {code}"

        code, body = req_json(
            op_m, "POST", f"{base}/api/member/login",
            body={"username": "001234", "password": "wrong", "login_csrf": csrf_m},
            headers={"Origin": base},
        )
        assert code == 401 and "detail" in body, (code, body)

        code, body = req_json(
            op_m, "POST", f"{base}/api/member/login",
            body={"username": "001234", "password": "gg2017", "login_csrf": csrf_m},
            headers={"Origin": base},
        )
        assert code == 200 and body["username"] == "张三", (code, body)

        # 3. Member schedules, heartbeat, idle, live, field duty (self-approval denied)
        code, body = req_json(op_m, "GET", f"{base}/api/schedules?day=2026-12-03")
        assert code == 200 and len(body["shifts"]) == 1
        code, body = req_json(op_m, "POST", f"{base}/api/session/heartbeat?role=member")
        assert code == 200 and body["timeout_seconds"] == 90
        code, body = req_json(op_m, "GET", f"{base}/api/session/idle?role=member")
        assert code == 200 and body["logged_in"] is True
        code, body = req_json(op_m, "GET", f"{base}/api/attendance/live?role=member&after=-1")
        assert code == 200 and isinstance(body["revision"], int)

        code, body = req_json(op_m, "POST", f"{base}/api/member/field-duty")
        assert code == 200 and body["status"] == 1
        code, body = req_json(op_m, "GET", f"{base}/api/member/field-duty/pending")
        assert code == 200 and all(it["username"] != "张三" for it in body["items"])
        code, body = req_json(op_m, "POST", f"{base}/api/member/field-duty/pending/%E5%BC%A0%E4%B8%89")
        assert code == 403, f"Self-approval must be 403, got {code}: {body}"

        # 4. Admin login & endpoints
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

        code, body = req_json(op_a, "GET", f"{base}/api/admin/about")
        assert code == 200 and body["version"] == "V2.2"
        code, body = req_json(op_a, "GET", f"{base}/api/admin/overview?month=2026-12")
        assert code == 200 and "stats" in body and "week" in body and "start" in body["week"] and "days" in body["week"] and "timeline" in body, body
        code, body = req_json(op_a, "GET", f"{base}/api/admin/anomalies?weeks=2")
        assert code == 200 and "start" in body and "end" in body and "late" in body and "absent" in body, body
        code, body = req_json(op_a, "GET", f"{base}/api/admin/members")
        assert code == 200 and len(body["members"]) == 2 and body["can_grant"] is True
        code, body = req_json(op_a, "GET", f"{base}/api/admin/permission-groups")
        assert code == 200 and len(body["groups"]) >= 1
        code, body = req_json(op_a, "GET", f"{base}/api/admin/data/tables")
        assert code == 200 and len(body["tables"]) == 14
        code, body = req_json(op_a, "GET", f"{base}/api/admin/logs")
        assert code == 200 and body["total"] >= 1

        with op_a.open(f"{base}/api/admin/members/student-ids/export") as resp:
            assert resp.read().startswith(b"\xef\xbb\xbf"), "CSV export must have UTF-8 BOM"

        code, _ = req_json(op_a, "POST", f"{base}/api/admin/logout")
        assert code == 200
        code, _ = req_json(op_a, "POST", f"{base}/api/admin/logout")
        assert code == 200

        print("ALL STANDALONE RUST REGRESSION CHECKS PASSED!")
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
