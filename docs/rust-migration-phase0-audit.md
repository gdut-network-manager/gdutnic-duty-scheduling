# Phase 0: Python 后端代码审计与性能基准报告

> 基准采集时间：2026-12-03 | 分支：`rust`（基于 `master` `f23e9fd`）
> 测试环境：macOS arm64 (Apple Silicon)，Python 3.13 + FastAPI 0.115.12 + Uvicorn 0.34.2，隔离 SQLite 数据集（40 成员、60 班次、180 考勤行、20 外勤行、100 操作日志），压测工具 `oha 1.16.0`。

---

## 1. 代码规模与架构统计

| 维度 | 实测统计 |
|---|---|
| 后端模块数量 (`server/*.py`) | 36 个文件（含 `__init__.py`） |
| 总行数 / 有效代码行数（去空行与注释） | 7,682 行 / 6,390 行（83.2%） |
| API 路由装饰器总数 | 115 个（113 个处理函数，107 `async def` + 8 `def`）+ 2 个静态目录挂载 (`/static`, `/icon`) |
| 数据库表数量 (`sql/mysql_schema.sql`) | 16 张 InnoDB 表（`utf8mb4_bin` 区分大小写排序规则） |
| 现有自动化测试 | 11 个测试文件（84 个 Python 单元测试 + 1 个 Node 动效测试） |

---

## 2. 核心性能瓶颈清单（代码实证）

1. **零连接池 + 全局单连接串行锁 (`server/db.py:24-26, 174-188, 285-317`)**
   - 全进程共享唯一一个 DB 连接 `_conn`，全部 `db.read()` 与 `db.write()` 竞争同一把 `threading.RLock` (`_lock`)。
   - 每次 `db.read()` / `db.write()` 在 MySQL 下先执行一次同步 `COM_PING`；每次 `db.write()` 额外执行 `GET_LOCK` + `START TRANSACTION` + `COMMIT` + `RELEASE_LOCK`（4 次额外网络往返）。
2. **Event Loop 同步阻塞 (`server/app.py`)**
   - 107 个 `async def` 路由绝大多数直接在事件循环线程上执行同步阻塞 DB I/O。
   - `admin_smtp_test` (`app.py:710`)、`member_password` (`app.py:1343`)、`admin_root_password` (`app.py:1281`)、`_attendance_status_worker` (`app.py:45`)、`_log_rotation_worker` (`app.py:54`)、`session_policy.presence_worker` (`session_policy.py:124`) 直接在事件循环执行 SMTP 20s 阻塞、180k PBKDF2 哈希或全表清理。
3. **认证与会话校验放大 (`server/app.py:242-256, 454-489, 521-534`, `session_policy.py:61-72`)**
   - 单次管理员 API 请求需执行 8–15 次重复 DB 查询与 3–5 次磁盘读取（`session_secret.txt`、`root_admin.json`）。
   - `WebStatic` (`app.py:158-165`) 对每次非公开 JS/CSS 请求触发线程池鉴权，单次页面加载引发 15–25 次并发 DB 鉴权竞争 `_lock`。
4. **GET 请求内的写事务与运行时 DDL**
   - `GET /api/schedules`、`GET /api/admin/overview`、`GET /api/admin/anomalies` 每次调用 `finalize_absences()` 打开写事务；`GET /api/admin/members` 连续执行 2 次 `permissions.ensure_defaults()` 写事务。
   - `field_duty.init` / `swap_store.init` / `operation_log.init` 在业务写事务内执行 `CREATE TABLE IF NOT EXISTS` 与 `information_schema.COLUMNS`（在 MySQL 中触发隐式 COMMIT）。
5. **心跳与长轮询开销 (`app.py:1799-1822`, `attendance_live.py:34-47`)**
   - 单次 `POST /api/session/heartbeat` 执行 8–9 次 DB 读 + 1 次全局锁写。
   - `GET /api/attendance/live` 每个连接每 2 秒在事件循环上执行一次同步 DB 轮询（20s 内最多 10 次阻塞读），外加前后各一次完整 `authorize()`。
6. **N+1 查询与缺失索引**
   - N+1：`field_duty._eligible_accounts()`、`member_store.list_accounts()`（N 次 `root_admin.json` 读）、`data_admin.preview('member_accounts')`、`swap_store.list_swaps()`、`weekly_store._publish_range()`。
   - 缺失索引：`member_accounts(student_id)`、`login_sessions(expires_at)`、`login_sessions(kind, username)`、`attendance(name)`、`attendance_history(day)`、`shifts(special)`、`push_deliveries(period_end)`、`keycloak_flows(expires_at)`。
7. **外部客户端零复用与零缓存**
   - Keycloak 每次登录新建 3 个 `httpx.AsyncClient` 执行 5 次 HTTP 请求（Discovery 与 JWKS 零缓存）。
   - S3 意见附件每次读写新建 `boto3.client('s3')`。
   - `checkin_access` 与 `LOGIN_TRUSTED_PROXIES` 每次请求重新解析 CIDR；HTML 模板每次请求读盘。

---

## 3. Python 服务端实测性能基准 (`benchmarks/python_baseline.json`)

- **启动时间（Spawn → `/readyz` 200）**：`581.26 ms`
- **空闲内存（RSS）**：`127.69 MiB` | **空闲 CPU**：`0.47%`

### 3.1 核心场景对比基线（`oha`, 3s/场景）

| 场景 | 并发 | RPS | 成功率 | P50 (ms) | P95 (ms) | P99 (ms) | 峰值 RSS (MiB) | 峰值 CPU (%) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `GET /healthz` | 20 | 8,009.12 | 100% | 2.34 | 3.01 | 3.52 | 132.31 | 100.0 |
| `GET /static/theme.css` | 20 | 2,001.79 | 100% | 9.82 | 13.64 | 15.66 | 132.31 | 151.2 |
| `GET /api/schedules` | 20 | 2,494.32 | 100% | 7.77 | 8.83 | 9.41 | 131.98 | 149.3 |
| `GET /api/admin/overview` | 20 | 462.52 | 100% | 42.22 | 50.35 | 54.87 | 132.61 | 100.0 |
| `GET /api/admin/members` | 20 | 482.73 | 100% | 41.26 | 44.99 | 51.04 | 136.56 | 100.0 |
| `POST /api/session/heartbeat` | 20 | 2,809.31 | 100% | 6.84 | 8.34 | 9.20 | 132.09 | 96.3 |
| `POST /api/member/login` (PBKDF2 180k) | 8 | 146.47 | 100% | 53.25 | 72.73 | 79.55 | 132.08 | 759.0 |

### 3.2 并发扩展性 (`GET /api/schedules`)

| 并发数 | RPS | 成功率 | P50 (ms) | P95 (ms) | P99 (ms) | 峰值 RSS (MiB) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1,817.80 | 100.0% | 0.53 | 0.64 | 0.89 | 131.83 |
| 10 | 2,450.15 | 100.0% | 3.98 | 4.59 | 5.15 | 131.81 |
| 50 | 2,457.73 | 100.0% | 19.49 | 21.55 | 64.71 | 134.86 |
| 100 | 2,388.05 | 100.0% | 39.66 | 47.69 | 90.55 | 138.77 |
| 200 | 9,125.41* | **24.39%** | 68.50 | 139.85 | 856.94 | 139.78 |
| 500 | 42,036.05* | **4.46%** | 90.21 | 173.48 | 1,247.73 | 139.78 |

*\*注：c=200/500 时因单线程事件循环 + 全局 DB 锁饱和导致大量连接被拒绝（快速失败抬高总 RPS，实际 200 成功吞吐退化至 ~1,870–2,215 RPS）。*

### 3.3 长轮询开销 (`GET /api/attendance/live`)

| 并发长轮询连接 | 平均 RSS (MiB) | 峰值 RSS (MiB) | 平均 CPU (%) | 峰值 CPU (%) |
|---:|---:|---:|---:|---:|
| 25 | 139.23 | 139.28 | 9.60 | 96.9 |
| 100 | 139.23 | 139.23 | 1.07 | 3.5 |
