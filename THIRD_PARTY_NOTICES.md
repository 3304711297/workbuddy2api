# Third-Party Notices / 第三方组件与代码致谢

本仓库（workbuddy2api）包含从下列 MIT 许可项目中移植或借鉴的代码。依照 MIT 许可证的保留版权声明与许可声明之条件，在此集中列出各上游项目的版权信息、借鉴范围与移植说明。

---

## 1. xiaofan6ya/workbuddy2api（原仓已 404，迁移延续为 xiaofan6ya/wb2api）

- **上游仓库**：<https://github.com/xiaofan6ya/workbuddy2api>（已 404）；延续仓：<https://github.com/xiaofan6ya/wb2api>（独立迁移历史，基线 `21276d21`）
- **许可证**：MIT License
- **版权声明**：
  ```
  Copyright (c) 2026 HanHan666666
  Copyright (c) 2026 Chris
  ```
- **借鉴内容与落点**：
  | 借鉴项 | 移植到本仓库的位置 | 说明 |
  | --- | --- | --- |
  | `turing_helper.js` —— 通过 WorkBuddy 桌面端自带 Turing Shield SDK 取设备风控 token（SDK 目录自动发现，不写死路径） | `turing_helper.cjs`（改名为 `.cjs` 以适配本仓库 `package.json` 的 `type: module`） | 思路与自动发现逻辑借鉴自上游；本仓库按自身 Node 环境做了适配 |
  | `X-Device-Token` 设备风控头注入机制（敏感请求注入设备 token，取不到时优雅降级） | `converter.py` → `_get_turing_device_token()` / `_find_node_runtime()` / `CredentialManager._build_headers_from()` | 注入策略与降级语义借鉴自上游 converter.py 的同名机制，实现为本仓库独立版本（进程内 10 分钟缓存、子进程 20 秒超时） |
  | `7eb98db3` —— HTTP 200 内嵌错误不得当成功（上游在 `admin/routers/proxy.py` 引入 `_iter_json_objects` / `_is_error_obj` / `_sse_has_content` 与 64KB 带内探测窗口） | `converter.py` → `_parse_non_sse_body` / `UpstreamInBandError` / `_collect_stream` 的 `probe_lines` 缓冲、`_has_stream_payload`、`UpstreamEmptyStreamError` | 采纳其「200 不等于成功」的语义，但触发形态按本仓库实测独立实现：本仓库三次真实请求均返回 200、未复现上游假设的拦截形态，故只按自身取证到的三种正文（完整 `chat.completion` / 错误信封 / 网关 HTML）分类，**仅第一种算成功**；`UpstreamInBandError` 刻意继承 `httpx.HTTPError`，以复用各协议入口既有的换号 / 记失败 / 协议化错误链路。分片聚合路径另加零帧哨兵（见 `tests/test_empty_stream_sentinel.py`） |
  | `14003` 瞬时模型级限流识别与秒级短冷却策略 | `crates/wb2a-kernel/src/classifier.rs` → `REQUEST_RATE_CODES`；`crates/wb2a-kernel/src/rotator/cooldown.rs` | 识别 14003 为瞬时模型级请求繁忙/限流并走短冷却重试预算 |
  | `74ec84e5`（`xiaofan6ya/wb2api`）—— DSH 出厂 system prompt 行内相邻句 11128 风控指纹精确改写 | 原 `desensitize.py` → `_DSH_AT_PATH_FINGERPRINT`；现 Safe Rust `crates/wb2a-protocol/src/desensitize.rs` | 对 `"Tokens prefixed with @ are paths the user explicitly referenced."` 做语义等价精确改写，仅作用于 `system` 角色并保持幂等 |

## 2. DistPub/workbuddy2api（xiaofan6ya 仓库的增强分支）

- **上游仓库**：<https://github.com/DistPub/workbuddy2api>
- **许可证**：MIT License
- **版权声明**：
  ```
  Copyright (c) 2026 HanHan666666
  Copyright (c) 2026 Chris
  ```
- **借鉴内容与落点**：
  | 借鉴项 | 移植到本仓库的位置 | 说明 |
  | --- | --- | --- |
  | 流式 reasoning 合并器 `_ReasoningCoalescer`、空 delta 清洗 `_sanitize_delta_obj` / `_maybe_sanitize_line`、SSE 行缓冲 `_SseLineBuffer` | `converter.py`（`_stream_upstream` 字节循环接线） | 移植时修复了上游实现的一个缺陷：`_sanitize_delta_obj` 用 `dict.get()` 把「content 键不存在」误判为「content 为空串」，导致纯 reasoning 帧被静默删除；本仓库改为显式 `if k not in new_delta: continue` |
  | 脱敏词表品牌词扩张（Claude / Anthropic / OpenAI / Gemini / Kimi / Qwen / Cursor / OpenCode / agent-identity 等） | `desensitize.py` → `SENSITIVE_TERMS` | 竞争品牌词实测触发上游 11128 审核拦截 |
  | 脱敏角色覆盖扩张：`(system,)` → `(system, assistant)` | `converter.py` → `chat_completions` 内 `desensitize_body(...)` 调用点 | assistant 历史回复实测同样触发审核拦截 |

## 3. IceeAn/codebuddy2api

- **上游仓库**：<https://github.com/IceeAn/codebuddy2api>
- **许可证**：MIT License（当前代码树自 `bce86ded` 起由维护者独立重写并以 MIT 开源）
- **版权声明**：
  ```
  Copyright (c) 2026 An! / IceeAn contributors
  ```
- **借鉴内容与落点**：
  | 借鉴项 | 移植到本仓库的位置 | 说明 |
  | --- | --- | --- |
  | Claude 客户端指纹脱敏与短语改写策略（对已知客户端标识特征句做精确中性替换，消除 `x-anthropic-billing-header:` 等触发源） | `desensitize.py` → `_rewrite_known_fingerprints()` / `desensitize_body()` | 借鉴其对客户端已知特征串做精确替换的思路，彻底解决 Claude Code 等 CLI 工具上游 11128 策略误拦截；本仓库独立实现了两层脱敏结构 |
  | 凭证生命周期与多账号轮换调度思路（待多账号就绪后按需实施） | `AGENTS.md` / `converter.py`（P1 架构储备） | 参考其令牌管理与多账号平滑轮换的设计思路 |
- **合规边界说明**：
  上游原始项目 `xueyue33/codebuddy2api` 无任何开源许可证（All rights reserved）。依照开源合规红线，本仓库严禁搬运任何原始上游未授权代码，仅从 IceeAn 独立重写后的 MIT 当前树借鉴思路与脱敏策略，并在此集中保留致谢与许可声明。

## 4. 上游端点逆向成果的参考

- **每日签到链路**：`POST /v2/billing/meter/checkin-activity-status` 与 `POST /v2/billing/meter/daily-checkin` 的接口形态、业务码语义（1001=今日已领 / 1002=无资格 / 1003=活动已结束）参考了上述两仓库对 WorkBuddy 桌面端的逆向分析结论。本仓库按自身定位实现为 **GUI 手动按钮触发**（`/api/checkin/status`、`/api/checkin/claim`），不包含上游的自动定时签到逻辑。

## 5. 开源生态优秀实践借鉴（2026-09 横向对比采纳）

| 借鉴源 | 许可证 | 借鉴项 | 移植落点与说明 |
|---|---|---|---|
| `linguo2625469/workbuddy2api-panel`（基于原 `Sliverkiss/workbuddy2api`） | MIT | 请求体上限保护机制（413 Payload Too Large）与多账号网关核心架构 | `converter.py`：引入 `MAX_BODY_MB` 与 `RequestBodyLimitMiddleware`，超限请求直接秒拒返回标准 413 `request_body_too_large`，防御超大 payload 击穿本地内存与上游 WAF；参考原版多账号池与路由调度思路 |
| `ardeyouxipianyi/workbuddy2api-hub`（原 `workbuddy2api-intl`，已更名） & `turbomind66/workbuddy2api-python` | MIT | 官方客户端 User-Agent 仿真与可配置环境变量 | `converter.py`：出站 UA 从硬编码升级为仿真官方客户端规范（`CLI/2.63.2 CodeBuddy/2.63.2` / 国际版 `WorkBuddy/5.5.2...`），并支持 `WORKBUDDY2API_USER_AGENT` 动态覆盖，规避上游非标 UA 导致的 10085 拦截与归因异常 |
| `momo0410/workbuddy-switch-gateway`（原仓及 `iuuuuuuuu` 镜像已 404，现由 `moshouhot/workbuddy-switch-gateway` 延续） | MIT | 按积分到期日分层选号调度算法（先烧快过期额度）与启动前日志轮转教训 | `converter.py`：`AccountRotator` 引入 `get_candidate_uids_tiered` 与多格式到期日解析，按日粒度优先将即将过期的账号排在最前，避免额度失效浪费；Windows 启动内核前执行日志轮转以避免占用中 rename 失败（见 `tests/test_log_rotation_contract.test.js`） |
| `ShouZhuo0413/codebuddy2api`（原仓已 404，由 `maiphucgiang/codebuddy2api` 延续） & `hawklithm/workbuddy2api` | MIT | OpenAI Responses 协议（`POST /v1/responses`）双向适配层与流式事件状态机 | `responses_compat.py`：实现 Responses 请求/工具/多轮消息与 Chat 互转，及 `ResponsesStreamConverter` 流式语义事件流，原生直连驱动 Codex CLI |
| `neipor/codebuddy-cli2api`（原仓已 404，见 §7.2） | MIT | 远程多模态图片自动转 Data-URI 机制（配备 SSRF 校验） | `converter.py`：实现 `_url_to_data_uri` 与 `_inline_remote_images`，自动异步下载 http(s) 远程图片并内联为 base64 data URI，解除腾讯后端仅接受 data URI 的 400 约束 |
| `icebears111/workbuddy2api` | MIT | 上游内容安全审核错误码（11140）拦截与防误判机制 | `converter.py`：引入 `_is_content_policy_violation` 与 `_safe_err_raw` 结构化包装，识别 11140 安全审核拦截并立即返回明确错误，严禁将其误判为限流或故障进行盲目切号重试与账号冷却 |
| `Sliverkiss/workbuddy2api`（原仓已删库，由 `HanawaBanana/workbuddy2api` 延续维护） | MIT | Go 原版的多账号池 / 加权调度核心架构（横向对比）；**其源码同时被用作错误码语义的上游真源** | 架构层面参考其多账号池与加权选号思路；本轮起另作语义真源使用：据其实现确认 `14017 = ErrAccountFault`（试用未激活，**非**额度耗尽）、`model usage limit exceeded = ErrSoftRate`（软限流）、`quota exceeded = HardCredit`（计费额度），据此纠正了本仓库错误分类的词表方向与冷却分层（14017 走短冷却可自愈、计费额度与频控限流分属不同错码族） |
| `orangeboyChen/codebuddy2api` | MIT | `#178` —— 剥离 Claude Code 客户端注入的 token 用量提示；`#194` `/v1/messages` 内部 `system` 角色保真；`#196` 尾部 `user` 轮次剥离后 `(no content)` 占位兜底防 assistant prefill 误判 | `anthropic_compat.py` → `_strip_client_usage_hints` / `_CLIENT_USAGE_HINT_RES`；`responses_projection.py` → `_strip_harness_blocks`；Safe Rust `crates/wb2a-protocol/src/anthropic/req.rs` → `EMPTY_USER_TURN_CONTENT`（`"(no content)"`）。上游为 TypeScript 实现，本仓库复刻其两条设计取舍（带壳形态先匹配；倒计时必须带数字载荷），并额外覆盖「空壳消息丢弃」与「harness 标记与真实指令同条」边界（见 `tests/test_client_usage_hint_strip.py`、`tests/test_harness_block_strip.py`） |
| `ShouZhuo0413/codebuddy2api` | MIT | `validate_stream_end` —— 流被截断不得报成功 | `converter.py` → `_stream_upstream` 的 `saw_done` 截断哨兵；`responses_compat.py` → `ResponsesStreamConverter._saw_terminal` 与 `finish()` 的 `response.failed` 分支。判据按本仓库实证调整：上游正常收尾必给 `finish_reason`，而 `[DONE]` 是否补发各家不一（本机 600 条流式响应中 587 条无 `[DONE]`），故取「两个终止信号都缺」为截断判据，避免误报（见 `tests/test_truncated_stream_sentinel.py`） |
| `ardeyouxipianyi/workbuddy2api-hub`（`wb_atrest.py`，现址 `niyouqianma/workbuddy2api-hub`）& `jlcodes99/cockpit-tools`（`workbuddy_auth_crypto.rs`） | MIT | 桌面端 at-rest 加密凭据（`{"$wbEncrypted":1,"envelope":...}` 信封）的解密链路；工具 Schema 关键字类型纠偏（`140bbd52`）与 TraeCode 自述指纹消毒（`15425d58`）；纯标准库 24/32-bit `BMP → PNG` 转换（`4e93eca6`）、Responses 扁平/对象 `tool_choice` 归一（`bc135256` 启发）与自定义模型配置三入口对齐（`f66c24a6` 启发） | `wb_atrest.py`（本仓库独立重写）：AES-256-GCM + `WB-AAD\0` AAD 布局按客户端 `packages/at-rest-crypto` 逐字节复刻；密钥获取借鉴两者「向写下该文件的客户端构建本身询问」的思路（`ELECTRON_RUN_AS_NODE` + `process._linkedBinding('electron_browser_workbuddy_storage').loggerGet()`），但**不搬运**任何密钥副本、不做进程内存扫描，只在本进程内存中缓存派生密钥。纯 Python GCM 实现避免给绿色包增加运行期依赖（见 `tests/test_at_rest_crypto.py`）；`converter.py` → `_harden_schema_keywords()` / `_harden_tools_schema()` / `_bmp_to_png()` / `_normalize_image_data_uri()` / `_apply_custom_model_settings()`（见 `tests/test_schema_keyword_hardening.py`、`tests/test_upstream_watch_54_protocol.py`）；`desensitize.py` → `_TRAECODE_IDENTITY_RE`（见 `tests/test_traecode_desensitize.py`）；`responses_compat.py` → `_convert_tool_choice_for_chat()` |
| `misakano7545/workbuddy2api-panel`（linguo2625469 停更后的活跃增强分支） | MIT | 11140 风控连坐保护（账号受限形态识别 + 同窗多账号命中即全池暂停）、国际版兜底 system 只写行为约定；11140 连坐暂停小步退避 + 阈值按池规模缩放 + 按 realm 分桶、Anthropic `output_config.format` → `response_format` 结构化输出映射、Responses Chat 形状回放保真（2026-11-20）；UTF-8 BOM 配置可读、全池冷却 429 + Retry-After 出口、refresh 失败死法标签（2026-12-04）；工具调用流缺末帧 usage 记异常（2026-12-05）；纯 `usage` SSE 帧补空 delta 防 `"choices": []` 拒收（`9f2939a7`）、`tools[].function.description` 品牌词脱敏（`b519cebe`）、凭据更换清除遗留 `account_fault` 冷却 + 阻断已托管空 `accounts.json` 回退残留 `.info` + Rust 刷新 HTML/死因诊断（`eab03247` / `82495557` 启发）（2026-12-10）；200 SSE 内嵌错误帧识别与零字节窗内切号/冷却记账（`301d30af`）、Anthropic `models.list` 格式支持（`c02ffb33`）、CN 签到活动结束早停护栏（`4ba936cb`）及 Responses usage 空值/别名防御（`888f24c7`）（2026-12-13） | `converter.py`：`_classify_11140` / `_is_account_restriction` / `_note_account_restriction` / `_record_account_restriction` / `RestrictionHoldMiddleware` / `_RESTRICTION_PAUSE_*`，以及 `INTL_FALLBACK_SYSTEM` 文案；`anthropic_compat.py` → `response_format_from_output_config()`；`responses_compat.py` → `_convert_input_items` / `_pick_nonneg_int()` / `_build_responses_usage()`；`converter.py` → `_all_cooldown_response()` / `_refresh_dead_kind()` / `_refresh_failure_detail()` / `_usage_requested()` / `_has_usage_payload()` / `_extract_sse_error_frame()` / `_record_inband_penalty()` / `_is_checkin_activity_closed()` / `list_models()` Anthropic 分支 / `_stream_upstream()` 空 `choices` 补位与带内错误帧处置 / `_accounts_token_fp()` / `_accounts_file_is_managed()` 与各配置读取点的 `utf-8-sig`；`desensitize.py` → `_desensitize_tools()`；`token_refresher.py` → 非临期会话重置 `_fail_count`；`src-tauri/src/commands/shared.rs` → `read_text_strip_bom()` 及其四个调用点、`src-tauri/src/commands/auth.rs` → `format_refresh_failure_detail()`。上游是 Go 实现，本仓库按 ASGI 中间件、FastAPI 端点与 `_ACCOUNT_COOLDOWNS` 结构独立重写，只取机制语义、不搬代码；判据保留本仓库既有的「request illegal 属内容审核」口径，只新增账号风控与模型限流两种形态（见 `tests/test_upstream_restriction_hold.py`、`tests/test_realm_backend_routing.py`、`tests/test_anthropic_compat.py`、`tests/test_responses_chat_shape_fidelity.py`、`tests/test_bom_tolerant_config_reads.py`、`tests/test_all_cooldown_429_retry_after.py`、`tests/test_refresh_failure_dead_kind.py`、`tests/test_tool_calls_missing_usage_recording.py`、`tests/test_upstream_watch_54_protocol.py`、`tests/test_upstream_watch_54_accounts.py`、`tests/test_upstream_watch_55.py`） |
| `zx-yk/workbuddy2api-panel`（linguo2625469 的直接 fork，`integrated` 分支） | MIT | 官方内置 CLI `classifyErrorDetail` 错误码表：14001/14002/14012/14013/14014/14018/14019 → 额度耗尽，14015/14016/14017 → 账号态故障 | `converter.py`：`_CREDIT_EXHAUSTED_CODES` 与 `_ACCOUNT_FAULT_CODES` 扩族，并保留「业务码优先于 HTTP 状态码」的既有分类顺序。上游是 Go 实现，本仓库只取码表语义、不搬代码（见 `tests/test_official_error_codes.py`） |
| `maiphucgiang/codebuddy2api`（原 `ShouZhuo0413/codebuddy2api` 延续） | MIT | `max_completion_tokens` 校验归一化（PR #123）、三协议缓存 token 别名提取与 Anthropic 扣减/流式 `message_delta.usage` 补发（PR #125）、未带 `index` 并发 `tool_calls` 槽位隔离 + 非对象 `arguments` 拒收 + 非流式校验重试（PR #124）（2026-12-10） | `converter.py` → `_resolve_chat_output_limit()` / `_usage_cache_counts()` / `_resolve_tool_slot_key()` / `_validate_tool_calls()` / `_should_retry_nonstream_tool_calls()`；`anthropic_compat.py` → `translate_usage_to_anthropic()`；`anthropic_stream.py` → `AnthropicStreamTranslator` 末帧 `usage` 聚合；`responses_compat.py` → `_build_responses_usage()`（见 `tests/test_upstream_watch_54_protocol.py`） |
| `hawklithm/workbuddy2api` | MIT | 国际版空白前导 `system` 内容补位（`879c3109`）、EOF 冲刷 `_SseLineBuffer` 与 `_ReasoningCoalescer`（`ca32ff76`）、60s 提前刷新窗内瞬态失败宽限沿用未到期令牌（`f1bf2603` / `335e2e97`）（2026-12-10） | `converter.py` → `_message_content_has_nonempty()` / `_ensure_intl_system()` / `_stream_upstream()` EOF 双重冲刷 / `_auth_still_valid_now()` / `CredentialManager._refresh_or_grace()`（仅限请求出站路径，`BackgroundTokenRefresher` 维持失败计数退避；见 `tests/test_upstream_watch_54_protocol.py`、`tests/test_upstream_watch_54_accounts.py`） |
| `niyouqianma/workbuddy2api-hub` | MIT | `564ccfbc` —— 剥离同行粘连计费头（`x-anthropic-billing-header: cc_*=...;正文` 仅剥 `cc_*/cch` 元数据前缀并保留后续系统正文）；`423c771c` —— 拦截异常 SSE/非流式 `finish_reason`（`abort` / `aborted` / `network_error` / `error`）并在最多 4 帧内排空捕获尾部 `usage`，阻断误发 `[DONE]` / `end_turn` / `message_stop` / `response.completed` 与 HTTP 200 截断响应（2026-12-15，issue #56） | Safe Rust 协议与内核重构落点：`crates/wb2a-protocol/src/desensitize.rs` → `strip_attribution_header_lines()` / `rewrite_known_fingerprints()`；`crates/wb2a-protocol/src/anthropic/hints.rs` → `strip_attribution()`；`crates/wb2a-protocol/src/chat.rs` → `is_error_finish_reason()` / `abnormal_finish_error_json()` / `merge_usage_object()`；`crates/wb2a-protocol/src/chat_errors.rs` → `parse_non_sse_body()`；`crates/wb2a-protocol/src/anthropic/stream.rs` → `AnthropicStreamTranslator`；`crates/wb2a-protocol/src/responses/stream.rs` → `ResponsesStreamConverter::emit_failed()`；`crates/wb2a-kernel/src/upstream_stream.rs`、`upstream_collect.rs`、`upstream_safe.rs`（见各模块单测与 `crates/wb2a-kernel/tests/http_routes.rs` → `abnormal_finish_reason_drains_usage_and_fails_cleanly`） |
| `misakano7545/workbuddy2api-panel` | MIT | `4eddf465` / `faaaecdc` / `8724bc4b`（PR #394/#395）—— 余额汇总仅计入 `CapacityUnit` 为 `credit`/`credits`/空值的积分资源包，排除 `point` 等非积分包；`3cd9f52a`（`hub e41aa0381`）—— 刷新失败详情与持久化 `invalidReason` 保留 `WWW-Authenticate` 质询头诊断（2026-12-18，issue #57） | `crates/wb2a-types/src/usage.rs` → `is_credit_unit()`；`crates/wb2a-kernel/src/billing.rs` → `parse_usage_payload()`；`src-tauri/src/commands/billing.rs` → `parse_usage_summary_from_data()`；`crates/wb2a-kernel/src/auth/helpers.rs` / `refresh.rs` → `format_www_authenticate_suffix()`；`src-tauri/src/commands/auth.rs` → `format_refresh_failure_detail_with_headers()` |
| `niyouqianma/workbuddy2api-hub` & `orangeboyChen/codebuddy2api` | MIT | PR #167（`81646bc0` #163）与 PR #323（`aa6eea6d`）—— Responses `reasoning.summary` 字符串数组元素提取、`type: "refusal"` 内容块兼容、legacy `role: "function"` 归一化及并发 `function_call` 回合聚合（2026-12-18，issue #57） | `crates/wb2a-protocol/src/responses/req.rs` → `extract_reasoning_text()` / `extract_text_part()` / `extract_content()` / `convert_input_items()`（保留既有并发 `function_call` + `reasoning` 合轮语义并补齐边界单测） |
| `misakano7545/workbuddy2api-panel` | MIT | `f9b80cae`（PR #408）—— Responses 助手 `message` 输出项补充 `phase`（`commentary`/`final_answer`）及空 `call_id` 确定性回退兜底（2026-12-20，issue #58） | `crates/wb2a-protocol/src/responses/resp.rs` → `chat_response_to_responses()`；`crates/wb2a-protocol/src/responses/stream.rs` → `ResponsesStreamConverter::effective_call_id()` / `build_msg_item()` / `build_fc_item()` / `finish()` / `build_assistant_message()` |
| `niyouqianma/workbuddy2api-hub` | MIT | `6ed5eed2`（PR #193 等）—— Anthropic Messages `thinking.type="adaptive"` 与顶层/`output_config.effort` 映射，以及同行粘连计费头空 `cch=` 保留后续正文（2026-12-20，issue #60） | `crates/wb2a-protocol/src/anthropic/req.rs` → `translate_anthropic_request()`；`crates/wb2a-protocol/src/desensitize.rs` → `glued_billing_prose_suffix()` |
| `misakano7545/workbuddy2api-panel` & `niyouqianma/workbuddy2api-hub` | MIT | `06eca651`（issue #418）Chat SSE 断流 error 帧补齐 `code: "upstream_stream_interrupted"`；`1f6750f4`（v2.8.2）工具 JSON Schema `pattern` 规范化与 RE2 不兼容语法剔除；`72d2ca71`（PR #201）HTTP 5xx 刷新响应不得误判永久吊销（2026-12-21，issue #61） | `crates/wb2a-kernel/src/upstream_stream.rs`；`crates/wb2a-protocol/src/schema.rs` → `normalize_schema_pattern()` / `has_re2_unsupported_pattern()`；`crates/wb2a-kernel/src/auth/helpers.rs` / `refresh.rs` → `is_definitive_refresh_dead()` / `is_refresh_failure_fatal()` |
| `misakano7545/workbuddy2api-panel` | MIT | `5cb9471f`（issue #419）`repackToolResultBlocks` 语义：首条 `tool` 结果前插入的 `system`/`developer` 等非 `tool` 消息后移至同批匹配 `tool` 结果之后，保留下一组 `assistant[tool_calls]` 组头保护与首条结果前 `user` 轮次边界（2026-12-21，issue #62） | `crates/wb2a-protocol/src/chat.rs` → `repack_tool_result_blocks()`；`crates/wb2a-kernel/src/upstream_prep.rs` → `prepare_outbound_body()` |
| `misakano7545/workbuddy2api-panel` & `niyouqianma/workbuddy2api-hub` | MIT | `9234433f` / `9c6a6526` Anthropic 流式首片无 `name` 工具调用延迟开块并缓冲先到 `arguments`（避免锁定空 `name` 块与丢参）；`0607710e`（v2.8.4）`has_re2_unsupported_pattern` 字符类内转义重置 `class_start` 并补齐 `(?#)`/`(?x)`/`(?P=)`/`\G`/`\Z`/`\R`/`\h`/`\K` 检测，以及 `parse_expiry_timestamp` 优先解析带 `Z`/显式偏移的 RFC3339 时间戳（2026-12-22，issue #63） | `crates/wb2a-protocol/src/anthropic/stream.rs` → `ToolMeta::pending_args` / `AnthropicStreamTranslator::feed_chunk()`；`crates/wb2a-protocol/src/schema.rs` → `has_re2_unsupported_pattern()`；`crates/wb2a-kernel/src/rotator/cooldown.rs` → `parse_expiry_timestamp()` |
| `misakano7545/workbuddy2api-panel`、`maiphucgiang/codebuddy2api` & `niyouqianma/workbuddy2api-hub` | MIT | `b5ca65c1`（TraeWorkAssistant#299/#297）出站 `messages[].content` 缺失/`null`/`[]` 归一为 `""`，以及模型目录探测首号失效时顺延下一可用账号；`36cecb2f`（同源）目录探测跳过禁用账号；`776a1b6b`/`aa5250e4` Responses 与 Anthropic 多模态含图内容数组省略零长 `""` 文本块（防 `11151`）（2026-12-26，issue #69） | `crates/wb2a-protocol/src/chat.rs` → `normalize_message_content()`；`crates/wb2a-kernel/src/upstream_prep.rs` → `prepare_outbound_body()`；`crates/wb2a-kernel/src/models.rs` → `ModelRegistry::fetch_remote_models()`；`crates/wb2a-protocol/src/responses/req.rs` → `extract_content()`；`crates/wb2a-protocol/src/anthropic/req.rs` → `format_tool_result_content()` / `translate_anthropic_messages()` |
| `misakano7545/workbuddy2api-panel` & `niyouqianma/workbuddy2api-hub` | MIT | `2ab3239b` 启发——活跃账号并发 401 恢复锁内复检令牌指纹与 `lastRefreshTime` 实现单飞去重；`6ac462f6`/`9ac1ad81` 启发——直通流旁路观测 `tool_calls[].function.arguments` JSON 截断（不篡改下发字节）；`06bc73ef`/`22bfa87b`/`b6318da4`——`X-Device-Token` 128 KiB 可见 ASCII 校验与 `%LOCALAPPDATA%\Programs\WorkBuddy`、`WorkBuddy-app.exe` 探测路径补齐（2026-12-28，issue #71） | `crates/wb2a-kernel/src/auth/refresh.rs` → `recover_session_on_401()`；`crates/wb2a-kernel/src/upstream_stream.rs` → `ToolCallArgsObserver`；`crates/wb2a-kernel/src/turing.rs` → `is_valid_device_token()` / `find_node_runtimes()` / `SdkSearchEnv::from_process()`；`turing_helper.cjs` → `collectCandidateDirs()` |
| `misakano7545/workbuddy2api-panel` & `maiphucgiang/codebuddy2api` | MIT | `06bb658c`（PR #446，issue #445）——TPS 生成窗口可信度守卫（`<200ms`、速率 `>600 tok/s` 或 `TTFB/gen > 20` 及负 TTFB 时退回端到端 `latency_ms` 保留样本）；`33cf6e5e`（PR #143 启发）——非字符串非空 `reasoning` 保持原样透传上游以保留 `11101` 类型校验（2026-12-28，issue #71 收尾轮） | `src-tauri/src/commands/proxy/usage.rs` → `tps_duration_ms()` / `aggregate_usage()`；`crates/wb2a-protocol/src/thinking.rs` → `backfill_reasoning_content()` |
| `niyouqianma/workbuddy2api-hub` | MIT | `0af4708f`（v2.9.4，PR #276）——流式 `delta.tool_calls[].function.name == ""` 空占位字段删除，保留有效工具名、`index`、`id` 与 `arguments` 分片，防止客户端覆盖已收到的工具名（2026-12-29，issue #76） | `crates/wb2a-protocol/src/sse.rs` → `sanitize_delta_obj()` |
| `misakano7545/workbuddy2api-panel`、`decolua/9router` & `karminski/deepseek-v4.1-flash-1214-issue-pov` | MIT | `Append` 开头连续 `system`/`developer` 块后独立插入语义、按段幂等去重与 fail-open 原则，以及 ~270 token 中性行为提示词（2026-12-29） | `crates/wb2a-protocol/src/chat.rs` → `DEEPSEEK_SYSTEM_PAD` / `ensure_deepseek_system_padding()`；`crates/wb2a-kernel/src/upstream_prep.rs` → `prepare_outbound_body()` |
| `misakano7545/workbuddy2api-panel`、`niyouqianma/workbuddy2api-hub` & `orangeboyChen/codebuddy2api` | MIT | `b8dcc2f5`（PR #464）`14024` 模型池限额归入软限流冷却；`444cb9ef`/`6d66a67a`（PR #459）国内版 Turing SDK 显式关闭钥匙串写入、`turing-sdk-variant.json` 双位置严格校验（拒重复键/转义重复键/冲突/非常规文件，兼容双变体）、Windows 子进程最小化环境变量白名单与独立运行 watchdog；`10dffc26` `11153` 末尾工具消息补空 `assistant` 同号重试、`billing.rs` 负数钳位与 `OriginUnit` 回退；`dc41ec88`（PR #304）备用 `.info` 按最新 `mtime` 排序（保留 `workbuddy-desktop.info` 主优先）；`44d9c57f`（PR #332）Responses 连续 `function_call` 与 `assistant` 注释消息合并为单回合（保留图片数组）及 `length`/`content_filter` 发射 `response.incomplete`（2027-01-02，issue #77） | `crates/wb2a-kernel/src/classifier.rs` → `RATE_LIMIT_CODES`；`turing_helper.cjs` → `countTopLevelVariantKeys()` / `inspectSdkVariant()` / `configure(..., false)` / watchdog；`crates/wb2a-kernel/src/turing.rs` → `StrictVariantMarker` / `inspect_sdk_variant()` / `explicit_variant_allowed()` / `select_minimal_windows_env()`；`crates/wb2a-kernel/src/upstream_retry.rs` → `is_after_tools_refusal()` / `repair_after_tools_payload()`；`crates/wb2a-kernel/src/billing.rs` → `json_float()` / `parse_usage_payload()`；`crates/wb2a-kernel/src/auth/helpers.rs` → `find_auth_file()`；`crates/wb2a-protocol/src/responses/req.rs` → `merge_assistant_content()` / `convert_input_items()`；`crates/wb2a-protocol/src/responses/stream.rs` → `ResponsesStreamConverter::finish()` |
| `router-for-me/EasyCLIProxyAPI` | MIT | 桌面控制台实践思路与更新交接脚本的启动确认（ack 等待）、阶段进度与失败分级回滚机制 | 应用更新交接脚本与契约测试（见 `tests/test_app_update_contract.test.js`），原记录自 README 致谢区迁入 |
| `HanHan666666/codebuddy2openai` | MIT | 本仓库脱离 fork 前的基座代码来源（2026-09-13 自助脱离）；PR #7 的 WSL 宿主凭据穿透思路 | 版权与基座声明见 `LICENSE`；本仓库独立实现了同语义的 Windows 宿主凭据穿透逻辑 |
| `baiyea/workbuddy2api-ui` | MIT（仅根仓及非 `relaykit` 部分；见 §8.1 AGPLv3 红线） | `0030` 上游 `Retry-After` 头解析（秒 / HTTP-date）与 `14003` 上限钳位；`0023` 聊天 401/403 HTML 网关拒绝页返回 `502 upstream_auth_rejected` 且脱敏日志；`0025` CN HTML 401 二次探测 `/v2/plugin/account` 确认 `WWW-Authenticate: invalid_token` 后才刷新；`0027` 聊天错误回写绑定发送时授权快照（防迟到响应误伤新凭据）；`0028` 模型目录按池键原子落盘缓存（不存令牌，冷启动/全失败回退）；`0029` 显式余额标志（`has_explicit_balance` 区分真实 `0` 与字段缺失）与拒绝意外重定向；`0019` 签到回执严格类型校验（拒 `"false"`/字符串 `"0"`/非对象 `data`）；`E4` `normalizeEmptyDelta` 惰性占位符清洗；`E11` 零依赖多协议模型能力探测脚本；Anthropic `tool_result.is_error` / `image.detail` 与 Responses 字符串 `image_url` 同级 `detail` 语义（**按协议语义在 Safe Rust 中独立重写，零拷贝 `relaykit` AGPLv3 源码**）（2027-01-02） | `crates/wb2a-kernel/src/classifier.rs` → `parse_retry_after_secs()` / `is_gateway_auth_html()`；`crates/wb2a-kernel/src/rotator/cooldown.rs` → `record_rate_limit_with_retry_after()`；`crates/wb2a-kernel/src/upstream_retry.rs` → `AttemptState::sent_token_fp` / `matches_live_grant()` / `confirm_cn_invalid_token_401()` / `handle_http_failure_with_retry_after()`；`crates/wb2a-kernel/src/auth/accounts.rs` → `current_token_fp()`；`crates/wb2a-kernel/src/models.rs` → `catalog_disk_cache_path()` / `save_catalog_disk_cache()` / `load_catalog_disk_cache()`；`crates/wb2a-kernel/src/billing.rs` → `parse_usage_payload()` / `fetch_billing_usage()`；`crates/wb2a-kernel/src/checkin.rs` → `is_checked_in_strict()` / `parse_checkin_code_strict()` / `data_object_or_empty()`；`scripts/probe-model-capabilities.mjs`；`crates/wb2a-protocol/src/sse.rs` → `sanitize_delta_obj()`；`crates/wb2a-protocol/src/anthropic/req.rs` → `mark_tool_result_error()` / `translate_content_part()`；`crates/wb2a-protocol/src/responses/req.rs` → `valid_image_detail()` / `image_url_part()` |
| `renp666/workbuddy2api-ui-me`（含 `0016` 所注 MIT 源 `linguo2625469/workbuddy2api-panel`） | MIT（根仓及 `0016`；其余按设计思路在 Safe Rust 独立重写） | `0016` 出站 DSML `<｜｜DSML｜｜ calls>` 工具调用标记还原（流式与非流式双覆盖）；`0006` HTTP `429` 优先于文案启发式 `credit_exhausted` 与 WAF IP 滑动窗熔断（`60s` / `2` 不同 UID / `503 waf_ip_blocked`）；`0018` 容错正则 `code` 抽取、无状态确定性 `X-Conversation-ID` 派生补头、未知失败连败降权（`5` 次 / `10m`）；`0010` per-realm 持久化 `strict pin lock`（绝不换号，不可用回 `503 pinned_account_unavailable`，前端一键锁定）；`0017` 每日 Token 上限（`429 daily_quota_exhausted`）与保留积分下限护栏（即时热配）；`7154a113` 低频仅刷 `credit_exhausted`（402）账号自动解冻（`5m` / `800ms` / 禁重定向）；`6e0a76f7` 积分包到期分档与前端展示（`≤3天`/`≤7天`/`≤30天`/`>30天`/`无到期`）；`0008` 压缩前日度汇总永久归档 `daily_summary.json`；`0014` 鉴权拒绝审计留痕 `usage/denied.jsonl`（不记密钥）；`C03`/`C08` `/v1/*` 服务端 32-hex `X-Request-Id`、`input_missing`/`output_missing`、`p50_latency_ms`/`p95_latency_ms`（样本 `>= 5`）与 48h 强度热力条（2027-01-02） | `crates/wb2a-protocol/src/dsml.rs`；`crates/wb2a-types/src/config.rs` & `src-tauri/src/lib.rs` → `pinned_accounts` / `daily_token_limit` / `reserve_credits`；`crates/wb2a-kernel/src/rotator/{cooldown,selector,failover}.rs`；`crates/wb2a-kernel/src/storage.rs` → `merge_daily_summary()` / `record_auth_denied()` / `today_tokens_used()`；`crates/wb2a-kernel/src/middleware.rs` → `waf_ip_blocked_response()` / `daily_quota_exhausted_response()` / `request_id_middleware()`；`crates/wb2a-kernel/src/routes_api.rs` & `server.rs`；`crates/wb2a-kernel/src/upstream_prep.rs` → `derive_conversation_id()`；`crates/wb2a-kernel/src/billing.rs` → `BackgroundBalanceRecovery`；`src-tauri/src/commands/proxy/usage.rs`；`src/views/{AccountsView,ObservabilityView,SettingsView}.svelte` |
| `L0NE-6/WorkBuddy-Daily` | MIT（附 `NOTICE.md` 使用边界声明，不改变 MIT 授权） | 基线 `c5e03d43`（v75）—— 签到 `code=10001` 四语义拆分（`400` 企业拒签 / `429`「请求处理中」回查 / `500`「稍后重试」 / 锚定正则+回读确认已签）、`daily_credit + bonus_credit` 拆分金额兜底、`11140` 扫描 `displayTips` 并先排除限流词（保留本仓 `request illegal` 现行语义）（Safe Rust 独立重写，2027-01-02） | `crates/wb2a-kernel/src/checkin.rs` → `classify_checkin_10001()` / `is_checkin_already_message()` / `checkin_credit_amount()` / `claim_checkin_all()` (`skipped_enterprise`)；`crates/wb2a-kernel/src/classifier.rs` → `semantic_text()` / `classify_11140()` |
| `88lin/workbuddy-auto-signin` | MIT | 基线 `66818ae5`（v1.9.0）—— 注册表 `InstallLocation` + `DisplayIcon` 双字段提取（防失效目录遮蔽）、`activation.record`（`WB-ACTIVATION-1`）激活版本优先、`run_helper` 剥离继承 `NODE_*`/`ELECTRON_*`/`WORKBUDDY_*` 并容忍启动前缀日志行、桌面导入补齐迁移后 `workbuddy-desktop-ai.info` 路径与 Windows 瞬时文件锁重试（Safe Rust 独立重写，2027-01-02） | `crates/wb2a-atrest/src/key_resolver.rs` → `parse_uninstall_install_roots()` / `read_activated_version()` / `parse_helper_key_output()` / `run_helper()`；`src-tauri/src/commands/auth.rs` → `desktop_import_candidates()` / `read_desktop_info_with_retry()` |

> 注：`niyouqianma/workbuddy2api-hub` 的 `v1.4.0` Responses 多轮 `reasoning` item 处理已按同语义在 `responses_compat._convert_input_items`（及现 Safe Rust `crates/wb2a-protocol/src/responses/req.rs`）落地；`zx-yk/workbuddy2api-panel`（已转只读归档，见 §7.1）提及的 `11142`（`auth_forbidden`）本仓暂无硬禁用机制，未纳入当前实现。`baiyea/workbuddy2api-ui` 与 `renp666/workbuddy2api-ui-me` 的已吸收项见上表，剩余待评估候选项及许可边界见 §8。

---

## 6. 随安装包分发的边车二进制与辅助脚本

自 **M5 架构清理** 起，桌面端反代内核已由 Python（`converter.py` + `src-tauri/runtime/` 内置 CPython / FastAPI / Uvicorn / httpx）全面迁移为 **Safe Rust 独立边车二进制**（`workbuddy2api-core`）。NSIS 安装包仅随附：

| 组件 | 说明 | 许可证 | 位置 |
|---|---|---|---|
| `workbuddy2api-core` | Safe Rust 反代内核边车（`crates/wb2a-sidecar` 静态编译产物，依赖 `axum` / `tokio` / `reqwest` / `rustls` / `aes-gcm` 等纯 Rust crate，清单见根目录 `Cargo.lock`） | MIT / Apache-2.0（各依赖见 `Cargo.lock`） | `src-tauri/tauri.conf.json` `bundle.externalBin` |
| `turing_helper.cjs` | 仅在调用本地 Turing Shield SDK 生成 `X-Device-Token` 时使用 | MIT（本仓库代码） | 安装资源根（`bundle.resources`） |

> 安装包**不再包含任何 Python 运行时或 `.py` 内核文件**（历史 Python 运行时依赖说明自本节移除，完整 Rust 依赖谱系由 `Cargo.lock` 锁定）。

---

## 7. 已归档与 404 上游仓库名录（不再纳入活跃看门）

以下上游仓库已停止维护/只读归档或返回 HTTP 404，已从 `tools/upstream-sources.json` 活跃看门清单移除，仅在此保留历史基线与延续链路供溯源。

### 7.1 已归档 / 停止维护仓库

| 仓库 | 分支 | 锁定基线 | 状态与说明 |
|---|---|---|---|
| `linguo2625469/workbuddy2api-panel` | `main` | `73a7560e` | 作者于 2026-10-21 发布停止维护声明（已采纳项见 §5）；后续看门已移交 `misakano7545/workbuddy2api-panel` |
| `zx-yk/workbuddy2api-panel` | `integrated` | `fe3f8160` | GitHub 已设为只读归档（`archived=true`，2026-11-14 停止更新公告；已采纳项见 §5） |

### 7.2 404 / 不可访问仓库（含历史更名与删库链路）

| 仓库 | 锁定基线 / 原记录 | 现状与延续链路 |
|---|---|---|
| `neipor/codebuddy-cli2api` | `316ac7fb` | 2026-12 实测 HTTP 404（疑似删库、更名或转私有），已移出活跃看门；已采纳机制见 §5 |
| `xiaofan6ya/workbuddy2api` | — | HTTP 404（2026-11-04 确认），延续仓为 `xiaofan6ya/wb2api`（独立迁移历史，见 §1） |
| `momo0410/workbuddy-switch-gateway` | — | HTTP 404（转私有/删除），经 `iuuuuuuuu/workbuddy-switch-gateway` 过渡后延续至 `moshouhot/workbuddy-switch-gateway` |
| `iuuuuuuuu/workbuddy-switch-gateway` | — | HTTP 404（2026-11-04 确认），延续仓为 `moshouhot/workbuddy-switch-gateway` |
| `Sliverkiss/workbuddy2api` | — | HTTP 404（原仓删库），延续仓为 `HanawaBanana/workbuddy2api` |
| `ShouZhuo0413/codebuddy2api` | — | HTTP 404（2026-11-04 确认），延续仓为 `maiphucgiang/codebuddy2api` |
| `ardeyouxipianyi/workbuddy2api-intl` | — | HTTP 404，早期曾更名为 `ardeyouxipianyi/workbuddy2api-hub` |
| `ardeyouxipianyi/workbuddy2api-hub` | — | HTTP 404，延续仓为 `niyouqianma/workbuddy2api-hub` |

> **维护约定**：每次从外部上游吸收新改动并推进 `tools/upstream-sources.json` 基线时，必须同步更新本文件的对应来源、借鉴项、提交哈希与落点说明。若上述已归档或 404 仓库恢复公开或出现新的延续仓，再评估是否重新纳入活跃看门。

---

## 8. 活跃看门上游与合规边界（2027-01-02 纳入并完成首轮吸收）

以下四个仓库均于 2027-01-02 完成首次只读全量审计、纳入 `tools/upstream-sources.json` 活跃看门，并完成首轮 Safe Rust 独立吸收（已落地项见 §5）。后续推进基线或完成后续吸收时，必须同步更新 §5 与本节。

### 8.1 `baiyea/workbuddy2api-ui`

- **上游仓库**：<https://github.com/baiyea/workbuddy2api-ui>（默认分支 `main`，首次锁定基线 `38707257` / `387072574c41f63caadebfa064556ef21e4f389e`，2026-12-18）
- **根许可证**：MIT License（冻结基座 `Sliverkiss/workbuddy2api` @ `c576b489fa22e3c156e960ee6336c4e653a0d95c`）
- **版权声明**：
  ```
  Copyright (c) 2026 Sliverkiss
  ```
- **内含第三方与合规边界（吸收必读）**：
  - `extensions/third_party/relaykit/`（`QuantumNous/new-api` @ `0f38a14a5e8e322ea741478b0e49878be3130e1d`）：**AGPLv3**，且包含 Section 7(b) UI 页脚强制署名（`"Frontend design and development by New API contributors."`）与 Section 7(c) 修改声明义务。**合规红线**：为维持本仓库纯 MIT 许可，**严禁直接拷贝 `relaykit/` 及补丁 `0008`/`0009`/`0010`/`0011`/`0013`/`0020` 源码**；本轮仅按协议语义独立实现 `tool_result.is_error` 与 `image.detail` / `input_image.detail`。
  - `extensions/third_party/workbuddy_daily/`（`L0NE-6/WorkBuddy-Daily` @ `4eb33edd9dad5b516a0822bd6ffcebbd77ddf042`）：**MIT License**（`Copyright (c) 2026 L0NE-6`），附带 `NOTICE.md` 使用边界声明（不改变 MIT 已授予的代码权利，禁止收费包装/倒卖、冒充引流、删除署名、身份误导、凭据滥用与恶意分发）。
  - 补丁 `0022`–`0030`（及 `docs/superpowers/specs/2026-12-18-dsh-go-design.md`）：仓内注明为参考 `dsh-connect-workbuddy` 接入行为独立实现的 Go 代码（无随仓许可文件）。
- **已吸收**：见 §5（`0030` `Retry-After`、`0023` HTML 网关拒绝页 `502`、`0025` CN 401 `WWW-Authenticate: invalid_token` 二次确认、`0027` 发送授权快照校验、`0028` 目录按池键原子落盘缓存、`0029` 显式余额标志与防重定向、`0019` 签到回执严格类型校验、`E4` 惰性占位符清洗、`E11` 探测脚本与 Anthropic `is_error`/`image.detail` / Responses `input_image.detail` 语义独立重写）。
- **明确不采纳**：`relaykit/` 与相关补丁源码（AGPLv3 红线）、Python 运行时桌面启动器及 `CreateProcessW` `unsafe` Job Object（保持本仓纯 Safe Rust 进程管控，现已使用 `CREATE_NO_WINDOW`）。

### 8.2 `renp666/workbuddy2api-ui-me`

- **上游仓库**：<https://github.com/renp666/workbuddy2api-ui-me>（`baiyea/workbuddy2api-ui` 的增强 fork，默认分支 `main`，首次锁定基线 `2baab477` / `2baab4778f5a7d26cfa1678d5ccda10d9719e308`，2026-10-24）
- **根许可证**：MIT License（冻结基座 `HanawaBanana/workbuddy2api` @ `c576b489fa22e3c156e960ee6336c4e653a0d95c`）
- **版权声明**：
  ```
  Copyright (c) 2026 Sliverkiss
  ```
- **内含第三方与合规边界（吸收必读）**：
  - `extensions/internal/upstream/dsml.go`（补丁 `0016`）：代码注释明确注明移植自 MIT 许可仓库 `linguo2625469/workbuddy2api-panel` 的 `internal/upstream/dsml.go`（已在 §5 保留溯源声明）。
  - 补丁 `0017`（`quota.go`）、`0018`（`degrade.go` 等）与余额刷新注释注明对标或移植自 `workbuddy2api-hub` / `workbuddy2api-panel` / `workbuddy-manager`，仓内未逐一标明对应上游 License；本轮相关能力均按设计思路在 Safe Rust 中独立重写。
  - `console/` 中多 API Key 模型白名单、周期轻量探活等标注「对标 `new-api`（AGPL-3.0）」，为理念对标无 AGPL 代码复制；吸收时严禁拷贝 `new-api` 源码。
  - `deploy/raccoon2api/` 含附加非商用/禁批量限制，`deploy/autoclaw2api/` 及外部旁路镜像（`zcode-proxy`/`qoder-proxy`/`ow-bridge`/`freellmapi`）仓内未记录 License，本仓单网关不涉及。
- **已吸收**：见 §5（`0016` DSML 还原、`0006` `429` 优先与 WAF IP 滑动窗熔断、`0018` 容错正则 `code` / 确定性 `X-Conversation-ID` / 未知失败连败降权、`0010` per-realm strict pin lock、`0017` 每日 Token/保留积分护栏、`7154a113` 402 硬冷却自动解冻、`6e0a76f7` 积分包到期分档与前端展示、`0008` 日度汇总永久归档、`0014` 鉴权拒绝留痕、`C03`/`C08` `X-Request-Id` / token 缺失分项 / P50/P95 延迟 / 48h 强度热力条）。
- **明确不采纳**：全部旁路多通道（`zcode`/`trae`/`qoder`/`autoclaw`/`raccoon`/`freellmapi`）、`openrouter.ai` 外部主动抓取（避免个人本地网关向第三方发起额外公网请求）、Docker/Linux 运维脚本及任何 `new-api` AGPL 代码。

### 8.3 `L0NE-6/WorkBuddy-Daily`

- **上游仓库**：<https://github.com/L0NE-6/WorkBuddy-Daily>（默认分支 `main`，首次锁定基线 `c5e03d43` / `c5e03d4305479fcbaa82ee15a2ac981545e3d865`，v75 / 脚本 v3.69，2027-01-02；此前仅在 §8.1 顺带提及 `baiyea` 内嵌快照 `4eb33edd`）
- **根许可证**：MIT License
- **版权声明**：
  ```
  Copyright (c) 2026 L0NE-6
  ```
- **内含声明与合规边界（吸收必读）**：
  - 仓内附带 `NOTICE.md` 使用边界声明（原文明确注明「代码复制、修改与分发条件仍以仓库根目录的 `LICENSE` 为准，本声明不改变许可证对代码副本已经授予的权利」）：禁止付费包装/倒卖、冒充引流、删除署名、身份误导、凭据滥用与恶意分发。若后续吸收任何实现，仍须在 Safe Rust 中独立重写并保留本节版权/许可署名，严禁引入闭源或收费包装语义。
  - 该仓脚本广泛使用 `verify=False` / `ssl.CERT_NONE` 关闭 TLS 证书校验，**严禁引入**（本仓统一保持 `rustls` 正常证书校验）。
- **已吸收**：见 §5（签到 `code=10001` 四语义拆分与 `429` 回查 / `skipped_enterprise`、`daily_credit + bonus_credit` 拆分金额兜底、`11140` 扫描 `displayTips` 并优先排除限流词）。
- **待真实样本 / 按需后续评估**：
  - 企业版账号用量端点 `/v2/billing/meter/get-enterprise-user-usage`（404 回退无 `/v2`，仅凭显式 `enterpriseId`/`enterprise_id`，`limit_num = -1` 为不限量）；
  - 积分到期批次明细 `/billing/meter/get-user-resource`（区分 `CapacityType=4` 月度重置与 `CapacityType=1` 逐笔赠送 30 天到期）；
  - `request illegal` 在上游归为账号受限而本仓归为 `Content`，改动前需结合真实样本与单测核查；
  - 国际版 5.8.4 `chat_headers` 头族对照、`11-128` 显式分类与 CN 刷新 48-bit 时间戳 `X-Request-ID`。
- **明确不采纳**：多渠道推送矩阵（PushPlus / Bark / WxPusher / Server酱 / 企微 / 钉钉 / Telegram / 飞书 / 青龙 OpenAPI）、成长中心全自动任务/CDP 桌面换血/小程序链式任务/星巴克真实对话打点、青龙与 GitHub Actions 托管定时部署、独立短信登录脚本、以及关闭 TLS 证书校验（`verify=False` / `CERT_NONE`）。

### 8.4 `88lin/workbuddy-auto-signin`

- **上游仓库**：<https://github.com/88lin/workbuddy-auto-signin>（默认分支 `main`，首次锁定基线 `66818ae5` / `66818ae5c0bd84e143fc6471b95355754edabba9`，v1.9.0，2027-01-01）
- **根许可证**：MIT License
- **版权声明**：
  ```
  Copyright (c) 2026 88lin
  ```
- **内含声明与合规边界**：仓库零第三方依赖（纯 Python 标准库 + PowerShell + Shell + 本机客户端运行时），不含密钥；`README.md` 含第三方赞助商广告文案，仅作为文档展示不予吸收。
- **已吸收**：见 §5（`wb2a-atrest` 注册表 `InstallLocation` + `DisplayIcon` 双字段提取、`activation.record` 激活版本优先、`run_helper` 剥离继承 `NODE_*`/`ELECTRON_*`/`WORKBUDDY_*` 并容忍启动前缀日志行、桌面导入补齐迁移后 `workbuddy-desktop-ai.info` 路径与 Windows 瞬时文件锁重试）。
- **待真实样本 / 按需后续评估**：
  - `account.type` 为 `ultimate` / `exclusive` / `enterprise` 时在签到路径省略 `X-Enterprise-Id` / `X-Tenant-Id`（issue #17；待真实样本验证后再决定是否启用）；
  - 离线 `doctor` 自检面板与 `makeup_dates`（「已补签」而非「待补签」）语义备忘。
- **明确不采纳**：`qoder_signin.py` 与 Qoder 安装/卸载脚本（第三方厂商活动，与本仓 WorkBuddy 单一网关无关）、成长中心自动派 Buddy / 盲盒 / 抽奖 / 连登兑换 / 补登自动写操作、Python / `pythonw.exe` 运行时依赖、macOS `launchd` / Linux cron / AI 自动化提示词模板、官网页面及赞助商广告文案。

---

## 许可证说明

- 除特别注明外，上述上游项目多以 **MIT License** 发布，本仓库同样以 MIT License 开源（见 [LICENSE](LICENSE)）。
- 依据 MIT 许可证条件，本仓库在分发时保留了上述版权声明与许可声明；各借鉴项的具体出处与移植差异已在上表如实记录。
- 除特别注明外，本仓库其余部分基于 [HanHan666666/codebuddy2openai](https://github.com/HanHan666666/codebuddy2openai) 深度二次开发，其版权声明见 [LICENSE](LICENSE)（Copyright (c) 2026 HanHan666666）。
