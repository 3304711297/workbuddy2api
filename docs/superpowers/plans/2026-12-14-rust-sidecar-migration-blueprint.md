# WorkBuddy2API 反代内核 Rust Sidecar 重构架构蓝图与分阶段迁移计划

> **状态**：Stage 0（基线盘点）→ Stage 2（5-crate Safe Rust Sidecar 迁移、M4 双轨切换与 M5 遗留 Python 运行时退场）**已全部完成**；本文档保留作架构设计与基线归档参考。  
> **遥测账本（已归档）**：[`docs/superpowers/plans/archive/2026-12-14-rust-sidecar-telemetry.json`](archive/2026-12-14-rust-sidecar-telemetry.json)（已按 `--user 3304711297` 记录阶段耗时与审计发现；其中 Python In-Process ASGI 与 Rust Loopback HTTP 基线因测试框架不对等，仅作归档参考，不再宣称跨语言加速比）。  
> **专项裁剪规则**：本项目为异步 HTTP/SSE 反向代理 I/O 场景，明确**跳过** `migrate-to-rust` 中的 `SoA`、`SIMD`、确定性 `PRNG` 与 `LLVM PGO`；仅保留 Stage 0 基线盘点 → Stage 1 六节架构蓝图 → Stage 2 分模块 TDD 迁移 + A/B 差分对拍 + `scripts/telemetry.py` 指标追踪（`legacy_baseline` → `safe_rust`）。

## Global Constraints（迁移硬约束与契约）

1. **多协议外部行为 100% 等价**：OpenAI `/v1/chat/completions`、Anthropic `/v1/messages`、Responses `/v1/responses`、`/v1/models`、`/health`、`/api/rate_limit`（三态 `limited`/`expired`/`ok`）、`/api/usage_summary`、`/api/desensitize_check`、`/api/snapshots`、`/api/checkin/{status,claim}`；真实发往上游的对话请求必须返回 `X-WorkBuddy-Active-Account: <uid>`，未触发真实上游调用的错误响应不得返回该头。
2. **SSE 与首包确认边界**：严格保留 `DeferredHeaderStreamingResponse` 语义——在观测到有效首帧或完成降级/切号前不得提交 HTTP 响应头；断连/取消/异常必须通过 RAII `Drop` 释放并发槽位与探针锁。
3. **多账号调度与防惊群**：`AccountRotator` 调度语义（`off`/`failover`/`roundrobin` + 请求头 `X-WorkBuddy-Account`/`X-WorkBuddy-Strategy` 覆盖）、Half-Open 单飞探针（`Drop` 自动释放，防锁泄漏）、全池冷却返回 **429 + `Retry-After: 5`（不写 `usage.jsonl`）**、11140 三形态（`content` 400 / `account_restricted` 分域连坐 503 + `X-WorkBuddy-Restriction-Hold: 1` / `model_rate` 限流冷却）与单调时钟驱动。
4. **安全、加密与配置热重载**：URL SSRF 校验（禁止私网/回环/CGNAT `100.64.0.0/10`/云元数据，重定向逐跳校验，DNS 解析绑定公网 IP 与 TLS SNI 校验）、`wb_atrest` AES-256-GCM 凭据解密、`desensitize` 脱敏、`settings.json` / `accounts.json` / `model_settings.json` / `model_availability.json` 热重载与 UTF-8 BOM 容错、原子写文件（禁原地截断）。
5. **Windows 构建与工具链红线**：出站 TLS 统一 `reqwest` + `native-tls`（SChannel，严禁引入 `rustls`/`aws-lc-sys` 导致 Windows 强依赖 CMake/NASM）；不修改运行中的 `8787` 链路；不运行 `npm run tauri build`（Stage 2 代码完结后交由仓库主构建）。
6. **源码 Hygiene 与工程规范**：新 Rust 内核 crate 根目录强制 `#![forbid(unsafe_code)]`，单文件目标 `<= 400 LOC`（硬上限 600 LOC），禁止持有同步锁跨 `.await`，禁止对第三方或用户输入使用 `unwrap()`/`expect()`。

---

## 1. Codebase Audit, Legacy Census & Latent Bugs Discovered（基线盘点与缺陷审计）

### 1.1 Stage 0 全量只读基线门禁实测结果（2026-12-14）

| 验证命令 | 实测结果 | 耗时 | 备注 |
|---|---|---:|---|
| `./.venv/Scripts/python.exe -m pytest tests/ -q` | **982 passed**（96 文件 / 825 函数） | 33.91s | 实际基线已由 `AGENTS.md` 记录的 930 增长至 982 |
| `./.venv/Scripts/python.exe tests/run_isolated_tests.py` | **982 passed, 1 warning** | 37.07s | 禁实时 DNS/socket + 临时用户目录 + 清空 `WORKBUDDY*` 变量 |
| `./.venv/Scripts/python.exe scripts/check_premarked_sync.py` | **exit 0**（键集完全一致） | 0.03s | `converter.py::GPT_FALLBACK_MAP` ↔ `billing.rs::GPT_PREMARKED`（7 模型） |
| `npm run check` | **0 errors, 0 warnings** | ~2s | `svelte-check --tsconfig ./tsconfig.json` |
| `npm test`（`node --test` + `vitest`） | **276 passed** + **88 passed**（23 文件） | 2.68s + 3.08s | 实际基线已由 274+63 增长至 276+88 |
| `cd src-tauri && cargo test --locked --quiet` | **156 passed; 0 failed** | 0.34s | 工具链 `rustc 1.99.0` / `cargo 1.99.0` / `Python 3.14.8` |

### 1.2 遗留内核自动化代码普查与宿主边界

经 `scripts/telemetry.py scan-codebase --phase before` 对 10 个核心 `.py` 模块扫描（另计入 `telemetry.py` 不统计 `.cjs` 的 `turing_helper.cjs`）：

| 指标维度 | 实测值（10 个 `.py` 内核文件） | 补充资产 |
|---|---:|---|
| **有效代码行 (`code_loc`)** | **10,252 LOC** | + `turing_helper.cjs` 207 原始行（9,036 B） |
| **注释行 (`comment_loc`) / 密度** | **742 LOC**（**7.2%**） | — |
| **最大单文件 (`max_file_loc`)** | **7,355 LOC**（`converter.py` 原始 **8,261** 行 / 403.7 KB） | 平均文件 **1,099 LOC**，`<= 400 LOC` 占比 **40.0%** |
| **最大嵌套深度 / 平均函数长度** | **13 层** / **28 LOC** | 单文件杂糅传输、协议、调度、SSRF、加解密、持久化 |
| **Stage 0 基准性能 (`legacy_baseline`)** | **2,972.71 ms** / **58.7 MB Peak RSS** | 120 次进程内 ASGI 全流式+模型列表压测（MockTransport） |
| **宿主层 (`src-tauri/src/`)** | 37 个 Tauri commands，~2.7k+ 行 | `proxy.rs`（3,165 行含 66 单测）通过子进程+HTTP+JSONL 托管内核 |
| **内置分发运行时** | `src-tauri/runtime/`（~94 MB） | CPython 3.12 + `fastapi`/`starlette`/`uvicorn`/`httpx` |

各遗留内核文件精确规模（原始行数 / 字节）：
- `converter.py`（8,261 行 / 403,721 B）
- `responses_compat.py`（803 行 / 33,631 B）
- `responses_projection.py`（756 行 / 25,989 B）
- `anthropic_compat.py`（651 行 / 27,696 B）
- `wb_atrest.py`（583 行 / 22,869 B）
- `anthropic_stream.py`（524 行 / 20,789 B）
- `token_refresher.py`（322 行 / 13,618 B）
- `desensitize.py`（310 行 / 12,956 B）
- `turing_helper.cjs`（207 行 / 9,036 B）
- `request_pacer.py`（160 行 / 5,981 B）
- `deepseek_thinking.py`（139 行 / 5,358 B）

### 1.3 审计发现的遗留 Latent Bugs 与并发/架构缺陷（共 12 类高价值发现，均已写入遥测）

| 编号 | 类别 | 问题与精确源码位置 | 对现有/迁移的影响与 Rust 根治方式 |
|---|---|---|---|
| **B-01** | `latent_bug` | **AB-BA 锁序死锁 + 锁内同步刷新**：`converter.py:598->627`（`_ACCOUNTS_FILE_LOCK` → `_RATE_LIMIT_LOCK`）与 `converter.py:4266->4283->3541->598`（`_RATE_LIMIT_LOCK` → `_ACCOUNTS_FILE_LOCK`，且 `L3547` 锁内同步 `get_active_session()` 触发 15s 网络刷新）。 | 并发限流写盘与切号重读可互锁死；Rust 拆分状态快照（`ArcSwap`）与内存限流表（`DashMap`/`parking_lot`），禁止跨锁或持锁 I/O。 |
| **B-02** | `latent_bug` | **混合域池中 11140 分域连坐失效**：`converter.py:3407-3413` `_restriction_pause_remaining()` 为死代码；CN+Global 混合池下 `_RESTRICTION_HOLD_UNTIL=0.0`（`L3396`），`RestrictionHoldMiddleware`（`L2720`）直接放行且 `select_account` 不检查目标账号所在域暂停态。 | CN 触发连坐时继续向剩余 CN 账号派发请求。Rust 在 `AccountRotator` 内直接检查目标账号 realm 暂停剩余时间。 |
| **B-03** | `latent_bug` | **`11140 model_rate` 断链与错误归因污染**：`_classify_11140` 返回 `"model_rate"`（`converter.py:3614`），但 `_is_rate_limit_signal` 拒绝顶层权威码 `11140`（`L4177-4180`）；`_semantic_text` 漏读 `error.data.msg`（`L3878`）；`_openai_error_body`/`_safe_err_raw` 把所有 `11140` 统一改写为内容审核（`L6867,6934`）。 | `11140 model_rate` 既不冷却也不切号；`account_restricted` 漏传错误文案。Rust 拆分为强类型 `ErrorClassification` 枚举。 |
| **B-04** | `latent_bug` | **Half-Open 单飞探针泄漏与无所有权盲释放**：`converter.py:4662-4666` 获取探针后取头异常永久锁死 `_PROBE_INFLIGHT`；`L5405/5755/6098` 未进入生成器即断连漏释放；`L5558/7831` 无所有权令牌盲删探针破坏单飞；`_safe_stream_upstream`（`L6675-6835`）成功从未调 `_clear_account_cooldown`。 | 探针卡死或并发惊群。Rust 用 `ProbeGuard`（含唯一 `token: u64` 与 `Drop` 自动回收 + 租约 TTL）绑入响应 `Stream`。 |
| **B-05** | `latent_bug` | **空流 failover 耗尽全局计数器**：`converter.py:7700-7702` 漏传 `attempt=attempt`，落回单调自增永不清零的 `self._failover_counter`（`L4779`）。 | 累计空流超过 `budget`（1~5 次）后整个进程生命周期内空流 failover 永久失效。Rust 强制要求显式传入请求局部 `attempt`。 |
| **B-06** | `latent_bug` | **单调秒与墙钟毫秒混用 + 冷却淘汰序错误**：`_get_cooldown_reset_ms`（`converter.py:4424-4432`）混用 `time.monotonic()` 秒（`~1e4`）与 epoch ms（`~1.7e12`）；`_ACCOUNT_COOLDOWNS` 满 256 条直接按 `lastSeenMs` 淘汰未先清过期条目（`L3481,4313`）。 | 混合条目排序错误、长冷却被误挤出。Rust 用独立 `Instant` 与 `SystemTime` 新类型隔离时钟域。 |
| **B-07** | `latent_bug` | **`_stream_upstream` 漏非 SSE 200 降级 & 提前屈服首包头**：`converter.py:7381-7383,7697` 未接 `_parse_non_sse_body` 与 `[DONE]`-only 哨兵；`L7624-7627` 在读上游前先 `yield : fallback:` 破坏 `DeferredHeaderStreamingResponse` 延迟头契约。 | 200 HTML/空流被当作成功返回；11102 降级时响应头提前提交且切号无法修正 `X-WorkBuddy-Active-Account`。Rust 用显式 `PreCommit -> Committed` 状态机阻止首包前发注释帧。 |
| **B-08** | `latent_bug` | **协议翻译细微缺陷**：`AnthropicStreamTranslator` 在 `finish_reason` 提前发射 `message_delta` 吞掉末尾 `include_usage` 真实 token（`anthropic_stream.py:262,429,493`）且对已关闭 `tool_use` 块仍发 `input_json_delta`（`L368`）；`desensitize.scan_messages` 解包元组顺序写反（`desensitize.py:163,220`）100% 漏检列表型 `content`；`responses_compat` 伪终止未过滤与 `instructions` 多轮叠罗汉（`responses_compat.py:81,452`）；`deepseek_thinking` 大小写处理前后不一致（`deepseek_thinking.py:42 vs 74`）。 | 迁移初期 A/B 对拍必须明确记录：是“保留原行为”还是“修复后同步校准契约测试”（见 Section 6 确认项）。 |
| **B-09** | `latent_bug` | **跨进程与加密读取断裂**：`BackgroundTokenRefresher._do_refresh` 调 `cred._refresh()` 未持 `cred._lock`（`token_refresher.py:171`）；`wb_atrest` 解密未接入 `converter.py:595` 多账号读取及 Rust `shared.rs:172`（导入加密 `.info` 会失败）；`accounts.json` 跨进程读写无文件锁。 | Rust workspace 抽出 `wb2a-atrest` 共享 crate，一次修复 Sidecar 与 `src-tauri` 双端解密缺口，并增加跨进程文件锁/原子重命名重试。 |
| **B-10** | `performance` | **异步事件循环阻塞**：`_call_failover` 在 event loop 线程下持 `AccountRotator._lock` 执行 15s 同步 `httpx.Client` 刷新 + 20s Node 子进程（`converter.py:4767,5496`）；`_resolve_host_ips` 同步调 `socket.getaddrinfo`（`L1842`）；`load_app_settings`/`_get_turing_device_token` 无锁并发重读与子进程 fork 风暴（`L433,747`）。 | 高并发下冻结整个网关 15~35 秒。Rust 全异步非阻塞网络/DNS/子进程调度 + Singleflight。 |
| **B-11** | `safety` | **生成器未 `aclose()` 泄漏信号量 & 非原子轮转**：`DeferredHeaderStreamingResponse`（`converter.py:5112-5130`）断连未保证 `await iterator.aclose()`，可耗尽 `MAX_CONCURRENCY=5`；`_record_snapshot` 用 `"w"` 原地截断非原子覆盖（`L3099`）；`RequestPacer._next_allowed_time` / `_MODELS_CACHE` / `_SHARED_CLIENTS` / `_uid_refresh_locks` 无界增长。 | Rust `Drop` 自动归还 `Semaphore` 许可、临时文件 + `rename` 原子轮转、有界缓存淘汰。 |
| **B-12** | `architecture` | **8,261 行单文件耦合与 94MB CPython 包袱**：业务高度集中在 `converter.py`，强耦合私有符号测试占比 57%（560/982），且桌面安装包必须捆绑 `src-tauri/runtime` CPython 运行时。 | 通过 Cargo Workspace 解耦为 6 个职责清晰的 crate 与独立 Sidecar 二进制。 |

---

## 2. Target Safe Rust Architecture & Module Graph（目标架构与映射表）

### 2.1 Cargo Workspace 拓扑与路径兼容设计

为同时满足**共享公共 Rust crate（`wb2a-atrest` / `wb2a-types`）**与**不破坏现有 `src-tauri/target/release/workbuddy2api.exe` 产物路径契约**（`scripts/verify_build_artifact.py`、`scripts/app-update/windows.ps1`、`tests/test_release_workflow_contract.test.js`），采用**仓库根 Virtual Workspace + `.cargo/config.toml` 锁定 `target-dir`** 方案：

```text
workbuddy2api/
├── Cargo.toml                          # Virtual Workspace ([workspace], resolver = "2")
├── Cargo.lock                          # 全工作区唯一锁文件（替代原 src-tauri/Cargo.lock）
├── .cargo/
│   └── config.toml                     # [build] target-dir = "src-tauri/target"（相对工作区根）
├── crates/
│   ├── wb2a-types/                     # #![forbid(unsafe_code)] 配置/账号/模型/用量/错误共享类型与BOM工具
│   ├── wb2a-atrest/                    # #![forbid(unsafe_code)] $wbEncrypted AES-256-GCM 解密 + 密钥解析
│   ├── wb2a-protocol/                  # #![forbid(unsafe_code)] 纯无IO协议翻译/Thinking/Projection/脱敏/SSE分帧
│   ├── wb2a-kernel/                    # #![forbid(unsafe_code)] 调度/探针/限流/SSRF/Turing/Axum路由与中间件
│   └── wb2a-sidecar/                   # #![forbid(unsafe_code)] 轻量CLI入口 -> workbuddy2api-core(.exe)
├── src-tauri/                          # 现有桌面宿主 crate（引用 wb2a-types 与 wb2a-atrest，保留既有 Win32 FFI）
│   ├── binaries/                       # 新增：仅追踪 .gitkeep；build-sidecar 拷贝产出于此，bundle.resources 打包
│   └── tauri.conf.json
└── tools/
    └── ab_parity_harness.py            # Stage 2 A/B 差分对拍测试驱动器
```

**依赖方向 DAG（严格无环）**：
`wb2a-types` → `wb2a-atrest` → `wb2a-kernel` → `wb2a-sidecar`  
`wb2a-types` → `wb2a-protocol` → `wb2a-kernel`  
`wb2a-types` + `wb2a-atrest` → `src-tauri`（宿主机直接复用静态解密与 `GPT_PREMARKED` / `AppConfig` 类型真源）

### 2.2 遗留模块 → Rust Crate/Module 映射表（单文件目标 `<= 400 LOC`）

| 遗留文件与核心符号 | 目标 Rust Crate & 模块 | 改造策略与复杂度 / 预估 LOC |
|---|---|---|
| **共享基础**：`converter.py` 配置 BOM 读取、`_atomic_write_json`、`GPT_FALLBACK_MAP`、`MODEL_MAP`、`DEFAULT_MODELS`、`PASSTHROUGH_BODY_KEYS`、`billing.rs::GPT_PREMARKED` | `wb2a-types`: `config.rs`, `accounts.rs`, `models.rs`, `usage.rs`, `error.rs`, `fs_util.rs` | 统一 `read_text_strip_bom` + 临时文件 `sync_all` + `rename`；`GPT_FALLBACK_MAP` 与 `billing.rs` 共用同一 Rust 常量源；每文件 `<= 300 LOC` |
| `wb_atrest.py`（583 LOC） | `wb2a-atrest`: `envelope.rs`, `key_resolver.rs`, `lib.rs` | 用 `aes-gcm` + `sha2` + `base64` + `subtle` 替代纯 Python AES-256-GCM；保留 `sha256(base64_text)`、`WB-AAD\0` 组帧、`WORKBUDDY_AT_REST_KEY` 与 `ELECTRON_RUN_AS_NODE=1` 进程单飞取钥；接入 `src-tauri/shared.rs` 与内核多账号读取；每文件 `<= 280 LOC` |
| `desensitize.py`（310 LOC） | `wb2a-protocol::desensitize` (`mod.rs`, `terms.rs`) | 已确认全部正则**无 lookaround**，可直接用 `regex` crate 编译；注意使用 `chars().next()` / `chars().take(80)` 避免 UTF-8 字节切片 panic；`<= 320 LOC` |
| `deepseek_thinking.py`（139 LOC） | `wb2a-protocol::thinking` | 强类型识别 3 种关闭信号（`thinking.type` / `reasoning_effort` / `chat_template_kwargs.enable_thinking`）与回填；`<= 180 LOC` |
| `anthropic_compat.py`（651 LOC） | `wb2a-protocol::anthropic::req` & `resp` | 拆分为请求转换与响应/用量转换两文件，剔除 `_anthropic_*` sidecar 与客户端用量倒计时正则；每文件 `<= 350 LOC` |
| `anthropic_stream.py`（524 LOC） | `wb2a-protocol::anthropic::stream` | 显式状态机：`ThinkingSealed` 单向密封、`_known_tools` 槽位解析、终端 `finish_reason` 过滤与 `_map_finish_reason`；`<= 380 LOC` |
| `responses_compat.py`（803 LOC） | `wb2a-protocol::responses::req`, `resp`, `stream`, `cache` | 拆为 4 个子模块；有界 LRU/FIFO 256 条历史缓存；`sequence_number` 单调递增值；`input_image` 双形态提取；每文件 `<= 320 LOC` |
| `responses_projection.py`（756 LOC） | `wb2a-protocol::projection` (`mod.rs`, `harness.rs`, `schema.rs`) | 保留 `conservative` / `aggressive` 阈值与顶层 `function.description`（500 字截断）；Schema 裁剪收口到独立模块；每文件 `<= 320 LOC` |
| `converter.py` SSE 工具（L6978-7315, L6279-6546） | `wb2a-protocol::sse` (`line_buffer.rs`, `coalescer.rs`, `schema_coerce.rs`, `error_extract.rs`) | `_SseLineBuffer`、`_sanitize_delta_obj`、`_ReasoningCoalescer`、`_harden_schema_keywords`、保留原始 `int/str` 错误码提取器；每文件 `<= 320 LOC` |
| `request_pacer.py`（160 LOC） | `wb2a-kernel::pacer` | `tokio::sync::Semaphore` + `parking_lot::Mutex<PacerClock>`（按 `Instant` 推进单调槽位 + LRU 上限防模型键泄漏），`PermitGuard` 实现 `Drop` 释放；`<= 240 LOC` |
| `token_refresher.py`（322 LOC） + `converter.py` `CredentialManager`（L464-1318） | `wb2a-kernel::auth` (`manager.rs`, `refresh.rs`, `refresher_task.rs`, `realm.rs`) | `tokio::sync::Mutex` per-UID 单飞刷新 + `dashmap`/分片锁；CN/Global 域名与头路由；`refresh_dead_kind` 写盘 `invalidReason`；每文件 `<= 350 LOC` |
| `turing_helper.cjs`（207 LOC） + `converter.py` L724-782 | `wb2a-kernel::turing` | **受控混合架构**：Rust 接管目录发现（默认禁盘根扫）、供应链严格校验（复刻 `looksLikeSdk` 逻辑）、`tokio::sync::Mutex` 单飞与 600s/60s `Instant` 缓存；子进程执行 `turing_helper.cjs`（新增 `WorkBuddy.exe ELECTRON_RUN_AS_NODE=1` 作为 Node ABI 错配兜底）；`<= 350 LOC` |
| `converter.py` `AccountRotator` / 冷却 / 11140 / 探针（L3297-4867） | `wb2a-kernel::scheduler` (`rotator.rs`, `cooldown.rs`, `restriction.rs`, `probe.rs`, `classify.rs`) | 无 AB-BA 死锁设计；`ProbeGuard` `Drop` 自动释放 `_PROBE_INFLIGHT`；分域连坐 503 vs 全池冷却 429 `Retry-After: 5`；每文件 `<= 350 LOC` |
| `converter.py` SSRF & 多模态图（L1815-2137） | `wb2a-kernel::media` (`ssrf.rs`, `bmp.rs`, `inline.rs`) | 自定义 `reqwest::dns::Resolve` + `redirect::Policy::none()` 手动逐跳（<=5 跳）；复刻 24/32-bit BMP→PNG 转码器复用 `png` crate；每文件 `<= 300 LOC` |
| `converter.py` HTTP 中间件、路由、延迟响应、用量/快照（L2350-3288, L4924-8261） | `wb2a-kernel::server` (`router.rs`, `middleware.rs`, `deferred_stream.rs`, `handlers_chat.rs`, `handlers_mgmt.rs`, `upstream.rs`, `telemetry_io.rs`) | Axum 0.8 路由 + 纯 Tower/Axum 中间件（`OriginGuard`, `LocalHostOnly`, `RestrictionHold`, `BodyLimit` 16MB）；预提交观察窗状态机；原子快照轮转与 RingBuffer 50,000 上限；每文件 `<= 380 LOC` |
| `converter.py::main` CLI | `wb2a-sidecar`: `main.rs`, `cli.rs` | 100% 对齐 `proxy.rs` 与用户 CLI 参数、`WORKBUDDY2API_KEY` 环境变量、非回环无密钥 fail-closed 退出；`<= 280 LOC` |

### 2.3 核心第三方 Crate 选型（复用现有 `Cargo.lock` 家族，零 CMake/NASM）

- **异步运行时与 HTTP 服务端**：`tokio`（`rt-multi-thread`, `macros`, `net`, `time`, `process`, `fs`, `signal`, `sync`）、`axum`（`0.8`）、`hyper`、`tower`、`tower-http`、`http`、`bytes`、`futures-util`、`tokio-util`
- **出站 HTTP 客户端与 TLS**：`reqwest`（`0.13`, `default-features = false`, `features = ["json", "stream", "charset", "http2", "native-tls", "system-proxy"]` — 严格对齐 `src-tauri/Cargo.toml` SChannel 策略；本地与上游请求使用 `.no_proxy()`）
- **加密、校验与图像处理**：`aes-gcm`（`0.10`）、`sha2`（`0.10`，已在 `Cargo.lock`）、`base64`（已在 `Cargo.lock`）、`subtle`（已在 `Cargo.lock`）、`png`（已在 `Cargo.lock`，零 `image` 全家桶膨胀）
- **并发状态、配置热载与日志**：`arc-swap`、`parking_lot`（已在 `Cargo.lock`）、`dashmap`、`serde` + `serde_json`、`regex`（已在 `Cargo.lock`）、`url`（已在 `Cargo.lock`）、`chrono`（已在 `Cargo.lock`）、`clap`、`thiserror`、`tracing` + `tracing-subscriber` + `tracing-appender`
- **测试**：`proptest`、`tokio::test`、`axum::body` / `tower::ServiceExt`（零端口路由器单测）、本地 ephemeral `TcpListener` 假上游测试服务器

### 2.4 `turing_helper.cjs` 与 `wb_atrest.py` 未决风险与架构取舍

1. **`turing_helper.cjs` 取舍（选定：混合受控调用，禁止逆向重写密码学部分）**
   - **依据**：`v3:...` `X-Device-Token` 由闭源 `TuringShieldSDK.dll` + N-API `turing_sdk.node` 生成，强行纯 Rust 重写或直接 FFI 加载未公开 DLL 会触发风控封号或在客户端升级时导致主进程段错误崩溃。
   - **边界**：由 Rust（`wb2a-kernel::turing`）负责候选目录发现、默认关闭盘根扫描、`looksLikeSdk(strict)` 供应链校验、`tokio::sync::Mutex` Singleflight 防子进程风暴、以及 `Instant` 600s/60s 缓存；仅当需要签发新 token 时以受控子进程（`CREATE_NO_WINDOW`、清理 `NODE_OPTIONS`、15~20s 强杀进程树超时）运行 `turing_helper.cjs`。
   - **增量加固**：新增 `WorkBuddy.exe`（`ELECTRON_RUN_AS_NODE=1`）作为 Node 运行时最终回退，解决「用户机器未安装系统 Node 或 Node 主版本与 `turing_sdk.node` ABI 不匹配」的痛点。
   - **未决风险**：若无独立 Node 也未安装官方 WorkBuddy 客户端，或腾讯未来封闭 Electron `RunAsNode` Fuse，将优雅降级为不附带 `X-Device-Token`（与当前 Python 行为一致）。
2. **`wb_atrest.py` 取舍（选定：Pure-Rust AES-256-GCM + 受控 Electron 密钥读取）**
   - **依据**：纯 Python 循环实现的 AES-256-GCM 易于 100% 用 RustCrypto `aes-gcm` 无损替代；但 `atRestSecretKey` 来自官方客户端内建原生模块 `electron_browser_workbuddy_storage.loggerGet()`，必须保留 `ELECTRON_RUN_AS_NODE=1` 子进程读取及 `WORKBUDDY_AT_REST_KEY` 覆盖入口。
   - **未决风险**：需通过逐字节 Golden 测试向量（含 `WB-AAD\0` Framing、object/string 双形态信封、keyId 匹配与降级边界）与 Python `wb_atrest.py` 交叉对拍，确保对 `sha256(base64_utf8_text)`（而非解码后 32 字节）这一非直觉派生逻辑 100% 一致。

---

## 3. API Ergonomics & Call-Site Modernization（关键机制重构对照）

### 3.1 延迟响应头与探针/限流槽位 RAII 化（消除 B-04 / B-07 / B-11）

**Before (`converter.py:5112-5130`, `5396-5405`, `7624-7643`)**：手动维护布尔值 `stream_entered` 与 `try/finally` 释放 `probe_uid`，但断连未 `aclose()` 时生成器挂起泄漏信号量，且无 ownership token 导致盲目误删他人的探针。

**After (Rust `wb2a-kernel`)**：
```rust
pub struct ProbeGuard {
    registry: Arc<ProbeRegistry>,
    key: (String, String),
    token: u64,
}
impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.registry.release_if_owned(&self.key, self.token);
    }
}

pub enum StreamCommitState {
    PreCommit { pending: VecDeque<Bytes> },
    Committed,
}
// 在构造 axum::Response 前，先驱动上游拉取直到拿到首条实质内容或确认终结错误：
// 若观测窗内发生 401/空流/429/带内错，ProbeGuard 与 PermitGuard 随本轮 Attempt 结束自动 Drop，
// 切换新账号重新进入下一轮；一旦决定下发首包，将所有权装入 StreamExt::unfold，
// 连带最终确定的 X-WorkBuddy-Active-Account 头一次性返回 axum Response。
```

### 3.2 锁分层隔离与无阻塞热重载（消除 B-01 / B-10）

- **Before**：`AccountRotator._lock` 跨 `select_account` 同步网络刷新；`_RATE_LIMIT_LOCK` ↔ `_ACCOUNTS_FILE_LOCK` 锁序倒挂。
- **After**：
  - `AppSettingsSnapshot` / `AccountsSnapshot` / `ModelSettingsSnapshot` 使用 `ArcSwap` 只读无锁读取；文件变化监听或 `mtime_ns + size` 校验后后台更新指针，热路径零文件阻塞。
  - `AccountCooldownStore` 与 `RestrictionHoldTracker` 使用极短临界区 `parking_lot::Mutex`（仅内存状态读写，绝不在此锁内读文件或发请求），全部用 `std::time::Instant` 判断过期，响应展示时才换算 `SystemTime` 毫秒。
  - 每个 `uid` 的 token 刷新独立持有 `Arc<tokio::sync::Mutex<()>>`（放于有界 LRU/按账户集合同步清理的表中），彻底消除一账号阻塞全池的问题。

### 3.3 原生 SSRF DNS 绑定与重定向校验（替代 `connect_url` 黑魔法）

- **Before (`converter.py:2049-2057`)**：先解析 IP，再将 URL host 替换为 IP、加 `Host` 头并传 `httpx` 非标准扩展 `sni_hostname`。
- **After (Rust `wb2a-kernel::media::ssrf`)**：实现 `reqwest::dns::Resolve`，在 `resolve(name)` 阶段调用异步 DNS 解析并校验**全部**返回 IP 均满足 `is_public_ip()`（屏蔽私网/回环/链路本地/CGNAT `100.64.0.0/10`/IPv4-mapped IPv6/元数据地址）；配合 `redirect::Policy::none()` + 最多 5 跳手动循环验证 `Location`，`reqwest` 原生用真实域名完成 `native-tls` 证书 SAN 与 SNI 校验并直连已验证 IP。

---

## 4. Test Harness, 982-Test Migration & A/B Differential Parity Strategy

### 4.1 全仓测试资产盘点与分类映射（总计 1,502 条用例）

| 测试层 | 文件数 | 用例数 | 分类与迁移处置策略 |
|---|---:|---:|---|
| **Python 套件 — A. 纯 HTTP 黑盒** | 交叉分布 | **27** (2.7%) | 零 `converter._*` 依赖；直接抽象为跨语言 HTTP 契约测试（同时对拍 Python 与 Rust Sidecar） |
| **Python 套件 — B. 模块公开 API** | 含独立 17 文件 | **339** (34.5%) | 1:1 译为 Rust crate 单测 + `proptest`（`wb2a-protocol`、`wb2a-atrest`、`wb2a-kernel::pacer` 等） |
| **Python 套件 — C. 耦合 `converter._*` 私有符号** | 交叉分布 | **560** (57.0%) | `C1` monkeypatch (238) + `C2` 私有直调 (313) + `C3` 源码白盒 (9) → **不追求在 Python 测 Rust 私有符号**，而是：① 提炼对应状态机规则为 Rust 模块级测试；② 改写为复用假上游服务器的黑盒 HTTP/SSE 契约测试，纳入 A/B 对拍 |
| **Python 套件 — D. 文件与打包契约** | 交叉分布 | **56** (5.7%) | 双轨期间全保留绿灯；Stage 2 末期切换到验证 `workbuddy2api-core.exe` 产物与 `GPT_PREMARKED` Rust 单一真源 |
| **JS 源码/行为契约 (`tests/*.test.js`)** | 40 文件 | **276** | 其中 10 文件直接正则扫描 `converter.py` 源码（如 `--api-key`/`--host`/`--log`/`usage.jsonl`）、2 文件测 `turing_helper.cjs`、8 文件测打包与 Rust IPC；双轨期保持不破，Phase 5 切换源码扫描目标至 `wb2a-sidecar`/`wb2a-kernel` |
| **Vitest 前端 (`tests/**/*.test.ts`)** | 23 文件 | **88** | 验证 Svelte 组件、Store 与 IPC payload，迁移期间保持 100% 全绿 |
| **Rust 后端 (`src-tauri/src/**/*.rs`)** | 7 文件 | **156** | 随着双轨集成与公共 crate 下沉，逐步增加对 Sidecar 二进制发现、健康探活与共用 `wb2a-atrest` 的 Rust 单测 |

### 4.2 A/B 差分对拍方案（Python 原内核 vs Rust Sidecar）

构建独立对拍驱动器 `tools/ab_parity_harness.py`（仅读运行，不修改被测代码）：
1. **对拍拓扑**：
   - 在本机绑定三个临时端口（`127.0.0.1:0`）：`MockUpstream`（确定性剧本服务器，按请求头 `X-Parity-Case` 决定返回正常流/思考混合/工具流/空拒答/非 SSE 200 HTML/11140 三形态/429/401/6004/图片重定向链）、`Python Kernel (converter.py)`、`Rust Sidecar (workbuddy2api-core.exe)`。
   - 双方各分配独立临时 `LOCALAPPDATA` 隔离目录（预置相同 `accounts.json`、`settings.json`、`model_settings.json`，含 UTF-8 BOM 测试用例及 `$wbEncrypted` 加密测试样例）。
2. **输入语料（覆盖 8 大契约域，N >= 120 组确定性用例 + 属性生成）**：
   - **协议翻译等价**：Chat / Anthropic Messages / Responses 流式与非流式（含 DeepSeek thinking 开关、tool_calls index 缺失/浮点/字符串、Anthropic thinking 单向密封、Responses `sequence_number` 与 `projection`）。
   - **调度与状态机**：`off`/`failover`/`roundrobin`、过期时间分层、`X-WorkBuddy-Account`/`Strategy`、Half-Open 单飞并发探针、全池冷却 `429 + Retry-After: 5` + 不写 `usage.jsonl`、11140 分域连坐 `503` vs 内容审核 `400`。
   - **安全与边界**：`LocalHostOnly`、`OriginGuard`、`BodyLimit` 413 分块熔断、Bearer/`x-api-key` 鉴权、SSRF 阻断私网/CGNAT/重定向跳转、BOM 容错。
   - **端点与落盘**：`/health`、`/v1/models`（OpenAI & Anthropic 双形态 + `all`/`available`）、`/api/rate_limit` 三态、`/api/checkin/*`、`usage.jsonl` 13 字段与 `snapshots.jsonl`。
3. **归一化比对准则**：
   - HTTP 状态码 **精确相等**；关键响应头（`X-WorkBuddy-Active-Account`、`Retry-After`、`X-WorkBuddy-Restriction-Hold`、`X-Actual-Model`、`Content-Type`）**精确相等**。
   - JSON / SSE 事件序列逐帧比对，仅对非确定性字段（随机 `id`、`created`、`ts` 毫秒时间戳、真实耗时 `latency_ms`）做类型与结构断言，语义字段必须零差异。
   - 每次对拍结果通过 `scripts/telemetry.py log-parity-run` 写入遥测账本（目标 0 差异）。

---

## 5. Dual-Track Transition, Rollback & Runtime Removal Plan（双轨过渡方案）

### 5.1 切换开关与运行期解耦

1. **双引擎选择开关**：
   - 环境变量优先覆盖：`WORKBUDDY2API_ENGINE=python|rust`（便利用例与用户一键回滚）。
   - `AppConfig`（`settings.json`）新增向后兼容字段：`#[serde(default = "default_kernel_engine")] pub kernel_engine: String`（可选 `"python"` | `"rust"`），旧配置缺省反序列化不报错；前端设置页同步纳入 `AppConfig` 全量 payload（遵守 `AGENTS.md` 整对象覆盖写盘铁律）。
   - **各阶段默认值演进**：
     - 里程碑 M1~M3（开发对拍期）：默认 `"python"`，显式切 `"rust"` 联调与验证；
     - 里程碑 M4（灰度切换期）：全量 A/B 对拍 0 差异后，默认切为 `"rust"`，保留 `"python"` 作为应急一键回退通道，仍保留 `converter.py`；
     - 里程碑 M5（彻底去 Python 期，需用户单独确认放行）：移除 `converter.py` 等 10 个 `.py` 内核文件、`src-tauri/runtime` 内置 CPython、`scripts/prepare_bundle_runtime.py` 及 `tauri.conf.json` 中的 Python 资源映射，安装包瘦身 ~94 MB（仅保留 `workbuddy2api-core.exe` 与 `turing_helper.cjs`）。
2. **`src-tauri` 宿主双轨改造点（最小侵入）**：
   - `proxy.rs::proxy_start`：根据 `engine` 分流；当选择 `"rust"` 时定位 `workbuddy2api-core.exe`（`WORKBUDDY2API_SIDECAR` → `resource_dir/binaries/workbuddy2api-core.exe` → `exe_dir/workbuddy2api-core.exe` → `target/{debug,release}`），传入与 Python 完全相同的 CLI 参数与 `WORKBUDDY2API_KEY` 环境变量，`CREATE_NO_WINDOW`、`proxy.port` 与 `proxy_stdout.log` 重定向机制保持不变。
   - `proxy.rs::orphan_killer`：命令行校验从仅认 `"converter.py"` 放宽为识别 `"converter.py"` **或** 进程名/命令行匹配 `"workbuddy2api-core"`，确保更新脚本与孤儿清理兼容双内核。
   - `scripts/app-update/windows.ps1` 与 `.github/workflows/ci.yml`：构建链通过 `package.json` 的 `beforeBuildCommand` 衔接（或独立 `build-sidecar.mjs`），在 `cargo tauri build` 前编译并拷贝 `workbuddy2api-core.exe` 至 `src-tauri/binaries/`。

---

## 6. Phased Execution Roadmap & Open Questions（分阶段实施路线图）

每个里程碑均严格执行 **TDD 红-绿-重构**（先写失败 Rust 单测与 A/B 对拍用例 → 写最小 Rust 实现 → 跑全量门禁 + 记录 `telemetry.py`）。

| 里程碑 | 核心交付物与对应 Crate | 验收门禁（全部必须绿灯） |
|---|---|---|
| **M1：Workspace 骨架 + `wb2a-types` + `wb2a-atrest`** | 建立根 `Cargo.toml` Virtual Workspace + `.cargo/config.toml`（`target-dir = "src-tauri/target"`）；实现配置/BOM 工具、模型常量、`wb2a-atrest` AES-256-GCM 解密；接入 `src-tauri/shared.rs` 与 `auth.rs` 修复 Rust 端加密 `.info` 导入漏洞。 | `cargo test --workspace --locked`；Python 生成的多组 `$wbEncrypted` 向量由 Rust 100% 字节级对拍解密通过；现有 982 pytest / 276 JS / 88 Vitest 全绿。 |
| **M2：纯协议核 `wb2a-protocol`（无 I/O）** | 实现 `desensitize`、`deepseek_thinking`、`anthropic_{req,resp,stream}`、`responses_{req,resp,stream,cache}`、`responses_projection`、`sse`（`LineBuffer`/`ReasoningCoalescer`/`SchemaCoerce`）及 `proptest` 属性测试（含 UTF-8 多字节、中文截断、交错工具流、嵌套 schema）。 | `cargo clippy --workspace --all-targets -- -D warnings` 0 告警；`wb2a-protocol` 全量单测 + 339 条等价于 Python B 类用例的跨语言 Golden 对拍 100% 通过。 |
| **M3：异步引擎 `wb2a-kernel` + `wb2a-sidecar`** | 实现 `CredentialManager`（per-UID 单飞刷新 + CN/Global + 死信写盘）、`RequestPacer`、`TuringTokenProvider`（Rust 校验 + 子进程单飞 + `WorkBuddy.exe` 兜底）、`AccountRotator`（RAII `ProbeGuard` + 429 + 11140 分域连坐）、SSRF `DnsResolver` + BMP→PNG、Axum 路由/中间件/`DeferredHeaderStreamingResponse`、`workbuddy2api-core.exe`。 | `cargo test --workspace --locked`；运行 `tools/ab_parity_harness.py` 完成 >=120 条场景 A/B 差分对拍 **0 差异**；记录 `safe_rust` 基准耗时与 Peak RSS 至 `telemetry.py`。 |
| **M4：宿主双轨集成与桌面灰度切换** | `src-tauri` 接入 `kernel_engine` 双轨启停与孤儿识别、`src-tauri/binaries/` 资源打包、更新脚本 `windows.ps1` 与 `ci.yml` 适配；完成真机桌面控制台联调；将默认引擎切换为 `"rust"`（保留 `"python"` 回滚）。 | 全部现有门禁（pytest + isolated + premarked + svelte-check + node --test + vitest + `cargo test --workspace --locked` + `cargo clippy`）全绿；前端 `proxy_test_chat`/用量/快照/签到/热重载在 Rust Sidecar 下闭环验证。 |
| **M5：清理 Python 运行时（独立审批后执行）** | 彻底下线 10 个 `.py` 内核文件与 `src-tauri/runtime`；更新 `scripts/verify_build_artifact.py`、`tests/*.test.js` 源码契约目标与 `tauri.conf.json`；保留并迁移 982 条中全部非过时黑盒 HTTP 契约测试为纯外部测试；生成 `migration_infographic.html` 终版报告。 | CI 全平台绿色；NSIS 安装包由 `verify_build_artifact.py` 验真通过（体积剔除 ~94MB Python 运行时，且 `workbuddy2api-core.exe` 就位）。 |

### 待确认架构决策（Open Questions — 请确认后启动 M1）

1. **Workspace 布局选择**：蓝图推荐在**仓库根目录**建立 Virtual Workspace 并用 `.cargo/config.toml` 将 `target-dir` 固定在 `src-tauri/target`（优点：同时兼容 `verify_build_artifact.py`、`windows.ps1` 产物路径，且让 `src-tauri` 直接共用 `wb2a-atrest` 修复加密 `.info` 漏洞；代价：`src-tauri/Cargo.lock` 会上移至仓库根 `Cargo.lock` 并需同步调整 `ci.yml`/`release.yml` 的缓存工作目录）。是否确认采用该方案？
2. **审计发现的 9 个 Python 潜藏 Bug 的处理策略（如 `B-02` 混合域 11140 绕过、`B-03` 11140 `model_rate` 断链、`B-08` Anthropic 流式末帧 `include_usage` 被吞与 `scan_messages` 解包漏检）**：建议在 M1~M3 实现 Rust 时**按规格修复这些明确缺陷**，并在 A/B 对拍表与对应测试中显式标注“Rust 修正项（旧 Python 行为存在已知 Bug）”；还是要求前几轮先 Bug-for-Bug 100% 复刻，切换后再统一修？
3. **`turing_helper.cjs` 运行时策略**：确认采用「Rust 接管目录发现 + 严格供应链校验 + Singleflight/缓存 + 受控子进程执行 `turing_helper.cjs`（并增加 `WorkBuddy.exe ELECTRON_RUN_AS_NODE=1` 兜底）」方案，保留 `turing_helper.cjs` 为唯一内置非 Rust 辅助脚本。
4. **双轨默认引擎窗口**：确认 M1~M3 默认 `"python"`、M4 经全量 A/B 对拍清零后默认切 `"rust"`（保留 `"python"` 回滚）、M5 经单独确认后再移除 `converter.py` 与 `src-tauri/runtime`。

---

## 附录 A：全量 96 个 Python 测试文件（982 用例）及 JS/Rust 内核契约映射明细

> 数量格式：`函数数(pytest展开用例数)`；`C` 拆解 `[C1_monkeypatch / C2_直调私有 / C3_内部源码白盒]`。
> 迁移处置：**A（HTTP 黑盒）** 与 **独立 B（子模块公开 API）** 直接译为 Rust/跨语言测试；**C（私有符号耦合）** 拆解为 `wb2a-kernel` 状态机单测 + 假上游 HTTP 对拍；**D（文件/打包契约）** 双轨期保持绿灯，M5 随下线同步切换。

| # | 测试文件 | 函数(用例) | A HTTP黑盒 | B 公开API | C 私有符号 `[C1/C2/C3]` | D 文件打包 | 主要耦合符号 / 迁移处置 |
|---:|---|---:|---:|---:|---:|---:|---|
| 1 | `tests/test_all_cooldown_429_retry_after.py` | 4(4) | 0 | 0 | 4(4) `[4/0/0]` | 0 | `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE`, `_ACCOUNT_ROTATOR`, `_PROBE_INFLIGHT`；可迁为独立 HTTP 429 黑盒 |
| 2 | `tests/test_anthropic_compat.py` | 37(42) | 0 | 37(42) | 0 | 0 | `anthropic_compat`, `anthropic_stream`, `PASSTHROUGH_BODY_KEYS`；直接保留/1:1 迁 Rust |
| 3 | `tests/test_anthropic_endpoint.py` | 5(5) | 5(5) | 0 | 0 | 0 | `TestClient(app)` + mock `httpx.AsyncClient` + `CONFIG["cred"]`；改用真实假上游服务器即可跨语言黑盒 |
| 4 | `tests/test_anthropic_interleaved_tool_calls.py` | 8(8) | 0 | 8(8) | 0 | 0 | `AnthropicStreamTranslator`；纯模块单测，1:1 迁 `wb2a-protocol` |
| 5 | `tests/test_anthropic_thinking_sidecar.py` | 1(1) | 0 | 1(1) | 0 | 0 | `anthropic_compat`；纯模块单测，1:1 迁 `wb2a-protocol` |
| 6 | `tests/test_assistant_tool_call_without_content.py` | 3(3) | 0 | 3(3) | 0 | 0 | `desensitize`, `responses_projection`；纯模块单测，1:1 迁 `wb2a-protocol` |
| 7 | `tests/test_at_rest_crypto.py` | 21(23) | 0 | 21(23) | 0 | 0 | `wb_atrest`（20/22）+ `CredentialManager`（1 函数读 `accounts.json`） |
| 8 | `tests/test_audit_python_fixes.py` | 10(10) | 2(2) | 1(1) | 7(7) `[5/2/0]` | 0 | A: 401/400；B: `RequestPacer`；C: `_shared_client_ctx`, `_get_rotator`, `_check_auth`, `_PROBE_INFLIGHT` |
| 9 | `tests/test_blank_refusal_retry.py` | 17(17) | 0 | 0 | 17(17) `[13/3/1]` | 0 | `_shared_client_ctx`, `_get_rotator`, `_is_blank_refusal`, `_failover_jitter`；重写为 HTTP 重试黑盒 |
| 10 | `tests/test_body_limit_and_ua.py` | 8(8) | 3(3) | 4(4) | 1(1) `[0/1/0]` | 0 | A: `/v1/*` 体积限制；B: `RequestBodyLimitMiddleware`；C: `_get_user_agent` |
| 11 | `tests/test_bom_tolerant_config_reads.py` | 12(12) | 0 | 2(2) | 8(8) `[5/3/0]` | 2(2) | C: `_settings_cache`, `_accounts_cache`, `_active_uid`；D: Rust `read_text_strip_bom` 检查 |
| 12 | `tests/test_bundle_runtime_contract.py` | 14(14) | 0 | 0 | 0 | 14(14) | `prepare_bundle_runtime.py` + `tauri.conf.json` + `.gitignore` + `src-tauri/runtime/README.md` |
| 13 | `tests/test_checkin_endpoint.py` | 7(7) | 1(1) | 0 | 6(6) `[0/6/0]` | 0 | A: 无凭据 503；C: 读/清 `_RATE_LIMIT_STATE` 并测 `/api/checkin/*` |
| 14 | `tests/test_client_usage_hint_strip.py` | 21(21) | 0 | 21(21) | 0 | 0 | `anthropic_compat`；纯子模块单测，1:1 迁 `wb2a-protocol` |
| 15 | `tests/test_content_policy_11140.py` | 8(8) | 4(4) | 0 | 4(4) `[0/4/0]` | 0 | A: 三协议 11140 HTTP 响应；C: `_is_content_policy_violation`, `_safe_err_raw`, `_err_event`, `_RATE_LIMIT_STATE` |
| 16 | `tests/test_converter.py` | 30(30) | 1(1) | 8(8) | 21(21) `[6/15/0]` | 0 | A: 回环 Host；B: `MODEL_MAP`/`DEFAULT_MODELS`/`CredentialManager`；C: `_MODELS_CACHE`, `_fetch_remote_models`, `_record_usage` |
| 17 | `tests/test_credential_readiness_and_singleflight.py` | 3(3) | 0 | 1(1) | 2(2) `[1/1/0]` | 0 | B: `AccountRotator`；C: `_get_credential_readiness`, `_accounts_file` |
| 18 | `tests/test_credential_rotation.py` | 6(6) | 0 | 0 | 6(6) `[6/0/0]` | 0 | `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE`, `_ACCOUNT_ROTATOR`, `_is_account_cooldown` |
| 19 | `tests/test_credit_exhausted_and_rate_limit_taxonomy.py` | 36(40) | 0 | 2(2) | 34(38) `[2/32/0]` | 0 | `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE`, `_is_credit_exhausted_signal`, `_is_account_fault_signal`, `_credit_exhausted_reset` |
| 20 | `tests/test_deepseek_thinking.py` | 24(24) | 0 | 24(24) | 0 | 0 | `deepseek_thinking` 公开函数；1:1 迁 `wb2a-protocol` |
| 21 | `tests/test_desensitize.py` | 17(17) | 0 | 17(17) | 0 | 0 | `desensitize` 公开函数；1:1 迁 `wb2a-protocol` |
| 22 | `tests/test_desensitize_brands.py` | 4(4) | 0 | 4(4) | 0 | 0 | `desensitize.desensitize_body`；1:1 迁 `wb2a-protocol` |
| 23 | `tests/test_device_token.py` | 5(5) | 0 | 0 | 4(4) `[4/0/0]` | 1(1) | C: `_get_turing_device_token`, `_TURING_*`；D: `turing_helper.cjs` 存在性 |
| 24 | `tests/test_empty_stream_sentinel.py` | 10(10) | 0 | 1(1) | 9(9) `[0/9/0]` | 0 | B: `UpstreamEmptyStreamError`；C: `_collect_stream`, `_has_stream_payload` |
| 25 | `tests/test_env_compat.py` | 6(6) | 0 | 0 | 6(6) `[0/5/1]` | 0 | `_env_compat` 及源码扫描确保无裸读旧环境变量 |
| 26 | `tests/test_expiry_tier_rotation.py` | 3(3) | 0 | 2(2) | 1(1) `[0/1/0]` | 0 | B: `AccountRotator`；C: `_parse_expiry_timestamp` |
| 27 | `tests/test_fallback_observability.py` | 6(6) | 0 | 0 | 6(6) `[6/0/0]` | 0 | `_FALLBACK_CAP`, `_FALLBACK_EVENTS`, `_record_fallback_event` |
| 28 | `tests/test_fast_mode_and_gpt_fallback.py` | 13(19) | 0 | 2(2) | 11(17) `[8/3/0]` | 0 | B: `PASSTHROUGH_BODY_KEYS`/`MODEL_MAP`；C: `_availability_file`, `_effective_unavailable`, `_RATE_LIMIT_STATE` |
| 29 | `tests/test_find_auth_file_safety.py` | 5(5) | 0 | 5(5) | 0 | 0 | `converter.find_auth_file` + mock 公开 `converter.auth_dirs` |
| 30 | `tests/test_harness_block_strip.py` | 8(8) | 0 | 8(8) | 0 | 0 | `responses_projection`（含 `_strip_harness_blocks`）；1:1 迁 `wb2a-protocol` |
| 31 | `tests/test_header_override_and_cooldown_probe.py` | 16(16) | 0 | 0 | 16(16) `[16/0/0]` | 0 | `_PROBE_INFLIGHT`, `_acquire_probe`, `_release_probe`, `_ACCOUNT_COOLDOWNS` |
| 32 | `tests/test_image_fetch_binding.py` | 3(9) | 0 | 0 | 3(9) `[1/2/0]` | 0 | `_resolve_public_connect_ip`, `_url_is_safe_for_fetch`, `_url_to_data_uri` |
| 33 | `tests/test_model_availability.py` | 12(12) | 0 | 0 | 11(11) `[9/2/0]` | 1(1) | C: `_effective_unavailable`, `_availability_cache`, `_fetch_remote_models`；D: `check_premarked_sync.py` 对拍 `billing.rs` |
| 34 | `tests/test_model_effort_matrix.py` | 18(18) | 0 | 0 | 0 | 18(18) | 静态检查 `billing.rs` (`EFFORT_CATALOG`), `ModelsView.svelte`, `ModelEditModal.svelte`, `converter.py` |
| 35 | `tests/test_model_normalization_and_error_shape.py` | 10(13) | 0 | 0 | 10(13) `[7/3/0]` | 0 | `_normalize_model_name`, `_openai_error_body`, `_anthropic_error_body`, `_RATE_LIMIT_STATE` |
| 36 | `tests/test_model_unavailable_recording.py` | 7(8) | 0 | 0 | 7(8) `[7/0/0]` | 0 | `_availability_cache`, `_availability_sig`, `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE` |
| 37 | `tests/test_night_promo_and_badges.py` | 1(1) | 1(1) | 0 | 0 | 0 | 零打桩直测 `GET /api/rate_limit`（`nightWindow` & UTC+8 `serverTime`） |
| 38 | `tests/test_non_sse_200_body_fallback.py` | 10(10) | 0 | 1(1) | 9(9) `[0/9/0]` | 0 | B: `UpstreamInBandError`；C: `_collect_stream` |
| 39 | `tests/test_official_error_codes.py` | 5(41) | 0 | 0 | 5(41) `[0/5/0]` | 0 | `_is_account_fault_signal`, `_is_credit_exhausted_signal` |
| 40 | `tests/test_origin_guard.py` | 20(74) | 6(9) | 10(61) | 4(4) `[0/4/0]` | 0 | A: `TestClient(app)`；B: `OriginGuardMiddleware` ASGI 单测；C: `_is_allowed_origin` |
| 41 | `tests/test_p0_fixes.py` | 10(10) | 0 | 0 | 10(10) `[2/8/0]` | 0 | `_collect_stream`, `_pseudo_stream_response`, `_accounts_file` |
| 42 | `tests/test_p0_token_refresh_uid_binding.py` | 1(1) | 0 | 1(1) | 0 | 0 | `CredentialManager` 刷写 `accounts.json` uid 绑定 |
| 43 | `tests/test_p1_bounds.py` | 2(2) | 0 | 0 | 2(2) `[1/1/0]` | 0 | `_RATE_LIMIT_CAP`, `_RATE_LIMIT_STATE`, `_record_rate_limit`, `_stream_upstream`, `_log_payload` |
| 44 | `tests/test_p1_perf.py` | 4(4) | 0 | 0 | 4(4) `[1/3/0]` | 0 | `_TURING_TOKEN_CACHE`, `_get_turing_device_token`, `_shared_client`, `_RATE_LIMIT_STATE` |
| 45 | `tests/test_p1_usage_ring.py` | 3(3) | 0 | 0 | 3(3) `[3/0/0]` | 0 | `_USAGE_RING`, `_USAGE_RING_SOURCE`, `_USAGE_RING_POS`, `_record_usage` |
| 46 | `tests/test_p2_boundary_fixes.py` | 5(5) | 0 | 0 | 5(5) `[4/1/0]` | 0 | `_MODELS_CACHE`, `_availability_cache`, `_mark_model_*`, `_record_fallback_event` |
| 47 | `tests/test_p2_cred_lock.py` | 3(3) | 0 | 0 | 3(3) `[3/0/0]` | 0 | `_get_turing_device_token`, `_read_all_accounts` |
| 48 | `tests/test_p2_desense_check.py` | 4(4) | 1(1) | 3(3) | 0 | 0 | A: `POST /api/desensitize_check` 401；B: `desensitize.scan_messages` |
| 49 | `tests/test_p2_env_failsafe.py` | 4(4) | 0 | 0 | 4(4) `[0/4/0]` | 0 | `_safe_int`, `_safe_float`, `_env_int`, `_env_float` |
| 50 | `tests/test_p2_fixes.py` | 5(5) | 0 | 0 | 5(5) `[1/4/0]` | 0 | `_MODELS_CACHE`, `_fetch_remote_models`, `_accounts_file` |
| 51 | `tests/test_p3_pacer_hot.py` | 3(3) | 0 | 1(1) | 2(2) `[2/0/0]` | 0 | B: `RequestPacer.sync_limits`；C: `_REQUEST_PACER`, `_get_pacer` |
| 52 | `tests/test_p3_responses_call_id.py` | 2(2) | 0 | 2(2) | 0 | 0 | `responses_compat.responses_request_to_chat`；纯子模块单测 |
| 53 | `tests/test_p3_tool_id.py` | 3(3) | 0 | 3(3) | 0 | 0 | `anthropic_compat.translate_anthropic_request`；纯子模块单测 |
| 54 | `tests/test_perf_and_hotpath_optimizations.py` | 6(6) | 0 | 1(1) | 5(5) `[3/2/0]` | 0 | B: `AccountRotator`；C: `_accounts_cache`, `_model_settings_cache`, `_SNAP_LINE_COUNT` |
| 55 | `tests/test_rate_limit_auth.py` | 5(5) | 0 | 4(4) | 1(1) `[0/0/1]` | 0 | B: 直调 `api_rate_limit()`；C: `inspect.getsource(_check_auth)` |
| 56 | `tests/test_rate_limit_endpoint.py` | 8(8) | 0 | 0 | 8(8) `[0/8/0]` | 0 | 通过 `TestClient` 测 `/api/rate_limit` 但读写 `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE`, `_record_rate_limit` |
| 57 | `tests/test_realm_backend_routing.py` | 8(8) | 0 | 0 | 8(8) `[4/4/0]` | 0 | `_backend_for_auth`, `_upstream_url`, `_MODELS_TRANSPORT_OVERRIDE`, `_shared_client_ctx` |
| 58 | `tests/test_realm_routing_wiring.py` | 2(2) | 0 | 0 | 0 | 2(2) | 静态校验 `auth.rs` / `billing.rs` 与 `converter.py` 的区域路由接线 |
| 59 | `tests/test_reasoning_coalescer.py` | 11(11) | 0 | 0 | 11(11) `[0/11/0]` | 0 | `_ReasoningCoalescer`, `_SseLineBuffer`, `_encode_sse_chunk`, `_sanitize_delta_obj` |
| 60 | `tests/test_refresh_failure_dead_kind.py` | 9(16) | 0 | 0 | 9(16) `[7/2/0]` | 0 | `_refresh_dead_kind`, `_refresh_failure_detail`, `_accounts_cache`, `_log` |
| 61 | `tests/test_request_pacer.py` | 10(10) | 0 | 10(10) | 0 | 0 | `request_pacer.RequestPacer`；纯子模块单测 |
| 62 | `tests/test_responses_api.py` | 15(15) | 0 | 14(14) | 1(1) `[1/0/0]` | 0 | B: `responses_compat` 转换单测；C: 1 条 E2E 打桩 `_cred`/`_get_rotator` |
| 63 | `tests/test_responses_chat_shape_fidelity.py` | 6(6) | 0 | 6(6) | 0 | 0 | `responses_compat.responses_request_to_chat`；纯子模块单测 |
| 64 | `tests/test_responses_previous_response_not_found.py` | 1(1) | 0 | 0 | 1(1) `[1/0/0]` | 0 | 打桩 `_cred`, `_get_rotator` 测 `POST /v1/responses` 400 |
| 65 | `tests/test_responses_projection.py` | 11(11) | 0 | 11(11) | 0 | 0 | `responses_projection.project_responses_chat_body`；纯子模块单测 |
| 66 | `tests/test_responses_stream_cache_safety.py` | 3(3) | 0 | 3(3) | 0 | 0 | `responses_compat` (`ResponsesStreamConverter`, `cache_response_messages`)；纯子模块单测 |
| 67 | `tests/test_safe_stream_precommit_pure.py` | 1(1) | 0 | 0 | 1(1) `[1/0/0]` | 0 | `_safe_stream_upstream`, `_shared_client_ctx` |
| 68 | `tests/test_schema_keyword_hardening.py` | 4(4) | 0 | 0 | 4(4) `[1/3/0]` | 0 | `_harden_schema_keywords`, `_harden_tools_schema`, `_shared_client`, `_get_rotator` |
| 69 | `tests/test_settings_hot_reload.py` | 9(9) | 0 | 0 | 9(9) `[9/0/0]` | 0 | `_settings_sig`, `_settings_cache`, `_ACCOUNT_ROTATOR`, `_get_rotator` |
| 70 | `tests/test_snapshots.py` | 5(5) | 0 | 1(1) | 4(4) `[0/4/0]` | 0 | B: reload 检查 `CONFIG` 默认值；C: `_record_snapshot` |
| 71 | `tests/test_snapshots_api.py` | 3(3) | 0 | 2(2) | 1(1) `[0/1/0]` | 0 | B: 直调 `api_snapshots()`；C: `_record_snapshot` |
| 72 | `tests/test_snapshots_cli.py` | 3(3) | 0 | 0 | 3(3) `[0/3/0]` | 0 | `_snapshot_settings_from_args` |
| 73 | `tests/test_snapshots_excerpt.py` | 4(4) | 0 | 0 | 4(4) `[0/3/1]` | 0 | `_snapshot_excerpt` + `converter.py` 调用点源码计数 |
| 74 | `tests/test_snapshots_stream_resp.py` | 1(1) | 0 | 0 | 1(1) `[0/1/0]` | 0 | `_SNAP_CTX`, `_pseudo_stream_response` |
| 75 | `tests/test_snapshots_wire.py` | 3(3) | 0 | 0 | 3(3) `[0/1/2]` | 0 | `_SNAP_CTX`, `_record_usage` + `converter.py` 源码接线断言 |
| 76 | `tests/test_stream_cache_tokens.py` | 5(5) | 0 | 0 | 5(5) `[4/0/1]` | 0 | `_shared_client_ctx`, `_stream_upstream`, `_USAGE_RING*` + 源码漏斗断言 |
| 77 | `tests/test_stream_safety_and_scope_audit.py` | 3(3) | 0 | 0 | 3(3) `[3/0/0]` | 0 | `_safe_stream_upstream`, `_stream_upstream`, `_shared_client_ctx` |
| 78 | `tests/test_stream_timeout_contract.py` | 4(4) | 0 | 1(1) | 3(3) `[0/3/0]` | 0 | B: `AccountRotator`；C: `_SHARED_TIMEOUT_DEFAULT`, `_get_default_shared_timeout`, `_ACCOUNT_COOLDOWNS` |
| 79 | `tests/test_stream_usage_finalization.py` | 5(6) | 0 | 0 | 5(6) `[5/0/0]` | 0 | `_shared_client_ctx`, `_stream_upstream`, `_record_usage` |
| 80 | `tests/test_token_refresher.py` | 11(11) | 0 | 11(11) | 0 | 0 | `token_refresher.BackgroundTokenRefresher`；纯子模块单测 |
| 81 | `tests/test_token_revoked_and_checkin_503.py` | 9(9) | 0 | 0 | 9(9) `[9/0/0]` | 0 | `_shared_client_ctx`, `_accounts_cache`, `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE` |
| 82 | `tests/test_tool_call_index_and_tool_result_media.py` | 13(13) | 0 | 7(7) | 6(6) `[0/6/0]` | 0 | B: `anthropic_compat`/`anthropic_stream`/`responses_compat`；C: `_collect_stream`, `_tool_call_index` |
| 83 | `tests/test_tool_calls_missing_usage_recording.py` | 6(14) | 0 | 0 | 6(14) `[4/2/0]` | 0 | `_shared_client`, `_get_rotator`, `_usage_requested`, `_has_usage_payload` |
| 84 | `tests/test_traecode_desensitize.py` | 3(3) | 0 | 3(3) | 0 | 0 | `desensitize`；纯子模块单测 |
| 85 | `tests/test_truncated_stream_sentinel.py` | 11(11) | 0 | 8(8) | 3(3) `[3/0/0]` | 0 | B: `responses_compat` 流截断状态；C: `_shared_client_ctx`, `_stream_upstream`, `_record_usage` |
| 86 | `tests/test_unavailable_recording_all_endpoints.py` | 6(6) | 0 | 0 | 6(6) `[6/0/0]` | 0 | 打桩 `_availability_cache`, `_ACCOUNT_COOLDOWNS`, `_RATE_LIMIT_STATE` 测三协议落盘 |
| 87 | `tests/test_upstream_restriction_hold.py` | 25(26) | 0 | 0 | 25(26) `[0/25/0]` | 0 | `_RESTRICTION_*`, `_classify_11140`, `_note_account_restriction`, `_reset_restriction_state` |
| 88 | `tests/test_upstream_watch.py` | 6(6) | 0 | 0 | 0 | 6(6) | `tools/check-upstream.py` 巡检逻辑与配置校验 |
| 89 | `tests/test_upstream_watch_54_accounts.py` | 4(4) | 0 | 0 | 4(4) `[4/0/0]` | 0 | `_accounts_cache`, `_get_turing_device_token`, `_record_rate_limit`, `_read_all_accounts` |
| 90 | `tests/test_upstream_watch_54_protocol.py` | 12(16) | 0 | 3(3) | 9(13) `[6/3/0]` | 0 | B: `desensitize`/`responses_compat`/`anthropic_compat`；C: `_shared_client_ctx`, `_cred`, `_get_rotator`, `_ensure_intl_system` |
| 91 | `tests/test_upstream_watch_55.py` | 14(21) | 0 | 0 | 14(21) `[14/0/0]` | 0 | `_MODELS_TRANSPORT_OVERRIDE`, `_shared_client_ctx`, `_cred`, `_get_rotator`, `_PROBE_INFLIGHT` |
| 92 | `tests/test_usage_cache_tokens.py` | 13(13) | 0 | 0 | 13(13) `[4/7/2]` | 0 | `_usage_cache_counts`, `_record_usage`, `_USAGE_RING*` + 源码 5 处接线与隔离检查 |
| 93 | `tests/test_usage_endpoint.py` | 10(10) | 0 | 2(2) | 8(8) `[5/3/0]` | 0 | B: 直调 `api_usage_summary()`；C: `_BILLING_TRANSPORT_OVERRIDE`, `_load_active_session`, `_parse_usage_payload` |
| 94 | `tests/test_verify_build_artifact.py` | 12(12) | 0 | 0 | 0 | 12(12) | `scripts/verify_build_artifact.py`（主程序内嵌检验 + NSIS 载荷 `converter.py` & `runtime/python.exe`） |
| 95 | `tests/test_vision_inlining.py` | 12(24) | 0 | 0 | 12(24) `[7/5/0]` | 0 | `_resolve_host_ips`, `_url_is_safe_for_fetch`, `_url_to_data_uri`, `_inline_remote_images` |
| 96 | `tests/test_wsl_and_tool_repair.py` | 10(10) | 0 | 1(1) | 9(9) `[2/7/0]` | 0 | B: WSL 扫描隔离；C: `_is_wsl`, `_wsl_win_local_appdata`, `_validate_tool_calls`, `_log_payload`, `_record_usage` |
| **合计** | **96 文件** | **825(982)** | **24(27)** | **281(339)** | **464(560)** | **56(56)** | A=2.7%, B=34.5%, C=57.0% `[238/313/9]`, D=5.7% |

> 说明：直接执行 `pytest tests/ --collect-only -q` 时因 `test_empty_stream_sentinel.py` 依赖 `PYTHONPATH=.` 会少收集 1 文件 10 用例（显示 972）；以仓库根 `PYTHONPATH`（`./.venv/Scripts/python.exe -m pytest tests/ -q`）实际运行为 **96 文件 982 passed**。

### JS/Rust 侧对内核的强耦合契约文件（M4/M5 须同步迁移断言目标）
- **10 个直接扫描 `converter.py` 源码的 `node --test` 文件**：`test_api_key_management.test.js`、`test_frontend_ux_round2.test.js`、`test_lan_access.test.js`、`test_log_level_config.test.js`、`test_multi_account_rotation.test.js`、`test_secret_injection.test.js`、`test_secret_precedence.test.js`、`test_settings_payload_contract.test.js`、`test_usage_events_frontend.test.js`、`test_app_update_contract.test.js`。
- **2 个直测 `turing_helper.cjs` 文件**：`test_turing_findsdk_chain.test.js`、`test_turing_security.test.js`（长期保留）。
- **9 个打包与宿主桥接契约文件**：`test_bundle_runtime_workflow_contract.test.js`、`test_release_workflow_contract.test.js`、`test_frontend_capability_parity.test.js`、`test_ipc_contract_and_csp.test.js`、`test_log_rotation_contract.test.js`、`test_lan_semantics.test.js`、`test_model_tags_and_dynamic_billing.test.js`、`test_models_context_window_contract.test.js`、`test_models_sort_filter.test.js`（注：`node --test` 实际按 40 文件共 276 用例运行）。
- **`src-tauri` 156 个 Rust 单测**：`proxy.rs`（66，含 `converter.py` 孤儿上爬、日志轮转、Python 解析顺序与 3 协议探测）、`update.rs`（32）、`billing.rs`（18）、`lib.rs`（17）、`agents.rs`（13）、`auth.rs`（5）、`shared.rs`（5）。

