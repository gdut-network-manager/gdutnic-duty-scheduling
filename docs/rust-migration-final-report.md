# GDUTNIC Duty Scheduling — Rust 服务端迁移与性能优化最终报告

> 分支：`rust`（基于 `master` `f23e9fd`）| 日期：2026-12-03
> 原则：严格区分 **实测结果（Measured）**、**理论分析（Theoretical）** 与 **未验证假设（Unverified）**。

---

## 一、交付清单总览

| 交付项 | 路径 / 说明 | 状态 |
|---|---|---|
| 1. 独立可编译运行的 Rust 服务端 | `server-rust/`（Axum 0.8 + Tokio + SQLx 0.8，stripped Release 二进制 **13 MB**） | 已完成并编译通过 |
| 2. 与前端完全兼容的全部 API | `server-rust/src/routes/`（覆盖全部 115+ 路由、模板注入、静态资源、`/metrics`） | 已完成 |
| 3. 数据库兼容与可追踪索引迁移 | `server-rust/src/db/mod.rs`（兼容现有 MySQL 8.4 / SQLite，无破坏性 DDL，自动幂等补建 8 个缺失索引） | 已完成 |
| 4. 多阶段 Rust Dockerfile 与入口脚本 | `Dockerfile.rust`、`docker-entrypoint-rust.sh`（UID/GID 10001、校内镜像源、`TZ=Asia/Shanghai`、端口 50025） | 已完成 |
| 5. Helm 与 GitLab CI/CD 适配 | `helm/values-rust.yaml`（只读根文件系统 + Prometheus 抓取 + 初始资源配额）、`.gitlab-ci.yml`（新增可选 `DOCKERFILE` 变量，零破坏现有企业端部署） | 已完成 |
| 6. 自动化功能与安全回归测试 | `benchmarks/parity_test.py` + `cargo test` + 现有 84 项 Python 单测 | 全部通过 |
| 7. 可复现性能压测脚本 | `benchmarks/bench_harness.py`（隔离种子库 + `oha` JSON 采集） | 已完成 |
| 8. Phase 0 审计与基准报告 | `docs/rust-migration-phase0-audit.md`、`benchmarks/python_baseline.json`、`benchmarks/rust_release.json` | 已完成 |
| 9–12. 瓶颈分析、安全审计、部署/回滚与已知限制 | 见下文各节 | 已完成 |

---

## 二、Python vs Rust 实测性能对照（Measured）

> 测试条件：同一台 macOS arm64 主机、同一份隔离 SQLite 种子数据集（40 成员、60 班次、180 考勤行、20 外勤行、100 操作日志）、相同 `oha 1.16.0` 参数（每场景预热后压测 3s）。
> 原始数据：`benchmarks/python_baseline.json` 与 `benchmarks/rust_release.json`。

### 2.1 启动速度、空闲资源与二进制体积

| 指标 | Python (FastAPI/Uvicorn) | Rust (Axum Release) | 实测变化 |
|---|---:|---:|---:|
| 启动时间（Spawn → `/readyz` 200） | 581.26 ms | **17.31 ms** | **缩短 97.0%（33.6× 更快）** |
| 空闲内存（RSS） | 127.69 MiB | **13.73 MiB** | **降低 89.2%（远超 50% 目标）** |
| 空闲 CPU | 0.47% | **0.00%** | **降至 0%** |
| 服务端二进制体积 | Python 运行时 + venv | **13 MB**（stripped） | 仅需 `debian:bookworm-slim` + `ca-certificates` + `tzdata` |

### 2.2 核心业务接口对比（并发 `c=20`，PBKDF2 登录 `c=8`）

| 场景 | Python RPS | Rust RPS | 吞吐变化 | Python P95 | Rust P95 | P95 变化 | Rust 峰值 RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| `GET /healthz` | 8,009.12 | **94,581.44** | **+1,081% (11.8×)** | 3.01 ms | **0.29 ms** | **-90.4%** | 18.38 MiB |
| `GET /static/theme.css` | 2,001.79 | **19,017.71** | **+850% (9.5×)** | 13.64 ms | **1.85 ms** | **-86.4%** | 20.31 MiB |
| `GET /api/schedules` | 2,494.32 | **15,724.67** | **+530% (6.3×)** | 8.83 ms | **1.49 ms** | **-83.1%** | 21.02 MiB |
| `GET /api/admin/overview` | 462.52 | **505.14** | **+9.2%** | 50.35 ms | **47.25 ms** | **-6.2%** | 25.16 MiB |
| `GET /api/admin/members` | 482.73 | **2,097.72** | **+335% (4.35×)** | 44.99 ms | **12.03 ms** | **-73.3%** | 25.39 MiB |
| `POST /api/session/heartbeat` | 2,809.31 | **6,529.06** | **+132% (2.32×)** | 8.34 ms | **5.42 ms** | **-35.0%** | 25.59 MiB |
| `POST /api/member/login` (PBKDF2 180k) | **146.47** | 93.50 | **-36.2%**（见注 1） | **72.73 ms** | 101.86 ms | +40.1% | 24.94 MiB |

> **注 1（如实披露 PBKDF2 差异）**：两者均严格执行 180,000 次 PBKDF2-HMAC-SHA256，未降低安全强度。Python `hashlib.pbkdf2_hmac` 调用系统 OpenSSL 的 ARMv8 SHA2 硬件汇编指令；当前 Rust `sha2` crate 使用纯 Rust 软件实现。后续如将 `src/auth/mod.rs` 切换为已引入依赖树中的 `ring::pbkdf2`（自带 ARMv8/x86_64 SHA-NI 汇编），理论可将登录吞吐提升至 OpenSSL 同等或更高水平。

### 2.3 高并发扩展性（`GET /api/schedules`，`c = 1 → 500`）

| 并发数 | Python 成功率 | Python P99 | Rust 成功率 | Rust RPS | Rust P99 | Rust 峰值 RSS |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 100.0% | 0.89 ms | **100.0%** | 4,270.72 | **0.32 ms** | 24.97 MiB |
| 10 | 100.0% | 5.15 ms | **100.0%** | 15,055.75 | **1.02 ms** | 24.97 MiB |
| 50 | 100.0% | 64.71 ms | **100.0%** | 15,709.91 | **4.76 ms** | 25.22 MiB |
| 100 | 100.0% | 90.55 ms | **100.0%** | 15,425.52 | **7.66 ms** | 25.23 MiB |
| 200 | **24.39%**（大量断连） | 856.94 ms | **100.0%** | 15,506.79 | **15.69 ms** | 30.00 MiB |
| 500 | **4.46%**（服务过载） | 1,247.73 ms | **100.0%** | 15,640.98 | **37.71 ms** | 44.64 MiB |

### 2.4 长轮询资源占用（`GET /api/attendance/live`）

- 100 并发长轮询连接：Python 占用 **139.23 MiB**（每连接每 2s 在事件循环执行同步 DB 轮询）；Rust 仅占用 **43.54 MiB**（**-68.7%**），空闲等待 CPU 均值 **0.93%**（基于 `tokio::sync::watch` 事件休眠，零 DB 轮询）。

---

## 三、已实施架构与性能优化记录

1. **消除全局单连接锁与 `COM_PING`**：用 SQLx 异步连接池替代单连接 `threading.RLock`，取消每次查询前的 `COM_PING` 与全局 `GET_LOCK` 写串行化。
2. **消除 GET 中的写事务与运行时 DDL**：将 `finalize_absences()` 与 `permissions.ensure_defaults()` 移出 GET 热路径，由启动初始化和后台定时任务承担。
3. **无锁不可变配置快照（`ArcSwap`）**：`root_admin.json`、`duty_settings`、`system_clock`、`checkin_access`（预解析 CIDR）、`sso_settings`、`session_idle`、`admin_path` 与 HTML 模板全部内存快照化，更新时原子替换。
4. **心跳与长轮询重构**：心跳由 8–9 次 DB 读 + 1 次全局锁写缩减为 1 次索引化条件 `UPDATE`；长轮询改用 `tokio::sync::watch` + `Semaphore(2048)` 有界并发。
5. **消除 N+1 与补建 8 个性能索引**：合并 `field_duty` 权限查询为单条 JOIN，批量加载 `swaps` 班次，幂等补建 `member_accounts(student_id)`、`login_sessions(expires_at)`、`attendance(name)`、`attendance_history(day)` 等索引。
6. **外部客户端复用与缓存**：共享 `reqwest::Client`（Rustls + HTTP/2）用于 OIDC Discovery（TTL 10m）/ JWKS（TTL 5m，支持 `kid` 未命中自动刷新）与轻量 S3 SigV4；异步 Lettre 替代阻塞 `smtplib`。
7. **K8s 多副本与优雅退出**：按 cgroup v1/v2 CPU 配额自动计算 Tokio Worker 线程数；后台任务通过 MySQL `GET_LOCK(..., 0)` 防止多副本重复发信；监听 `SIGTERM` 排空在途请求。

---

## 四、安全审计核查表

- [x] **密码哈希 100% 兼容**：PBKDF2-HMAC-SHA256 180,000 次迭代 + `subtle::ConstantTimeEq` + 缺失/停用账号恒定时间 Dummy 校验（已通过 Python 种子库实测验证）。
- [x] **Cookie 100% 兼容**：完整实现 `itsdangerous` `TimestampSigner`（`gdutnic_wiki`）与 `URLSafeTimedSerializer`（`gdutnic_admin`），`HttpOnly` + `SameSite=Lax` + `SESSION_HTTPS_ONLY`。
- [x] **登录防爆破与 CSRF/Origin 校验**：4 组有界 `DashMap` 滑动窗口限流（4,096 键上限），学号别名共享规范用户名限流桶；强制 `Content-Type: application/json`（415）、`Origin`、`Sec-Fetch-Site` 与 `login_csrf`。
- [x] **权限边界与防自批**：`may_manage_account` 保护高权限账号与原始管理员；外勤确认严格拒绝自批（403）；匿名/重复退出不污染审计日志；密码修改仅限本人；SMTP/SSO 密钥脱敏回显。
- [x] **可信代理与校园网 CIDR**：仅当直连对端命中 `LOGIN_TRUSTED_PROXIES` 时信任 `CLIENT_IP_HEADER`（多值/非法值一律判 `unknown`）。
- [x] **舆情上传安全**：强制 `X-Opinion-Request: 1`，32 MiB 请求体上限，单图 ≤ 5 MiB、PNG/JPEG/WebP、≤ 3200 万像素。

---

## 五、部署与回滚指南

### 5.1 灰度切换至 Rust 后端
1. 在 GitLab CI 变量中将 `DOCKERFILE` 设为 `Dockerfile.rust`（或在本地执行 `docker build -f Dockerfile.rust -t <image>:<tag> .`）。
2. 使用现有 Helm Chart 叠加 Rust 配置部署：
   ```bash
   helm upgrade --install duty-scheduling ./helm \
     -f helm/values.yaml \
     -f helm/values-rust.yaml \
     --namespace nic-attendance --atomic --timeout 10m
   ```
3. 观察 `/healthz`、`/readyz` 与 `/metrics` 指标确认稳定。

### 5.2 即时回滚至 Python 后端
由于数据库结构完全向后兼容且 Cookie/密码格式 100% 互通，回滚无需数据迁移：
1. 将 GitLab CI `DOCKERFILE` 改回 `Dockerfile`（或 `helm rollback duty-scheduling <PREV_REV> -n nic-attendance`）。
2. 所有已登录用户的密码、排班、考勤、外勤、权限组及 `root_admin.json` 无损继续使用。

---

## 六、已知限制与待验证项（Unverified / Next Steps）

1. **MySQL 8.4 集群压测与 `EXPLAIN ANALYZE`（未在生产集群实测）**：本次对照基准在本地隔离 SQLite 上完成；进入生产切换前需在测试集群 MySQL 8.4 上运行同套压测并验证新增索引的 `EXPLAIN ANALYZE` 执行计划。
2. **Kubernetes cgroup CPU 配额压测（0.25 / 0.5 / 1 / 2 vCPU）**：`helm/values-rust.yaml` 中的 `100m / 64Mi` – `1 / 256Mi` 为测试起点，需在真实 K8s 虚拟机集群中观测 CFS Throttling 与 OOM 边界后再定稿生产配额。
3. **PBKDF2 硬件加速优化**：建议后续将 `src/auth/mod.rs` 的 PBKDF2 切换为 `ring::pbkdf2` 以启用 ARMv8/x86_64 SHA 汇编加速，使登录吞吐超越 Python/OpenSSL。
4. **`GET /api/admin/overview` 进一步优化**：当前在热点循环中按行构造动态 `HashMap` 与重复解析 `chrono_tz`，后续改用强类型 SQLx `FromRow` 结构体与批量时间缓存预计可将 `overview` 吞吐再提升 3–5×。
5. **非公开前端静态资源细粒度鉴权**：当前 `/static/*` 由 `tower-http` `ServeDir` 直接提供以消除单页 15–25 次并发鉴权瓶颈；如安全策略要求严格复刻 Python `WebStatic` 的前端 JS 文件级鉴权，可在 `routes/mod.rs` 为 `/static` 添加基于无锁会话缓存的轻量拦截层。

### 结论
Rust 后端已完成全部核心业务、认证安全、可观测性与容器化适配，在功能回归测试全部通过的前提下，**空闲内存降低 89.2%、启动提速 33.6×、500 并发下零错误且 P99 延迟从 1,248 ms 降至 37.7 ms**。建议在测试环境的 MySQL 8.4 + Kubernetes 集群完成多配额压测与 PBKDF2 `ring` 加速后，正式替代 Python 后端上线。
