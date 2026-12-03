#!/usr/bin/env python3
"""Reproducible benchmark harness for Python (FastAPI) vs Rust (Axum) backend.

Measures:
- Startup time (spawn -> /readyz 200)
- Idle RSS (MiB) and CPU (%)
- Endpoint throughput (RPS) and latency (P50, P95, P99) via `oha`
- Concurrency scaling (1, 10, 50, 100, 200, 500)
- Long-polling (/api/attendance/live) resource impact (CPU & RSS)
- PBKDF2 login throughput (measured separately from ordinary APIs)

All tests run against an isolated temporary data directory and isolated DB.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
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
OHA_BIN = shutil.which("oha") or "/opt/homebrew/bin/oha"


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def sample_proc(pid: int) -> tuple[float, float]:
    """Return (rss_mib, cpu_percent) for pid on macOS/Linux."""
    try:
        out = subprocess.check_output(
            ["ps", "-o", "rss=,pcpu=", "-p", str(pid)],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
        if not out:
            return 0.0, 0.0
        parts = out.split()
        rss_kb = float(parts[0])
        cpu_pct = float(parts[1])
        return round(rss_kb / 1024.0, 2), round(cpu_pct, 2)
    except Exception:
        return 0.0, 0.0


def wait_ready(base_url: str, proc: subprocess.Popen, timeout: float = 30.0) -> float:
    t0 = time.perf_counter()
    deadline = t0 + timeout
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    while time.perf_counter() < deadline:
        if proc.poll() is not None:
            out, err = proc.communicate()
            raise RuntimeError(f"Server exited early ({proc.returncode}): {err.decode(errors='replace')}\n{out.decode(errors='replace')}")
        try:
            with opener.open(f"{base_url}/readyz", timeout=1.0) as resp:
                if resp.status == 200:
                    return round((time.perf_counter() - t0) * 1000.0, 2)
        except Exception:
            time.sleep(0.05)
    raise RuntimeError(f"Server at {base_url} did not become ready within {timeout}s")


def seed_sqlite_data(data_dir: Path) -> dict[str, str]:
    """Seed an isolated SQLite database with realistic workload data."""
    sys.path.insert(0, str(ROOT))
    os.environ["DB_BACKEND"] = "sqlite"
    os.environ["DATA_DIR"] = str(data_dir)
    os.environ["SESSION_SECRET"] = "b" * 64

    from server import admin_store, db, field_duty, member_store, operation_log, permissions, root_admin, schedule_store

    db.DATA = data_dir
    db.DB_PATH = data_dir / "app.sqlite"
    if db._conn is not None:
        db._conn.close()
    db._conn = None
    admin_store._auth_cache = None

    # Initialize schema & root admin
    root_admin.create_if_missing(password="AdminPass#2026", username="BenchAdmin")
    permissions.ensure_defaults()

    # Seed 40 members
    member_names = [f"成员{i:02d}" for i in range(1, 41)]
    member_store.create_missing(member_names)
    # Give member01 a student_id and known password
    with db.write() as conn:
        conn.execute(
            "UPDATE member_accounts SET student_id=? WHERE username=?",
            ("3122000001", "成员01"),
        )

    # Seed 60 shifts across 15 days (4 slots/day) with 3 members each
    for day_idx in range(1, 16):
        day = f"2026-12-{day_idx:02d}"
        for slot_idx, (st, et) in enumerate(
            [("08:30", "10:15"), ("10:25", "12:00"), ("14:30", "16:15"), ("16:25", "18:00")]
        ):
            assigned = [member_names[(day_idx + slot_idx + k) % len(member_names)] for k in range(3)]
            schedule_store.save({"day": day, "start": st, "end": et, "members": assigned, "special": False})

    # Seed field duty & operation logs
    with db.write() as conn:
        field_duty.init(conn)
        operation_log.init(conn)
        for i in range(1, 21):
            conn.execute(
                "INSERT OR IGNORE INTO field_duty(month, username, registered_at, manual, status) VALUES(?,?,?,?,?)",
                ("2026-12", f"成员{i:02d}", "2026-12-03 09:00:00", 0, 2 if i % 2 == 0 else 1),
            )
        for i in range(100):
            conn.execute(
                "INSERT INTO operation_log(at, actor, action, detail) VALUES(?,?,?,?)",
                ("2026-12-03 10:00:00", "BenchAdmin", "基准测试", f"log entry {i}"),
            )

    admin_path = admin_store.path()
    if db._conn is not None:
        db._conn.close()
        db._conn = None
    return {
        "admin_path": admin_path,
        "admin_user": "BenchAdmin",
        "admin_pass": "AdminPass#2026",
        "member_user": "成员01",
        "member_pass": "gg2017",
    }


def login_and_get_cookies(base_url: str, creds: dict[str, str]) -> dict[str, str]:
    """Authenticate as member and admin to obtain valid Cookie headers."""
    import http.cookiejar

    # Member login
    cj_m = http.cookiejar.CookieJar()
    opener_m = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(cj_m))
    # GET / to get login_csrf
    html = opener_m.open(f"{base_url}/").read().decode("utf-8")
    import re
    m = re.search(r'name="login_csrf" value="([^"]+)"', html)
    csrf_m = m.group(1) if m else ""
    req_m = urllib.request.Request(
        f"{base_url}/api/member/login",
        data=json.dumps(
            {"username": creds["member_user"], "password": creds["member_pass"], "login_csrf": csrf_m}
        ).encode(),
        headers={"Content-Type": "application/json", "Origin": base_url},
        method="POST",
    )
    opener_m.open(req_m).read()
    member_cookie = "; ".join(f"{c.name}={c.value}" for c in cj_m)

    # Admin login
    cj_a = http.cookiejar.CookieJar()
    opener_a = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(cj_a))
    html_a = opener_a.open(f"{base_url}/{creds['admin_path']}").read().decode("utf-8")
    ma = re.search(r'name="login_csrf" value="([^"]+)"', html_a)
    csrf_a = ma.group(1) if ma else ""
    req_a = urllib.request.Request(
        f"{base_url}/api/admin/login",
        data=json.dumps(
            {"username": creds["admin_user"], "password": creds["admin_pass"], "login_csrf": csrf_a}
        ).encode(),
        headers={"Content-Type": "application/json", "Origin": base_url},
        method="POST",
    )
    opener_a.open(req_a).read()
    admin_cookie = "; ".join(f"{c.name}={c.value}" for c in cj_a)

    return {"member_cookie": member_cookie, "admin_cookie": admin_cookie, "member_csrf": csrf_m}


def run_oha(
    url: str,
    concurrency: int,
    duration_sec: int,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    body: str | None = None,
    server_pid: int | None = None,
) -> dict:
    cmd = [
        OHA_BIN,
        "--output-format",
        "json",
        "-c",
        str(concurrency),
        "-z",
        f"{duration_sec}s",
        "-m",
        method,
    ]
    for k, v in (headers or {}).items():
        cmd.extend(["-H", f"{k}: {v}"])
    if body is not None:
        cmd.extend(["-d", body])
    cmd.append(url)

    peak_rss = 0.0
    peak_cpu = 0.0
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    while proc.poll() is None:
        if server_pid:
            rss, cpu = sample_proc(server_pid)
            peak_rss = max(peak_rss, rss)
            peak_cpu = max(peak_cpu, cpu)
        time.sleep(0.25)
    out, err = proc.communicate()
    if proc.returncode != 0:
        return {"error": err.strip() or f"oha exited {proc.returncode}"}
    data = json.loads(out)
    summary = data.get("summary", {})
    pct = data.get("latencyPercentiles", {})
    codes = data.get("statusCodeDistribution", {})
    return {
        "rps": round(summary.get("requestsPerSec", 0.0), 2),
        "success_rate": round(summary.get("successRate", 0.0), 4),
        "p50_ms": round(pct.get("p50", 0.0) * 1000.0, 2),
        "p95_ms": round(pct.get("p95", 0.0) * 1000.0, 2),
        "p99_ms": round(pct.get("p99", 0.0) * 1000.0, 2),
        "status_codes": codes,
        "peak_rss_mib": peak_rss,
        "peak_cpu_pct": peak_cpu,
    }


def bench_long_poll(base_url: str, cookie: str, connections: int, hold_sec: float, server_pid: int) -> dict:
    """Open N concurrent long-poll connections to /api/attendance/live and sample server CPU/RSS."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    # Get current revision first
    req = urllib.request.Request(
        f"{base_url}/api/attendance/live?role=member&after=-1",
        headers={"Cookie": cookie},
    )
    with opener.open(req, timeout=5) as resp:
        rev = json.loads(resp.read().decode())["revision"]

    def hold_one(_: int) -> int:
        r = urllib.request.Request(
            f"{base_url}/api/attendance/live?role=member&after={rev}",
            headers={"Cookie": cookie},
        )
        try:
            with opener.open(r, timeout=hold_sec) as resp:
                resp.read()
                return resp.status
        except Exception:
            return 0

    rss_samples: list[float] = []
    cpu_samples: list[float] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=connections) as pool:
        futs = [pool.submit(hold_one, i) for i in range(connections)]
        t_end = time.perf_counter() + min(hold_sec, 6.0)
        while time.perf_counter() < t_end:
            rss, cpu = sample_proc(server_pid)
            rss_samples.append(rss)
            cpu_samples.append(cpu)
            time.sleep(0.5)
        for f in futs:
            f.cancel()

    return {
        "connections": connections,
        "avg_rss_mib": round(sum(rss_samples) / max(len(rss_samples), 1), 2),
        "peak_rss_mib": round(max(rss_samples or [0.0]), 2),
        "avg_cpu_pct": round(sum(cpu_samples) / max(len(cpu_samples), 1), 2),
        "peak_cpu_pct": round(max(cpu_samples or [0.0]), 2),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=["python", "rust"], required=True)
    parser.add_argument("--rust-bin", default=str(ROOT / "server-rust/target/release/gdutnic-server"))
    parser.add_argument("--duration", type=int, default=4, help="Seconds per oha run")
    parser.add_argument("--output", required=True, help="JSON output path")
    args = parser.parse_args()

    tmp_dir = Path(tempfile.mkdtemp(prefix="gdutnic_bench_"))
    port = find_free_port()
    base_url = f"http://127.0.0.1:{port}"
    server_proc = None
    try:
        creds = seed_sqlite_data(tmp_dir)
        env = os.environ.copy()
        env["DB_BACKEND"] = "sqlite"
        env["DATA_DIR"] = str(tmp_dir)
        env["PORT"] = str(port)
        env["SESSION_SECRET"] = "b" * 64
        env["TZ"] = "Asia/Shanghai"

        if args.target == "python":
            py_boot = (
                "import os, pathlib, uvicorn; "
                "from server import db, admin_store; "
                "d = pathlib.Path(os.environ['DATA_DIR']); "
                "db.DATA = d; db.DB_PATH = d / 'app.sqlite'; db._conn = None; admin_store._auth_cache = None; "
                "from server.app import app; "
                f"uvicorn.run(app, host='127.0.0.1', port={port}, proxy_headers=False, log_level='warning')"
            )
            cmd = [str(ROOT / ".venv/bin/python"), "-c", py_boot]
        else:
            cmd = [args.rust_bin]

        server_proc = subprocess.Popen(
            cmd,
            cwd=str(ROOT),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        startup_ms = wait_ready(base_url, server_proc, timeout=30.0)

        # Idle measurement (3s)
        time.sleep(1.0)
        idle_rss_list, idle_cpu_list = [], []
        for _ in range(6):
            r, c = sample_proc(server_proc.pid)
            idle_rss_list.append(r)
            idle_cpu_list.append(c)
            time.sleep(0.5)

        cookies = login_and_get_cookies(base_url, creds)
        m_hdr = {"Cookie": cookies["member_cookie"]}
        a_hdr = {"Cookie": cookies["admin_cookie"]}

        # Warm-up
        run_oha(f"{base_url}/healthz", concurrency=10, duration_sec=1)
        run_oha(f"{base_url}/api/schedules?day=2026-12-03", concurrency=5, duration_sec=1, headers=m_hdr)

        results = {
            "target": args.target,
            "startup_ms": startup_ms,
            "idle_rss_mib": round(sum(idle_rss_list) / len(idle_rss_list), 2),
            "idle_cpu_pct": round(sum(idle_cpu_list) / len(idle_cpu_list), 2),
            "scenarios": {},
            "concurrency_scaling": {},
            "long_poll": {},
        }

        # Scenarios at c=20
        scenarios = [
            ("healthz", f"{base_url}/healthz", "GET", None, None, 20),
            ("static_theme_css", f"{base_url}/static/theme.css", "GET", None, None, 20),
            ("member_schedules", f"{base_url}/api/schedules?day=2026-12-03", "GET", m_hdr, None, 20),
            ("admin_overview", f"{base_url}/api/admin/overview?month=2026-12", "GET", a_hdr, None, 20),
            ("admin_members", f"{base_url}/api/admin/members", "GET", a_hdr, None, 20),
            ("heartbeat", f"{base_url}/api/session/heartbeat?role=member", "POST", m_hdr, None, 20),
            (
                "member_login_pbkdf2",
                f"{base_url}/api/member/login",
                "POST",
                {"Content-Type": "application/json"},
                json.dumps({"username": creds["member_user"], "password": creds["member_pass"]}),
                8,
            ),
        ]
        for name, url, method, hdrs, body, conc in scenarios:
            print(f"[{args.target}] Running scenario: {name} (c={conc}, {args.duration}s)...", flush=True)
            results["scenarios"][name] = run_oha(
                url, concurrency=conc, duration_sec=args.duration, method=method, headers=hdrs, body=body, server_pid=server_proc.pid
            )

        # Concurrency scaling on GET /api/schedules?day=2026-12-03
        for conc in [1, 10, 50, 100, 200, 500]:
            print(f"[{args.target}] Scaling test: c={conc}...", flush=True)
            results["concurrency_scaling"][str(conc)] = run_oha(
                f"{base_url}/api/schedules?day=2026-12-03",
                concurrency=conc,
                duration_sec=args.duration,
                headers=m_hdr,
                server_pid=server_proc.pid,
            )

        # Long-polling test
        for lp_c in [25, 100]:
            print(f"[{args.target}] Long-poll test: connections={lp_c}...", flush=True)
            results["long_poll"][str(lp_c)] = bench_long_poll(
                base_url, cookies["member_cookie"], connections=lp_c, hold_sec=7.0, server_pid=server_proc.pid
            )

        Path(args.output).parent.mkdir(parents=True, exist_ok=True)
        Path(args.output).write_text(json.dumps(results, indent=2, ensure_ascii=False), encoding="utf-8")
        print(f"[{args.target}] Benchmark saved to {args.output}", flush=True)
    finally:
        if server_proc and server_proc.poll() is None:
            server_proc.send_signal(signal.SIGTERM)
            try:
                server_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server_proc.kill()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
