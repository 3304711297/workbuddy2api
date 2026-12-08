# WorkBuddy2API 前端全面重构与 HideToTray 生命周期设计文档

**日期**: 2026-12-06  
**目标仓库**: `D:\ai coding\GitRepos\workbuddy2api`  
**状态**: 待审阅确认（Builder Check 后提交用户拍板）

---

## 1. 背景、目标与非目标

### 1.1 为什么要全面重构

现有前端在多次功能叠加后存在结构性、视觉和生命周期问题：

1. **代码巨石与关注点混杂**：`index.html`（1,042 行）内联堆叠全部 9 个页面与弹窗，夹杂大量内联 `style="..."`；`src/style.css` 膨胀至 1,911 行；`src/*.js`（16 个模块）通过命令式 `document.getElementById` 与手拼 HTML 模板字符串驱动 UI，布局与业务逻辑紧耦合。
2. **信息架构臃肿与有效视区被压缩**：默认窗口为 `960×680`（最小 `820×580`），但左侧 230px 侧栏塞入 9 个未分组平铺 Tab，同时存在「侧栏状态卡 + 顶栏 `content-header` + 页内 `section-title-row`」三层堆叠占用垂直空间。
3. **视觉缺乏秩序感**：大面积同质卡片、通用蓝灰主色（`#3b82f6`），缺少 Geek-IDE 控制台应有的信息密度、等宽数值对齐（`tabular-nums`）与主从分栏（如快照调试仍需上下滚动看详情）。
4. **后台驻留资源占用可进一步压降**：当前 `CloseAction::HideToTray` 在 `src-tauri/src/lib.rs` 中仅调用 `window.hide()`，WebView2 进程常驻内存与显存未释放。

### 1.2 Goals（目标）

- **技术栈升级**：迁移至 **Tauri v2 + Svelte 5 (Runes) + TypeScript + Vite 6**，保留现有 `src-tauri` 全部 36 个 IPC 命令与系统托盘能力。
- **信息架构重组**：将 9 个平铺 Tab 收敛为 **5 个高内聚工作区** + **48px 顶部命令栏** + **196px 紧凑左侧导航轨**，消除冗余头部占位。
- **Geek-IDE 视觉系统与微交互**：建立暗黑优先（Obsidian Slate + Linear/Cursor 风格 luminance 分层 + Electric Indigo 强调色）与浅色双主题 Token 体系，全量数值等宽对齐，确保 WCAG 2.1 AA 对比度（小字 `≥ 4.5:1`）。
- **100% 功能对等与缺陷修复**：完整覆盖现有 36 个 Tauri 命令及前端并发防线，同时顺带修复已发现的存量缺陷（`debug.js` 刷新按钮错误期待数组、部分异步动作缺少并发锁）。
- **`HideToTray` WebView 销毁与重建**：关闭到托盘时销毁 `"main"` `WebviewWindow` 释放 WebView2 进程，托盘/单实例唤起时按配置与记忆尺寸重建窗口，并确保 `auto_start_proxy` 不会在托盘重开时误重启已被停止的内核。
- **契约测试完整迁移**：把 280 条既有测试中的源码正则扫描用例升级为可信的 Vitest + `@testing-library/svelte` 行为/组件测试与精准构建产物校验，保持所有安全、IPC、CSP、对比度与防竞态防线不降级。

### 1.3 Non-Goals（非目标）

- 不重写或迁移 Python 反代内核（`*.py`）至 Rust。
- 不更改磁盘配置文件格式与路径（`settings.json`、`accounts.json`、`window.json`、`model_settings.json` 等保持 100% 向后兼容）。
- 不修改现有 Rust 后端业务命令的参数名、返回值结构或事件名（`proxy-status-changed`）；仅在 `lib.rs` 新增/调整窗口生命周期及首次启动判定支持。
- 助手不在本地擅自执行 `npm run tauri build`（仍由仓库主在代码与测试全绿后手动执行构建）。

### 1.4 Anti-Goals（绝不允许退化的红线）

- 绝不触发 Tauri 打包 CSP 阻断：保持 `script-src 'self'`（无 `unsafe-inline` / nonce），前端严禁出现内联 HTML 事件属性（`onclick="..."` 等）及 Svelte `{@html ...}` 非转义插值。
- 绝不弄错 Tauri IPC 键名大小写：`model_save_config`（`modelId`, `reasoningEffort`）、`usage_events`（`pageSize`, `sinceMs`）、`snapshot_replay`（`apiKey`）维持 `camelCase`；`AppConfig` 序列化字段维持 `snake_case`。
- 绝不退化并发与安全门禁：保留全部请求序号（`_seq`）、`saveChain` 串行写盘、写前读盘 `dirty-merge`、`openExternal` 仅允许 `http:`/`https:`、Mock 日志脱敏（不打参数）、Hermes 只读手动引导（严禁一键写入/删除）。

---

## 2. 技术选型（Approaches）

| 维度 | 方案 A：Svelte 5 + TypeScript（**已选定**） | 方案 B：零框架原生 ESM 重构 |
|---|---|---|
| 渲染与状态 | Svelte 5 编译期响应式（`$state`/`$derived`/`$effect`），零虚拟 DOM 开销 | 手写 DOM 挂载与局部更新胶水 |
| 类型安全 | TypeScript 全覆盖 36 条 IPC 参数/返回值与 `AppConfig` 字段对齐 | 无静态类型，重构易漏字段 |
| 测试迁移 | 逻辑抽入纯 `.ts` + 组件用 `@testing-library/svelte` + Vitest；交叉契约保留 `node --test` | 可继续沿用 `dom-stub.mjs` 但仍大量耦合 DOM ID |
| 选型结论 | **采用方案 A**。9 个高密度管理视图之间存在频繁状态联动（如服务运行态联动签到/测试按钮、API Key 联动接入引导、夜间窗口联动模型倍率），Svelte 5 组件化收益显著且产物体积极小。 | 仅适合小修小补，不适合推翻重做排版架构。 |

---

## 3. 架构与约束总览

### 3.1 必须严格遵守的项目约束

1. **CSP 与 XSS 安全**：`src-tauri/tauri.conf.json` 配置 `script-src 'self'`；`public/theme-preset.js` 继续通过 `<script src="/theme-preset.js"></script>` 同步预置主题；所有动态文本使用 Svelte 默认文本插值 `{...}`（禁用 `{@html}`）。
2. **更新脚本与构建产物校验**：
   - `vite.config.js` 保持文件名与核心选项不变（`base: './'`、`outDir: 'dist'`、`target: 'chrome105'`、注入 `__APP_VERSION__` / `__GIT_HASH__` / `__BUILD_FINGERPRINT__`），产出 `dist/assets/index-*.js` 以通过 `scripts/verify_build_artifact.py` 检查。
   - `scripts/app-update/windows.ps1` 第 842 行 `$frontendInputsChanged` 正则需同步纳入 `tsconfig\.json$|svelte\.config\.js$|vitest\.config\.ts$`，避免自更新误跳过前端重编。
3. **WCAG 2.1 AA 文本对比度**：深色与浅色主题下 `--text-muted` 在各自最坏容器背景上对比度 `≥ 4.5:1`，且视觉层级严格弱于 `--text-secondary`；实时日志终端固定黑底区域提示文字 `.log-console-hint` 保持 `≥ 4.5:1`。
4. **跨语言与配置边界**：`settings.js` → `settings.ts` 保留完整的 `AppConfig` 14 个字段校验，与 `src-tauri/src/lib.rs` 严格一一对应；不破坏 `test_settings_payload_contract.test.js` 的跨文件字段覆盖断言。

---

## 4. 新信息架构与界面布局设计

整体面向 `960×680`（最小 `820×580`）桌面窗口优化：放弃旧版“9 个平铺长菜单 + 侧栏状态卡 + 72px 双行内容头 + 页内标题栏”的冗余堆叠，改为 **紧凑双区桌面工作台（196px 导航轨 + 48px 顶部命令栏 + 自适应内容画布）**。

### 4.1 全局壳体结构

```text
+--------------------+--------------------------------------------------------------+
|  WorkBuddy2API     | [总览]   ● 运行中 :8787 · 活跃账号 · 脱敏已开    [重启] [停止] |
|  v0.3.3 · abc1234  +--------------------------------------------------------------+
+--------------------+                                                              |
| 工作台             |                                                              |
|  > 总览            |   (当前工作区内容，或带内部 Segmented Sub-tabs)               |
|  > 账号与配额      |                                                              |
|                    |   - 无重复的 page-header + section-title-row                 |
| 开发与接入         |   - `960x680` 默认视区较旧版垂直净增 ~80-110px 可用高度       |
|  > 模型与接入      |                                                              |
|                    |                                                              |
| 观测与系统         |                                                              |
|  > 观测与调试      |                                                              |
|  > 系统设置        |                                                              |
|                    |                                                              |
|--------------------|                                                              |
| [深色 / 浅色]      |                                                              |
| [● 检查更新]       |                                                              |
+--------------------+--------------------------------------------------------------+
```

- **左侧导航轨（`LeftRail`，宽 `196px`，当视口宽度 `< 860px` 时保持可紧凑展示）**：
  - 顶部品牌区：Logo + `WorkBuddy2API` + 可点击复制完整构建指纹的 `#app-ver` 徽章（`v0.3.3 <hash>`）。
  - 3 组 5 个一级工作区（`sessionStorage` 记忆键延续 `'workbuddy2api.tab'`，对旧 tab 值如 `'oauth'`/`'agents'`/`'logs'`/`'usage'`/`'debug'` 自动映射到新工作区与对应子视图，保证兼容）：
    - **工作台**：`overview`（总览）、`accounts`（账号与配额）
    - **开发与接入**：`models`（模型与接入）
    - **观测与系统**：`observability`（观测与调试）、`settings`（系统设置）
  - 底部工具区：深/浅双态主题分段开关（持久化至 `'workbuddy2api.theme'`，保留 `'codebuddy2openai.theme'` 读取回退）、检查更新入口（带未读更新指示点与状态 Tooltip）。
- **顶部命令栏（`TopCommandBar`，高 `48px`）**：
  - 左侧：当前工作区标题 + 全局状态药丸（`运行中` / `已停止`、监听端口 `:8787`、运行模式 `dash-mode`、活跃账号昵称、脱敏徽标、最近探测时间）。
  - 右侧：全应用唯一的生命周期控制按钮组（`启动服务` / `重启` / `停止`），严格遵循 `lifecyclePending` + `_healthSeq` 互斥禁用规则。

### 4.2 五大工作区详细设计（100% 功能映射）

#### 工作区 1：`overview`（总览）
合并原「服务看板」并提炼信息密度：
- **上部 Bento 双栏（等高卡片）**：
  - **左卡 · 网关状态**：监听端口、运行架构（`dash-mode`）、脱敏状态、当前活跃账号、支持协议徽章（动态消费 `server.protocols` 数量/列表，绝不硬编码「OpenAI 兼容」）、最近健康检测时间。
  - **右卡 · 接入端点速览**：`Base URL` 与 `API Key` 带单行一键复制框；下方三列紧凑协议端点卡片（`OpenAI Chat /v1/chat/completions`、`Anthropic /v1/messages`、`Responses /v1/responses`），端口随 `state.port` 实时联动并支持单卡复制。
- **下部 · 实时连通性探测**：
  - 协议选择器（`chat` / `messages` / `responses`）、`测试连通性` 按钮（离线时自动禁用）、结果面板展示状态标签、协议、测试模型 `glm-5.3-flash`、**首字时延（TTFT）突出芯片**、总耗时、响应/报错正文。

#### 工作区 2：`accounts`（账号与配额）
合并原「账号与资产」、「授权新账号」与「多账号调度策略」：
- **顶部动作条**：`+ 网页授权登录` 主按钮（呼出 **OAuth 授权抽屉/弹窗** `OAuthDrawer`）、`每日签到`（受 `state.running` 门控 + `today_checked_in` / `event_ended` 状态锁定）、`刷新全部`（同步账号、额度、限流与用量汇总）。
- **OAuth 授权抽屉（`OAuthDrawer`）**：
  - 覆盖原独立「授权新账号」Tab 的全部逻辑：`auth_begin({ platform: 'console' })` → 自动外链打开授权 URL + 展示手动复制链接与「在浏览器打开」按钮 → 2s 轮询 `auth_poll`（上限 120 次 ≈ 4 分钟），由 `pollGen` + `pollInFlight` 保证并发严格为 1 且取消后陈旧响应绝不拉起浏览器或弹出 toast；授权成功自动刷新账号列表并关闭抽屉。
- **主区双列**：
  - **左 · 当前活跃账号与积分包**：账号昵称/UID/到期状态/手动刷新 Token 按钮；总积分进度条 + 各资源包明细行。若读取账号列表失败（`status !== 'fulfilled'`），渲染明确错误卡与重试按钮（绝不伪装成「未登录」）；若列表为空，渲染空态卡并带一键触发 OAuth 登录的 CTA。
  - **右 · 流控观测与轮换策略（上下堆叠紧凑卡）**：
    - **流控与网关能力卡**：展示 `nightFree` 夜间限免状态（明确注明「指定模型」）、`rotation.soonest_expire_day` 临期优先徽章、`models` 限流状态（`当前账号受限`/`备用账号避让`/`已恢复` + `lastSeenLocal` 上次触发时间）、`rollingUsage` 今日/5h 请求与 429 计数、`fallbacks` 静默降级感知（requested → actual）、`server` 能力元数据（`protocols` / `maxBodyMb`）。
    - **轮换调度策略卡**：调度模式选择（`off` / `failover` / `roundrobin`）、切换阈值 `1..100`（选 `roundrobin` 且 `N=1` 时即时渲染警告「轮换调度无效（N=1 等价原地不动）」且纯 UI 渲染不调 disk IO）、当前活跃账号 `rotation.active_uid` 展示、保存后立即回读 `get_app_settings` 验证并消费 `config_source` 显示「即时生效」。
- **底部 · 多账号池网格**：
  - 紧凑 2–3 列卡片，明确区隔 `● 活跃中` 与 `○ 待机就绪`、到期提示、按 `uid` 归因的账号独立冷却徽标（`accountCooldowns`）、一键切换（`accounts_switch`）与二次确认删除（`accounts_delete`）。

#### 工作区 3：`models`（模型与接入）
合并原「模型与接口」与「Agent 接入引导」，通过工作区顶部 **Segmented Sub-tabs** 切换（`模型矩阵` | `Agent 接入`）：
- **子视图 A · 模型矩阵**：
  - 紧凑工具栏：本地模型名实时过滤框、标签下拉筛选器（固定定位防表头裁切，过滤 `'craft'` 标签，为 `availability === 'unavailable'` 注入虚拟 `'需授权'` 标签，列表项 `tabindex="0"` + `role="button"` + `Space/Enter` 键盘可达）、「从云端同步模型列表」按钮（补充 `inFlight` + `_seq` 防竞态锁，失败明确报错不覆写现有列表）。
  - 矩阵表格：模型 ID 为原生 `<button class="model-id-copy" data-copy-model="...">`（hover 显复制图标，点击走 `copyToClipboard`）；计费倍率支持三态排序（降序/升序/默认，未知/`'—'` 永远排在末尾）并集成 **23:00–08:00 CST 动态夜间窗口计算与定时边界自动重算**；上下文窗口只读展示；思考强度展示且可点击打开 `ModelEditModal`（仅编辑思考强度 `model_save_config({ modelId, reasoningEffort })`，绝不提供或提交 `contextWindow`）；自定义标签与 `ModelBadge` 渲染。
  - 下方快速接入代码卡：Claude Code CLI 与 Python OpenAI SDK 片段，直接插值 `apiKey`（天然规避 `String.replace` 的 `$&`/`$$` 展开陷阱）+ 一键复制。
- **子视图 B · Agent 接入引导**：
  - 四张结构一致的接入卡片（2×2 网格）：
    1. **Hermes Agent**（严格只读手动引导：调用 `agent_detect` 与 `hermes_endpoint_guide`，展示状态与 YAML/步骤，**严禁**提供一键配置或移除按钮）。
    2. **ZCode CLI**（支持自动检测 `zcode_guide` 与移除 `zcode_remove`）。
    3. **Claude Code CLI**（Anthropic Messages 直连引导，Bash/PowerShell 片段一键复制）。
    4. **Codex CLI**（OpenAI Responses 协议 `/v1/responses` + `~/.codex/config.toml` 中 `wire_api = "responses"` 引导）。

#### 工作区 4：`observability`（观测与调试）
合并原「用量统计」、「实时运行日志」与「调试」为统一观测工作台，通过顶部 **Segmented Sub-tabs** 切换（`用量分析` | `实时日志` | `快照调试`）：
- **子视图 A · 用量分析**：
  - 筛选栏：时间范围选择（`4h` / `24h` / `today` / `7d` / `30d` / `all`，变更时先用 `_lastUsageData` 本地即时重绘，再发起单次后台刷新并用 `_usageRequestSeq` 丢弃过期响应）+ 手动刷新。
  - 4 个单行 KPI 卡片（总请求、成功率、总 Tokens、平均时延 & TPS）+ 48 槽响应式 SVG 柱状图（空数据时清空 X 轴后再渲染「暂无数据」）。
  - 下半区支持内部切换或上下分栏展示「请求明细」与「按模型分布」：明细支持模型名 350ms 防抖搜索、结果筛选（全部/成功/失败）、重置与 50 条/页分页（严格传 camelCase `{ page, pageSize, model, status, sinceMs }`），渲染降级与重试信息。仅在当前处于 `observability` 且子视图为 `usage` 时每 30s 静默轮询。
- **子视图 B · 实时日志**：
  - 保留高对比固定深色终端容器（`#0b0d11` 正文 / `#151821` 顶条），顶条集成「自动滚动」开关（`aria-pressed` 同步）、刷新、打开日志目录、清空日志（二次确认）。
  - 严格保留滚动几何测量不变量：写入日志前测量 `scrollHeight - scrollTop - clientHeight < 8`，用户上滑阅读历史时自动关闭自动滚动；仅当位于 `observability` 的 `logs` 子视图且页面可见时每 2s 轮询（新增 `logsInFlight` 守卫避免堆积）。
- **子视图 C · 快照调试**：
  - 彻底改造为 **Master-Detail 左右分栏**：左侧 `320px` 快照流水列表（时间、端点、状态徽章、模型、耗时），右侧详情面板展示完整脱敏请求/响应 JSON 与操作按钮（`基于快照重放` 经确认弹窗调用 `snapshot_replay` 并传 camelCase `{ id, port, apiKey }`；`复制 curl`）。
  - **修复存量 Bug**：原 `debug.js` 中 `#btn-refresh-debug` 点击时错误判断 `Array.isArray(list)` 并调用不存在的 `renderSnapshotsList()`，重构后统一走 `loadSnapshots()`（消费 `{ snapshots, total }` + `_snapshotsRequestSeq` 防竞态）。

#### 工作区 5：`settings`（系统设置）
改用 **左侧小目录锚点 + 右侧紧凑分组列表**（带「即时生效」/「需重启内核生效」徽标），完整保留 14 个 `AppConfig` 字段及全部防线：
1. **网络与端点**：监听端口（`1024..65535`，带编辑防覆写 `portTouched`）、启动时自动拉起反代、允许其它设备访问（`0.0.0.0` 全网卡/VPN/虚拟网卡风险说明 + 未设 API Key 时阻止开启 + `lan_ipv4` 展示）。
2. **安全与鉴权**：客户端 API Key（CSPRNG 32 位十六进制 `crypto.getRandomValues` 生成、复制、清空，含 Bearer / `x-api-key` 说明）、内容安全脱敏（`--desensitize`）。
3. **模型与窗口行为**：`/v1/models` 清单模式（`all` / `available`，动态展示与客户端 `Discover models` 边界说明且不宣称「需重启」）、关闭主窗口行为（`hide_to_tray` 销毁窗口保活服务 / `quit` 退出）、外部 CMD 调试黑框、凭据目录路径（只读+复制）。
4. **日志、快照与高级运行时**：结构化日志级别（`info` / `debug` / `trace`）、落盘完整正文（隐私警示）、请求快照开关与保留条数（`10..2000`）、高级运行时环境变量说明区块（`#runtime-advanced-hint` 保留环境变量+重启内核要求）。

- **持久化引擎**：沿用严格串行 `saveChain` 队列 + 写前读取 `get_app_settings()`（读取失败直接中止写入，绝不以陈旧缓存覆盖磁盘）+ `dirty-merge`（仅覆盖 `patch` 中显式传入的键，支持 `{ api_key: '' }` 显式清空）。

---

## 5. 视觉设计系统（Tokens & 微交互）

### 5.1 主题色板（严格满足 WCAG AA 对比度）

| Token | Dark（默认 · Obsidian Slate） | Light（Developer Paper） | 说明 |
|---|---|---|---|
| `--bg-app` | `#090b0f` | `#f6f7f5` | 主画布底色 |
| `--bg-sidebar` | `#0e1117` | `#eff1ed` | 左侧导航轨（Light 保留 `#eff1ed`） |
| `--bg-card` | `#131720` | `#ffffff` | 卡片/面板底色 |
| `--bg-elevated` | `#191f2c` | `#f2f4f0` | 悬浮/抬升容器底色 |
| `--border` | `rgba(255, 255, 255, 0.08)` | `#e2e5de` | 1px 极细结构线 |
| `--accent` | `#5e6ad2` | `#4f46e5` | 主强调色（Linear Indigo） |
| `--accent-hover` | `#7170ff` | `#4338ca` | 主交互悬停态 |
| `--text-primary` | `#f3f4f6` | `#1e293b` | 主文本 |
| `--text-secondary` | `#9ca3af` | `#475569` | 次级说明文本 |
| `--text-muted` | `#7b8494` | `#5a6778` | 辅助文本（在 Dark `#131720` 与 Light `#eff1ed` 上均需 `≥ 4.5:1`，且亮度严格弱于 `--text-secondary`） |
| `--success` / `--warning` / `--danger` | `#10b981` / `#f59e0b` / `#ef4444` | `#059669` / `#b45309` / `#dc2626` | 仅用于真实运行/限流/错误语义 |

### 5.2 排版与微交互规范

- **字体栈**：UI 使用 `'Inter', 'Segoe UI', system-ui, -apple-system, sans-serif`；端口、UID、Token、延迟、倍率、时间、代码、日志统一使用 `'JetBrains Mono', 'Cascadia Mono', ui-monospace, Consolas, monospace` + `font-variant-numeric: tabular-nums`。
- **可访问性与微交互**：
  - 所有交互控件具备 `:focus-visible` 焦点环（`2px solid var(--accent)`）。
  - 开关控件（Switch）使用视觉隐藏（`1px` + `opacity: 0` + `position: absolute`），禁止 `display: none`，确保键盘可达。
  - 复制按钮点击后 `1.5s` 内切换为勾选态反馈；按钮点击带 `150ms` 轻微按压反馈；表格支持键盘上下/Tab 导航。

---

## 6. `HideToTray` WebView 销毁与重建架构（Rust 侧改造）

修改 `src-tauri/src/lib.rs`，使隐藏托盘时彻底释放 WebView2 进程、点击托盘时无感重建窗口：

1. **托管首次启动标记**：
   - 新增托管状态 `pub struct InitialStartupGate(pub std::sync::atomic::AtomicBool);`（初值 `true`）。
   - 新增命令 `#[tauri::command] fn claim_initial_startup(state: State<'_, InitialStartupGate>) -> bool`，内部执行 `state.0.swap(false, Ordering::SeqCst)`。
   - **关键意义**：首次开窗返回 `true`，前端执行 `auto_start_proxy`（如果开启）和静默更新检查；之后用户隐藏到托盘、在托盘停止内核、再点开界面时返回 `false`，前端只同步实时状态和恢复进行中的更新弹窗，**绝不会把用户在托盘手动停掉的内核重新拉起**。
2. **事件循环改用 `.build().run(...)`**：
   - 拦截 `RunEvent::ExitRequested { api, code, .. }`：当 `code.is_none()`（最后一个窗口关闭触发的自然退出请求）时调用 `api.prevent_exit();`，保持 Rust 进程、系统托盘与 `ProxyHandle` 存活；当 `code.is_some()`（托盘「退出」、`CloseAction::Quit` 或更新器调用 `app.exit(0)`）时正常放行退出。
3. **窗口关闭策略（`WindowEvent::CloseRequested`）**：
   - 同步落盘当前窗口逻辑尺寸（避免 `< 500ms` 去抖窗口期尚未写盘即关闭）。
   - `CloseAction::HideToTray`：**不再调用 `api.prevent_close()` 与 `window.hide()`**，放行窗口关闭销毁，WebView2 进程随 `"main"` 销毁而退出。
   - `CloseAction::Quit`：先调用 `commands::stop_for_exit(&handle)`，再显式调用 `app.exit(0)`（带 `Some(0)` 跳过 `prevent_exit()`）。
4. **提取公共重建助手 `show_or_recreate_main_window(app: &tauri::AppHandle)`**：
   - 若 `app.get_webview_window("main")` 存在：`show()` → `unminimize()` → `set_focus()`。
   - 若不存在：通过 `tauri::WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])` 重建 `"main"` 窗口（`capabilities/default.json` 已匹配 `"windows": ["main"]`），并读取 `load_window_size()` 恢复逻辑尺寸。
   - **三处入口统一调用**：`tauri_plugin_single_instance` 回调、托盘菜单 `"open"`、托盘左键单击（当窗口已打开且可见时，左键单击调用 `window.destroy()` 直接销毁窗口，绕过 `CloseRequested`，避免 `CloseAction::Quit` 模式下误触左键导致整程序退出）。
5. **新窗口挂载时状态恢复**：
   - 前端 `App.svelte` 挂载后自动触发 `initTheme()`（`public/theme-preset.js` 已先同步设定 `data-theme`，零闪白）、`checkHealth()`、`loadAgentsStatus()`、`loadModelsMatrix()` 与当前记忆 Tab 的数据加载，瞬间与后台状态对齐。

---

## 7. 前端代码目录与模块划分

```text
index.html                         # 精简挂载壳 (<div id="app"></div>) + /theme-preset.js
public/theme-preset.js             # <head> 同步防闪白主题脚本
svelte.config.js                   # Svelte 5 配置
tsconfig.json                      # 严格 TypeScript 配置
vitest.config.ts                   # Vitest + svelteTesting + jsdom 配置
src/
  main.ts                          # 先挂载全局错误监听，再 mount(App)
  App.svelte                       # 壳体：LeftRail + TopCommandBar + 5大工作区 + 全局弹窗/Toast
  styles/
    tokens.css                     # Dark / Light 设计系统变量（WCAG AA 约束源）
    base.css                       # 排版、tabular-nums、滚动条、focus-visible
    components.css                # 通用按钮、徽章、卡片、表单、开关、模态、抽屉样式
  lib/
    api/
      tauri.ts                     # 强类型 invokeTauri / openExternal / listen / setBackgroundColor
    stores/
      app.svelte.ts                # workspace / subtab 路由、健康轮询、visibilitychange 暂停/恢复
      settings.svelte.ts           # AppConfig 串行保存链 (saveChain) + dirty-merge
      toast.svelte.ts              # Toast 通知队列
      confirm.svelte.ts            # Promise 确认弹窗状态机
      error.svelte.ts              # 全局异常弹窗（module load 即注册 window 监听）
      update.svelte.ts             # 应用更新检查与交接轮询
    domain/
      guards.ts                    # SeqTracker / SingleFlight 通用并发防线
      models.ts                    # 夜间窗口计算、三态倍率排序、标签清洗
      usage.ts                     # 范围筛选、summarizeClipped、48槽聚合
      rotation.ts                  # 轮换策略纯 UI 推导（N=1 警告等）
      commit-changelog.ts          # Conventional Commits 分组摘要
      agents-snippets.ts           # Claude Code / Codex CLI 字面量配置生成
  components/
    LeftRail.svelte
    TopCommandBar.svelte
    ConfirmModal.svelte
    UpdateModal.svelte
    ErrorOverlay.svelte
    ToastStack.svelte
    OAuthDrawer.svelte
    ModelEditModal.svelte
  views/
    OverviewView.svelte
    AccountsView.svelte
    ModelsView.svelte
    ObservabilityView.svelte
    SettingsView.svelte
```

---

## 8. 测试体系迁移与本地验证策略

`npm test` 现状为 **38 个文件 / 280 条测试**，分两类迁移以做到**零防线丢失**：

1. **保留 `node --test tests/*.test.js`（基础设施 + 跨语言边界契约）**：
   - 8 个纯后端/PS1/Workflow/Turing 文件（49 条）保持原样不动。
   - 跨层契约测试（如 `test_settings_payload_contract.test.js` 核对 Rust `AppConfig` 字段全覆盖、`test_app_update_contract.test.js` 核对 `windows.ps1`/`update.rs`、`test_ipc_contract_and_csp.test.js` 校验 `dist/index.html` 与 `index.html` 无内联脚本且 `.svelte` 禁用 `{@html}`、`test_text_contrast_contract.test.js` 动态读取 `src/styles/tokens.css` 计算实际背景色与 `--text-muted` 对比度、`test_hermes_manual_guide.test.js` 锁定无 Hermes 写入入口）更新文件路径与规则，消除对 Svelte 语法的误报。
2. **引入 Vitest + `@testing-library/svelte` + `jsdom`（真实行为与组件契约）**：
   - 把原依靠 `dom-stub.mjs` 和脆弱正则扫描验证的逻辑与交互（如 `saveChain` 串行队列、写前读盘失败中止、`dirty-merge` 空串清空、`isNightWindowNow` 与三态排序、`OAuthDrawer` `pollGen`/`pollInFlight` 取消防重入、`AccountsView` 签到状态门控与错误态区分、`ObservabilityView` 日志几何测量与 `usage_events` camelCase 参数、`ModelsView` 字面量 API Key 替换、模型参数弹窗绝不提交 `contextWindow` 等）重写为真实 TS 单测 + Svelte 5 组件渲染交互测试。
   - 每条新测试与迁移测试均须在同轮做**变异验证（mutation check）**，确保把保护逻辑改回缺陷形态时测试必红。
3. **最终验收命令（本地全绿）**：
   - `npm run check`（`svelte-check` + `tsc` 零报错）
   - `npm run build`（Vite 构建 `dist/` 成功且 `dist/assets/index-*.js` 存在）
   - `npm test`（`node --test` + `vitest run` 全绿）
   - `cd src-tauri && cargo test --locked --quiet`（全绿，含新补充的 `InitialStartupGate` 与窗口尺寸刷新/重建单测）
   - `./.venv/Scripts/python.exe -m pytest tests/ -q` 与 `./.venv/Scripts/python.exe tests/run_isolated_tests.py`（全绿）
   - 完成后通知用户「可以构建了」，由用户运行 `npm run tauri build` 验证真机安装包与运行时表现。

---

## 9. 留给实施计划阶段敲定的细节

- 具体 npm 依赖锁定版本（`svelte@^5`、`@sveltejs/vite-plugin-svelte`、`typescript`、`svelte-check`、`vitest`、`@testing-library/svelte`、`@testing-library/jest-dom`、`jsdom`；图标沿用精简内联 SVG 组件以零运行时依赖并压缩包体）。
- 拆分逐任务 TDD 实施计划（`docs/superpowers/plans/2026-12-06-frontend-redesign-plan.md`），按「Rust 生命周期改造 → Vite/Svelte5/TS/Vitest 脚手架与 Design Tokens → 通用 Store/Domain 层（TDD）→ 5 大工作区组件（TDD）→ 契约测试迁移与全量变异验证」顺序推进。
