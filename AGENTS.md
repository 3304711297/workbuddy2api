# AGENTS.md — workbuddy2api 维护协议

给 AI Agent（与未来的自己）看的仓库操作手册。改这个仓库前先读这里，能少踩几个坑。

## 1. 这是什么

把腾讯 CodeBuddy / WorkBuddy 订阅暴露成本地 OpenAI 兼容端点（`http://127.0.0.1:8787/v1`）的
Tauri v2 桌面应用 + **Safe Rust 独立反代边车 (`workbuddy2api-core`)**。

三段代码，改动前先判断落在哪一段：

| 段 | 位置 | 规模 | 语言 |
|---|---|---|---|
| 反代内核边车 | `crates/wb2a-{types,atrest,protocol,kernel,sidecar}/` + `turing_helper.cjs` | Safe Rust (`#![forbid(unsafe_code)]`) | Rust / Node |
| 桌面前端 | `index.html`, `src/{App.svelte,main.ts}`, `src/{styles,lib,components,views}/` | 5 工作区架构 | Svelte 5 + TypeScript + Vite 8 |
| Rust 宿主后端 | `src-tauri/src/`（28 个 `.rs` 文件，`commands/` 含 7 个顶层文件及 `proxy/`、`update/` 子目录） | ~12.8k 行 | Rust |

## 2. 改完怎么验证（缺一不可）

```bash
cargo clippy --workspace --all-targets --locked -- -D warnings   # Rust 工作区零警告门禁
cargo test --workspace --locked                                  # Rust 全工作区（types/atrest/protocol/kernel/sidecar/tauri）单测 + CLI/HTTP 黑盒集成测试
node scripts/build-sidecar.mjs --dev                             # 放置 workbuddy2api-core-<triple> 供 Tauri externalBin 使用
node scripts/check-premarked-sync.mjs                            # 预标记模型表三源一致校验
npm run build && npm run check                                   # 前端构建与 svelte-check（0 errors / 0 warnings）
npm test                                                         # Node 核心契约/脚本单测 + Vitest 组件与 Store 运行时测试
```

⚠️ **改测试或写「看源码做结构/负向断言」的用例前必读（2026-09-18 修复）**：
① 剥离注释**不能用逐行正则** `line.replace(/\/\/.*$/,'')`——它既会在 LF 下吃掉字符串字面量里的
`//`（`format!("https://…")` 整行尾部被剪掉，正向断言恒失败），又会在 CRLF 下因 `.` 不匹配 `
` 而完全空转（负向断言把注释算进代码，写一句解释性注释即误报）。统一用
`tests/helpers/strip-rust-comments.mjs`（会跳过字符串/字符字面量，LF/CRLF 结果一致）。
② 用例**不得依赖真实 DNS / 公网**（如放行 `example.com`）：离线环境下正例会红、反例会提前返回而空过；黑盒边车与集成测试应通过 `--upstream-base http://127.0.0.1:<mock_port>` 指向本地 mock server。
③ 路径断言的期望值要用与实现相同的 `path.join` 推导，别写死正/反斜杠路径正则。

### 构建：用户自己跑，助手不要绕

**构建由仓库主自己执行**：`npm run tauri build`（PowerShell，仓库根）。
助手改完代码只需说一句「可以构建了」，**不要**自建隔离 target 目录、不要写替换/重建
脚本、不要试图「在不影响会话的情况下构建」——内核 `workbuddy2api-core.exe` 是 GUI 的子进程，
任何绕过方案都会弄断正在进行的对话链路。

若确需命令行（仅限明确要求时；`tauri.conf.json` 的 `beforeBuildCommand` 已自动执行 `npm run build:sidecar && npm run build`）：

```bash
npm run tauri build -- --no-bundle
```

⚠️ **NSIS 打包与边车二进制安置契约**：
`src-tauri/tauri.conf.json` 通过：
- `bundle.externalBin = ["binaries/workbuddy2api-core"]` 打包原生 Rust 边车可执行文件；
- `bundle.resources = {"../turing_helper.cjs": "turing_helper.cjs"}` 以 **map 形态**放置 Turing SDK 辅助脚本到资源根（防 `_up_/` 路径错位）。
- `src-tauri/binaries/` 下真实编译产物由 `.gitignore` 排除、不入库，仅保留占位 `src-tauri/binaries/README.md`；发版或本地构建前先运行 `npm run build:sidecar`（Release）或 `node scripts/build-sidecar.mjs --dev`。
- `.github/workflows/release.yml` 在 `npm run tauri build` **之前**自动执行 `npm run build:sidecar`（仅 Windows），`ci.yml` 保持「只检查、不打包」。
- 边车二进制解析顺序（改动必读，`proxy/lifecycle_tests.rs::sidecar_resolver_tests` 锁定）：
  主程序同目录（NSIS `externalBin` 落点）→ Tauri `resource_dir`（直接或 `binaries/` 子目录）→ 祖先目录 `binaries/<triple>` / `src-tauri/binaries/<triple>` / `target/{release,debug}/<plain>` → 当前工作目录候选。
- 契约：`tests/test_bundle_runtime_workflow_contract.test.js`。

⚠️ **`windows.ps1` 必须带 UTF-8 BOM（真实踩过的无声闪退）**：Windows PowerShell 5.1
读无 BOM 的 UTF-8 文件时按 ANSI/GBK 解码，中文注释变乱码打散引号配对 → **19 个解析
错误 → 脚本在写第一行日志之前就死了**，表现为「点更新闪退且无日志无状态文件」。
5.1 只认 BOM 才按 UTF-8 读。写入后必须确认文件头是 `EF BB BF`（契约测试锁定）。
⚠️ **方法调用的参数列表里禁止出现管道（2026-09-20 用户实测「点更新一直卡在更新中」的根因）**：
`[string]::Join("`n", @(...) | Where-Object { $_ })` 会被解析器提前闭合参数列表，
产生 **4 个解析错误**（报在 L895 缺 `)`、L768 块未闭合、L910 意外 `}`——**报错行会误导，
真凶是那一行的管道**）。PowerShell 解析失败时**一行都不执行**，于是无日志、无状态文件，
而 Rust 侧 8s `handoff-ready` 握手超时后按设计保持 GUI 存活 ⇒ 用户看到「一直卡在更新中」
且无任何可查线索。正确写法：管道结果先加括号成表达式，再用 `-join` 拼接：
`(@($a, $b) | Where-Object { $_ }) -join "`n"`。同类禁令适用于任何 `.Method(... | ...)`。
⚠️ **脚本内函数必须在任何调用点之前定义（同一轮实测发现的第二处静默死亡）**：
顶层语句自上而下执行，**函数在定义前不可见**；互斥锁代码块在冲突/异常分支调用
`Write-Log`，而它定义在锁块之后 → 一旦锁冲突就抛 `CommandNotFoundException`，
且因「写日志的动作本身依赖这个函数」连一行日志都留不下（与上面的语法错误表现完全一致、
极难区分）。**新增函数时，把定义放在首个调用点之前**；契约测试已锁定「顶层调用点
不得早于定义」（函数体内的调用不算——运行时才解析）。
⚠️ **交接握手的判据必须是「已到达 handoff-ready 或更晚」，绝不是 `phase == "handoff-ready"` 等值比对（2026-09-20 用户实测「等待应用退出超时」的根因）**：
脚本 `Start-ProgressWindow` 末尾写 `handoff-ready` 后，主流程**同一语句块**紧接着写
`preparing`——实测两写间隔 **2.1 ms**，而 Rust 轮询间隔 **150 ms**，等值比对命中概率仅
1.4% ⇒ 8s 后 Fail-Closed 拒绝退出（符合设计）⇒ 脚本干等 GUI 180s ⇒ `gui-exit-timeout`。
现象：进度视窗正常出现，但 3 分钟后报「更新失败：等待应用退出超时 / PID xxxx 仍在运行」。
判据用 `phase_is_handoff_ready_or_later()`（白名单含 handoff-ready 及其后所有阶段；
`failed` 保持独立分支=中止退出而非判就绪）。**任何"等待某个瞬时状态"的握手都有此风险：
先量该状态的实际存活时间，与轮询间隔比较，命中率 = 存活/间隔。**
⚠️ **退出前必须显式停反代内核，否则孤儿占端口会让更新的启动确认阶段失败**：
`apply_app_update` 的 `handle.exit(0)` 不调 `proxy_stop` 时，`workbuddy2api-core.exe`（**无父进程
退出检测**）变孤儿继续监听端口 ⇒ 脚本第 7 步 `Wait-PortReleased` 30s 超时 ⇒
`port-not-released` 中止更新。托盘「退出」分支（lib.rs `"quit"`）是显式停内核的，
更新路径必须同口径。**同一进程有多个退出入口时，逐个核对它们是否都做了必要的清理。**
⚠️ **这两类"解析/定义阶段静默死亡"的通用排查手段**：`Parser::ParseFile` 静态分析
（解析不执行、无副作用）比追日志快得多：
`[System.Management.Automation.Language.Parser]::ParseFile($p, [ref]$null, [ref]$errors)`，
pwsh 7+ 与 5.1 都要跑一遍（两者报错数可能不同）。**"无日志无状态文件" ≠ 脚本内某步失败，
而应首先怀疑脚本根本没跑起来**——优先查 `update` 目录里有无浏览器临时 profile
（`$env:TEMP/workbuddy2api-update-ui-*`，脚本跑到启动视窗才会有），它是"脚本执行过"的铁证。
⚠️ **`which()` 在 Windows 不能用 `is_file()`**：Store 版 pwsh 的
`%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe` 是 AppExecLink 重解析点，`is_file()`
对它返回 false → which 静默找不到 pwsh → 回退 5.1 → 触发上述 BOM 死亡链。
判定用 `fs::metadata().is_ok()`（`update.rs::path_is_executable`）。
⚠️ **PowerShell 7 优先与绝对路径解析（2026-09-24 用户实测修复）**：
`resolve_powershell()` 必须**优先探测 pwsh 7**，包括 `POWERSHELL` 环境变量、PATH 上的 `pwsh`，以及常见物理安装路径（`%ProgramFiles%\PowerShell\7\pwsh.exe`、`%LOCALAPPDATA%\Programs\PowerShell\7\pwsh.exe`、WindowsApps 等）；仅在全无 pwsh 7 时才降级到系统自带的 Windows PowerShell 5.1。且**必须返回规范绝对路径**（`PathBuf.to_string_lossy()`），禁止返回裸名 `"pwsh"`（会导致 cmd 子进程在非标准 PATH 下定位失败或 Store 别名拒绝访问）。
⚠️ **spawn 更新脚本的三重 flag 陷阱与窗口标题（改用 `cmd start "WorkBuddy2API 更新程序" /min` 包装）**：
实测对照（Rust 同款 creationflags 逐变量，覆盖 Store 别名/物理路径 pwsh/PS 5.1）：
① `DETACHED_PROCESS`(0x8) → 进程 spawn 成功但**静默不执行任何脚本**就退出（无日志、无状态文件）；
② `CREATE_NO_WINDOW`(0x08000000) → 脚本能跑，但**控制台被完全隐藏**，用户看不到任何进度
（2026-09-20 用户实测反馈「Hermes 能看到进度，你这个看不到」）；
③ `CREATE_NEW_CONSOLE`(0x10) → 可跑且有窗口，但脱离性与外观不如方案④。
**正解（对齐 Hermes `apps/desktop/electron/updater-process.ts:158`）**：
`cmd /d /s /c start "WorkBuddy2API 更新程序" /min <powershell_abs_path> -File <script>` —— cmd 立即退出、脚本获得**自己的最小化控制台**，
既解决 console 初始化问题（克服 ①），又让 `Write-Host` 的进度对用户可见（克服 ②）。
⚠️ **start 的第一个参数必须赋予明确标题，且脚本内必须二次锁定窗口标题**：若传空串 `""`，Windows 控制台窗口标题栏会退化显示为 `cmd.exe`；同时 Windows 在提权模式（Administrator）下有将控制台标题退化为 cmd 路径的缺陷，因此脚本启动时必须同时由 `$Host.UI.RawUI.WindowTitle` 与 `[Console]::Title` 将窗口标题强行固化为 `WorkBuddy2API 更新程序`。
Rust 侧**不得再设置任何 `creation_flags`**。契约锁定：
`tests/test_app_update_contract.test.js` 的 spawn flags 断言（禁 DETACHED_PROCESS / 禁 CREATE_NO_WINDOW / 禁 .creation_flags()，且锁定标题非空）。
⚠️ **控制台 UTF-8 编码与 VT100 / 进度条渲染三件套（2026-09-24 修复）**：
① **中文识别乱码**：Windows PowerShell 5.1 / 默认控制台代码页为 CP936(GBK)，git/cargo/npm 输出 UTF-8 中文时会大面积乱码。脚本开头必须显式设置 `[Console]::OutputEncoding = [Console]::InputEncoding = $OutputEncoding = UTF-8` 与 `$env:LESSCHARSET = 'utf-8'`。
② **ANSI 虚拟终端支持**：`Wb2aConsole` 除了清除 QuickEdit 外，必须在输出流设置 `ENABLE_VIRTUAL_TERMINAL_PROCESSING(0x0004)`，确保控制台具备原生解析 ANSI 转义序列与动态进度条的能力。
③ **构建进度条与流式回显**：`$out = & $cmd 2>&1` 会因非 TTY 管道导致 Cargo 默认关闭进度条且阻塞至执行结束；构建前必须注入 `$env:CARGO_TERM_PROGRESS_WHEN = 'always'`、`$env:CARGO_TERM_PROGRESS_WIDTH = '80'`（Cargo 1.80+ 在 non-tty 且 progress=always 下强制要求提供 width）与 `$env:CARGO_TERM_COLOR = 'always'`，且 `Invoke-Logged` 改用管道实时流式回显到控制台，恢复构建动态进度。
⚠️ **光有控制台窗口不够 —— 脚本必须把进度 `Write-Host` 回显，否则用户在窗口里看到的是空白**：
实测本脚本 `Write-Host` 调用数曾为 **0**（只写文件日志），给窗口等于白给。修法：`Write-Log` 在
写文件后追加 `Write-Host "[$Level] $Message"`（Hermes 的 `Write-HandoffLog` 内部同样有 `Write-Host $line`）。
两个动作缺一不可：**分配控制台（cmd start /min）+ 往里写（Write-Host）**。
⚠️ **界面不可用应是「回退」而非「中止」（`Start-ProgressWindow` 语义变更）**：
旧版缺 ui.html / 缺 Chromium 就 `exit 1`，等于「没有浏览器就不能更新」；现在既有控制台可显示进度，
每条界面失败路径都改为写 `handoff-ready` 后回退到控制台。⚠️ 每个回退出口**都必须写 `handoff-ready`**
（漏写会让 Rust 侧永远等不到信号、8s 后 Fail-Closed 拒绝退出 ⇒ 又变成「卡在更新中」）。
⚠️ **更新脚本中原生命令（git）绝不能管道直连 `Select-Object -First 1`（「不是有效的 git 检出」最终根因）**：
在 PowerShell 7（`pwsh`）下，原生可执行文件（如 `git rev-parse HEAD`）若直接通过管道流向
`Select-Object -First 1`，下游提取首行后会提前关闭输入流以终止管道。这会导致 upstream 原生进程被
非正常终止，PowerShell 因而将 `$LASTEXITCODE` 置空为 `$null`。而在 PowerShell 中，`$null -ne 0` 为 `$true`，
导致 `if ($LASTEXITCODE -ne 0 -or -not $previousSha)` 恒成立，把完全正常的 git 检出误判为
`not-a-git-checkout`（「无法读取当前提交，D:\... 不是有效的 git 检出」）并触发回滚与重建。
正确写法：先由变量完整接收原生命令输出（`$headOutput = (& git rev-parse HEAD 2>&1)`），让进程正常退出并设置
真实的 `$LASTEXITCODE`，随后再用 `Select-Object -First 1` 提取首行。契约锁定：`tests/test_app_update_contract.test.js`。

**绝不跑裸 `cargo build --release`**：`custom-protocol` feature 只有 tauri CLI 会带上，
plain cargo 会**静默产出无前端的空壳 exe**（且照常打印 "Built application at..."，不报错）。
产物尺寸下限基准为 `10MB`（当前约 15.6MB），决定性判据为前端资源内嵌命中而非死记数字。

**构建加速与增量优化（借鉴 Hermes 输入感知机制）**：
Release 配置采用 `lto = "thin"` + `codegen-units = 16` + `incremental = true`，摆脱单核 Fat LTO 链接数分钟的泥潭，实现多核并行代码生成与增量对象缓存；
更新脚本 `windows.ps1` 采用输入感知判断：若本次提交未改动前端源码（`src/`、`index.html`、`vite.config.js`、`tsconfig.json`、`svelte.config.js` 等），自动复用既有 `dist/` 产物跳过 `npm run build`，使只改动反代内核/文档时的更新重编耗时大幅下降。

**验证产物真伪的方法**（构建日志说成功不算数）：

```python
d = open("src-tauri/target/release/workbuddy2api.exe","rb").read()
len(d)                                                        # 尺寸应大于下限基准（> 10MB，当前约 15.6MB）
d.count(b"index-XXXXXX.js")                                   # 从 dist/assets 取实际文件名，命中=前端已内嵌
d.count(b"hermes_proxy_base_url")                             # Rust 侧 ASCII 标记物
```

⚠️ 前端中文文案在 bundle 里被 **brotli 压缩**，在 exe 内搜不到不等于没进包——
要验前端文案，请读 `dist/assets/*.js`。Rust 侧字符串（如字段名）不压缩，可直接搜。
另：**不能用资源 hash 判新鲜度**——`vite.config.js` 把 git hash 注入
fingerprint，每次构建都会漂移。

判断跑的是不是新版本：

```powershell
Get-CimInstance Win32_Process -Filter "Name='workbuddy2api.exe'" |
  Select-Object ProcessId, CreationDate   # CreationDate 晚于 exe mtime = 正在跑新版本
```

**界面上的版本标识即当前产物的构建提交**（形如 `v0.6.1 b4a952b`，由 `build.rs` 烘焙进
二进制 + `vite.config.js` 注入前端）。**不要**用工作树 `git rev-parse HEAD` 判断「跑的是哪个
版本」——源码留在检出目录、工作树会被 pull 推进，与运行中的产物无关（详见第 4 节更新检测）。

## 3. 会让当前聊天断掉的操作（重要）

⚠️ **更新途中被硬断电 / 强杀后，工作树会领先于运行产物，下一次更新会「跳过」你本来要拿到的修复**（2026-09-20 实测）：
断电时脚本刚跑完 `git merge --ff-only`（工作树已到新 commit），但 `cargo tauri build` 没跑完。
用户随后手动 `npm run build && cargo tauri build` 重建，得到的 exe 就烘焙在那个**已合并的** commit 上。
此时再点更新 → 脚本报「工作树（X）已比运行中的产物（Y）新，需要重建」+「远端 main 无新提交」→
只重建、**不 fetch/merge** → 用户以为更新成功了，实际拿不到后来的修复。
**判据**：`update-check.json` 的 `current_sha`（= exe 烘焙值）落后于 `git rev-parse main`
时，点更新不会拉新代码。要验证更新链路，必须先让**远端与工作树**产生真实差距（推一个新提交）。

本机 Hermes 的对话模型就走这条反代链路。**以下操作会切断 8787、中断进行中的会话**：

- 退出 / 重启 GUI（内核是它的子进程）
- 杀 `workbuddy2api-core.exe`（Safe Rust 反代边车内核）
- 重建 exe（要先退 GUI）

进程链长这样，别误杀：

```
workbuddy2api.exe (GUI)
  └─ workbuddy2api-core.exe --desensitize --usage-log ...   ← 8787 监听
```

判断链路是否活着：`curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:8787/health`
返回 200 即正常（免鉴权；配了 `api_key` 时无认证请求 `/v1/models` 会回 401）。

## 4. 各文件的硬约束

- **反代内核源码（`crates/wb2a-types` / `wb2a-atrest` / `wb2a-protocol` / `wb2a-kernel` / `wb2a-sidecar`）**：
  用脚本批量改写仓库文件时留意 `core.autocrlf=true`，防止写回换行符被二次转义成字面量空行。
- **`/api/rate_limit` 的 `state` 三态**：`limited`=冷却中 / `expired`=曾限过已恢复 /
  `ok`=从未被限（无条目）。**改这个枚举时必须同步排查消费端**——Hermes 的 token-stats
  插件（`plugin_api.py` + `desktop-plugins/token-stats/plugin.js`）直接读它，漏改会显示
  「未知」。这是 a404e80 踩过的坑。
- **`RateLimitStore`（`crates/wb2a-kernel/src/rotator/`）状态条目只增不减**，`resetAt`/`message` 字段必须保留，
  前端 `src/views/AccountsView.svelte` 靠它渲染「冷却已于 X 结束」，删了会残缺成「冷却已于 结束」。
- **出站脱敏（`crates/wb2a-protocol/src/desensitize.rs`）**：改脱敏词表会直接影响风控命中率。已知触发点包括
  `x-anthropic-billing-header:`、`"You are Claude Code, Anthropic's official CLI"`、
  `"Main branch (you will usually use this for PRs):"`。改动后需实测模型可调用性，
  不能只看单测。
  当前词表 `SENSITIVE_TERMS` 共 49 条，分三类：安全术语、客户端 system prompt 指纹、竞争品牌词；
  `rewrite_known_fingerprints()` 精确改写必须先于零宽空格兜底执行。**在拿到新的真实 11128 样本之前不要动**。
  作用角色由调用方传入（生产三端点经 `upstream_prep.rs` 显式传 `&["system", "assistant"]`
  以对齐上游拦截面——后端实测只拦 system/assistant，不拦 user/tool）。
- **思考档位矩阵（`billing.rs` 的 `EFFORT_CATALOG`）**：上游 `/v2/enterprises/personal/models`
  对 `deepseek-v4.1-flash`、`deepseek-v4-pro` 等只下发扁平 `reasoning:{"effort":"high"}`，
  **不含** `supportedEfforts` / `canDisableThinking`；完整矩阵只在官方客户端另两路下发
  （`cloud_product_config_cache` 云端最新 21 模型 / 客户端基线 `product.json` 49 模型）。
  解析口径由 `resolve_reasoning_matrix()` 统一实现，四种来源标记：

  | 标记 | 触发条件 | 档位来源 |
  |---|---|---|
  | `upstream` | 上游下发非子集矩阵（含未知档位） | 上游原样保留 |
  | `merged` | 上游只下发覆盖表的**严格子集**（半截矩阵） | 按覆盖表补全 |
  | `catalog` | 上游完全没下发 | 覆盖表 |
  | `upstream` | 覆盖表也没有，退回扁平 `effort` | 单值 |

  改这张表必须同步 `tests/test_premarked_and_wiring.test.js` 的 `OFFICIAL_EFFORT_MATRIX`——
  保持控制台覆盖表与官方实测矩阵一致。**不要**把它改成强制覆盖上游（会压住上游
  日后新增的档位），也不要退化成「非空即上游」（半截矩阵会压回已确认能力）。
  Rust 侧配套单测在 `billing.rs::reasoning_matrix_tests`。
- **Hermes 接入检测（`agents.rs`，2026-09-16 重写，改动必读）**：
  判据**不是**「顶层 `model` 段指向本工具」，而是「Hermes 配置里**任意落点**出现指向本工具的反代地址」。
  扫描四个落点：顶层 `model` / `providers.<name>` / `model_aliases.<alias>` / `custom_providers[]`。
  曾因只读顶层 `model.provider` 名字去 `providers` 找同名键，而用户实际把反代登记在
  `providers.workbuddy2api`（`model.provider` 指向别的订阅）→ 明明在用却显示「未配置」。

  ⚠️ **`is_our_proxy_url(url, our_port)` 必须比对端口**：本机常有多个回环 `/v1` 服务
  （实测踩到 CPA 网关 `18080`），仅凭「回环 + 路径含 `/v1`」会把别人的服务认成自己。
  端口取自 `crate::load_app_config()`（可配置），**不得写死 8787**。
  若 `our_port` 为 `None`，严格直接判定非本工具（`return false`），**禁止**退化为
  宽泛的「回环 + /v1 即算」弱化 fallback。`agent_detect` 必须确保以
  `load_app_config().port` 为兜底解析出端口后以 `Some(port)` 传入。
  返回给前端的字段是 **`hermes_proxy_base_url`**（serde snake_case）——
  前端 `src/views/ModelsView.svelte` 读它时**不能**写成 camelCase，否则静默 `undefined`（本轮踩过）。
  契约锁定：`src-tauri/src/commands/agents.rs` 内置 Rust 单元测试。

- **应用更新（`commands/update.rs` + `scripts/app-update/windows.ps1`，2026-09-16 重写，改动必读）**：
  **源码检出**走「commit 比对 + 就地重建」；**NSIS 安装包**（无 `.git`）走「latest Release 比对 + 下载页手动覆盖安装」。
  两条路径严格分流，安装包分支绝不调用 `apply_app_update`，源码分支也不得改走 Release。

  **① 检测 = 被动 API 比对 commit，不做 `git fetch` 轮询**：
  多客户端反复 fetch 会拖垮仓库并触发 GitHub 429。正确口径是
  `GET /repos/{slug}/commits/{branch}` + `Accept: application/vnd.github.sha`
  取 40 字节远端 tip SHA，与本机**运行版本**比对；
  **仅当两者不同**才 `GET /compare/{head}...{tip}` 取 `ahead_by`（= 落后数）与 commit 列表。

  ⚠️ **无 `.git` 的 NSIS 安装包是独立分支**：`resolve_install_root()` 返回 None 时，
  查 `GET /repos/{slug}/releases/latest`，用 `tag_name` 与 `CARGO_PKG_VERSION` 做数值比较，
  返回 `supported=false` / `reason="release-install"` / `latest_version` / `release_url`；
  前端在更新弹窗给出「打开下载页」，并说明配置保存在 `%LOCALAPPDATA%\workbuddy2api`。
  绝不能再回退成「请重新 clone 仓库」——Release 是官方分发渠道，用户手上没有源码。
  该结果同样走 `update-check.json` 缓存（有更新 24h / 无更新 10min / 失败 1h），
  避免每次启动都打 GitHub API。

  ⚠️ **「本机版本」必须用烘焙进二进制的构建提交，绝不能读工作树 `.git/HEAD`**：
  本项目源码留在检出目录且更新靠就地重建，工作树会被 pull 推进到最新，而运行中的
  exe 仍是旧提交产物 —— 读工作树会把「运行的是旧版本」谎报成「已是最新」
  （真实踩到：exe 构建于 `88b0f7e`、工作树已到 `d1cb787`，界面显示「已是最新」，
  实际落后 3 个提交）。机制：`src-tauri/build.rs` 注入
  `cargo:rustc-env=WORKBUDDY2API_BUILD_SHA=<git rev-parse --short HEAD>`，
  并对 `.git/HEAD` 与当前分支引用发 `rerun-if-changed` 保证新提交后重编；
  无 git 环境构建时退化为 `"unknown"`（不 fail 构建）。
  `AppUpdateInfo.current_sha` = 烘焙 sha；**不得**再引入任何「读工作树 HEAD 做版本判定」
  的入口（`read_git_head` 及其单测已随此修复一并删除，留着只会被误用）。

  ⚠️ **本地未推送领先提交必须先判本地祖先，绝不能因 compare 404 误报更新（2026-12-07 修复）**：
  当运行产物构建于尚未推送到 GitHub 的本地领先提交（如 `acce115` → 远端 `7b08a3f`）时，
  GitHub `/compare/{current}...{target}` 会因远端不存在 `current_sha` 返回 404；若直接走
  `decide(..., None)` 会把本地领先误报成「发现新版本 · 本次更新包含若干改进与修复」。
  `evaluate_source_update` 必须在调用 `fetch_compare` 前先通过本地 `.git`
  `is_commit_ancestor(root, target_sha, current_sha)`（`git merge-base --is-ancestor`，纯本地查询、零网络、
  不做 `git fetch`）确认 `target_sha` 是否已包含在 `current_sha` 历史中：命中即直接判为
  「当前构建本地领先远端，无需更新」（`update_available = false`），且 `cache_entry_still_valid`
  同步拦截 `target_sha` 已是当前祖先的陈旧缓存。
  ⚠️ **`ahead_by == 0` 但 tip 不同 ⇒ 本地领先，必须判「无更新」**——报成「有更新」会诱导
  用户用远端覆盖掉自己的提交，这是本模块最危险的误报。仅当 `target_sha` 确实不在本地历史中
  且 `compare` 失败（限流/分叉本地提交 404）时，才保持 `behind = None` + `update_available = true`
  （「有更新、数量未知」），**绝不编造数字**。
  结果缓存 TTL：**有更新 24h / 无更新 10min / 失败 1h**，以「本地 HEAD + 分支」为键——
  更新或切分支后立即失效。⚠️ **键里没有远端 tip，「无更新」必须短缓存**：远端推了新提交
  而本机 exe 未变时键照旧命中，长缓存会把远端新提交挡在门外，弹窗复读启动时的
  「已是最新」且不发请求（真实踩到：exe=3d094fc、远端已到 514fad9，点「检查更新」
  毫无反应）。双保险：前端入口点击必须传 `force: true` 实时实查（`update.svelte.ts`
  的 `openModal()`；启动静默检查保持走缓存以省 API）。契约锁定：
  `tests/test_app_update_contract.test.js` 的祖先判定、缓存 TTL 与 force 断言。

  ⚠️ **健康检查端口不得写死 8787**（与 Hermes 检测同一条铁律）：端口可配置，用户配成 9000 时
  新版会正常监听 9000，而写死 8787 的探活必然失败 → 90s 后误判 `startup-unhealthy`
  → **把正常的新版回滚掉**。链路：`load_app_config().port` → `-Port` 参数 → 脚本
  `$PROXY_HEALTH_URL = "http://127.0.0.1:$Port/health"`。脚本的 `Port` 必须是
  **必填参数**（缺失即报错，不得静默退回默认值）；契约测试会扫描脚本可执行代码
  （剥离 `#` 与 `<# #>` 注释后）断言其中不含 8787 字面量。

  ⚠️ **探活必须打 `/health`（免鉴权），绝不能打 `/v1/models`**：`/v1/models` 走
  `check_auth`，配了密钥后任何无认证请求一律 401 → 探活恒失败 → 90s 后误判
  `startup-unhealthy` → **把正常的新版回滚掉**（与端口写死同类，属鉴权维度）。
  二次伤害：`Wait-PortReleased` 也复用该 URL，401 会让它在 0.1s 内误判「端口已释放」，
  使「旧内核残留」的时序判据同时失效。`/health` 在内核里明确免鉴权且只返回
  `status`/`authenticated` 两个布尔，是唯一合适的探活端点。
  ⚠️ 探活**只证明进程能服务 HTTP**，不证明上游可用 —— 这是刻意的：上游/网络故障
  不该触发回滚。契约锁定：`tests/test_app_update_contract.test.js` 两条断言。

  **② 应用 = 交接式 + 启动确认**：`apply_app_update` 经 `cmd /d /s /c start "" /min <powershell> -File ...` 分离拉起
  （**不是**直接 spawn powershell + creation_flags，见第 2 节三重 flag 陷阱）
  `scripts/app-update/windows.ps1` → GUI 自己 `exit(0)` → **脚本自身的「最小化控制台」显示进度**
  （对齐 Hermes `updater-process.ts:158` 的 `cmd start /min`；`Write-Log` 同时写文件 + `Write-Host` 回显）
  → 脚本等 GUI 消失后
  `git stash`（若有改动）→ `git fetch` + `git merge --ff-only` → `npm run build`
  → **`cargo tauri build --no-bundle`** → 校验产物（尺寸 > 空壳基准 + `index-*.js` 已内嵌）
  → 拉起新 exe → **等待启动确认**（进程存活 + `<Port>/health` 探活，90s 超时）
  → 确认失败则 `git reset --hard` 回滚 + 重建 + 拉起旧版。
  ⚠️ 启动确认不可省（借鉴 EasyCLIProxyAPI 的 ack 等待）：只 `Start-Process` 就宣布成功，
  会在新版「启动即崩」时把用户反复拉回同一个坏版本，且脚本已退出无从回滚。
  仅验进程存活也不够——GUI 活着但内核没起来时服务仍不可用，故必须探反代端口。
  ⚠️ **必须「端口先释放再出现」**（`Wait-PortReleased`，30s 宽容期）：`workbuddy2api-core`
  **没有父进程退出检测**（GUI 退出后可能作为孤儿继续存活并占着端口），若只判
  「最终可用」，会出现「新版 GUI 启动即崩 → 旧内核仍响应 2xx → 误判成功」，
  把崩溃版本当成功留在盘上。先等端口消失可证明旧内核确实退了，此后 2xx 必来自新进程。
  ⚠️ **孤儿内核与「停止」按钮（含链式孤儿防护）**：`workbuddy2api-core`
  无父进程退出检测，GUI 退出/被更新脚本终止后可能变孤儿继续占 8787。新 GUI 启动时
  健康检查探到 200 → 状态卡显示「运行中」，但「停止」按钮走 `proxy_stop` 只杀本 GUI
  `ProxyHandle` 里的 child（handle 为空）→ 返回 not-running 而端口仍被占 → 3s 轮询
  又探到 200 → 状态跳回「运行中」，用户永远关不掉。
  ⚠️ **链式孤儿爬链识别**：若孤儿存在多层嵌套父子关系（历史曾见 GUI 9284(死)→9180(内核链顶孤儿)→4344(子进程)），从监听者直接杀会被父进程保护拦截。
  `climb_to_orphan_root` 沿祖先链向上爬（≤8 步防环）：仅当父进程同属反代内核（`is_proxy_kernel_cmdline` 命中 `workbuddy2api-core`）才继续爬；若父不是内核（= 活 GUI），返回 None；若父已 `NotFound`，当前节点即为孤儿根，由 `taskkill /T` 一并终止子树。
  ⚠️ **爬链查询 Fail-Closed 铁律**：
  `process_info` 必须通过 `ProcessLookup` 明确区分 `Alive` / `NotFound` / `QueryFailed`
  三种语义，**绝不能把任何 Err 模糊当成「进程死亡」**——那会让端口监听者在系统进程表查询偶发异常时直接绕过 `is_proxy_kernel_cmdline`（`workbuddy2api-core`）身份匹配而被 `taskkill /F /T` 误杀！
  起始端口监听者必须严格匹配内核身份；监听者或祖先查询若抛出系统错误（`QueryFailed`），
  必须**一律 Fail-Closed 返回 Err 中止清理，严禁 kill**。
  另 `find_listener_pid` 依靠 `Get-NetTCPConnection ... -ErrorAction SilentlyContinue`，查询异常时
  安全退化为 `None`（无监听者）直接返回放弃清理，同样天然满足 Fail-Safe（放弃清理优于误杀）。
  契约单测：`proxy/orphan_tests.rs::orphan_climb_tests`。
  端口超时未释放时**必须中止更新**（`Throw-Failure 'port-not-released'`，外部评审 P1 采纳，
  推翻早先的 WARN 宽容策略）：端口被占时 `workbuddy2api-core` `TcpListener::bind` 失败并
  `std::process::exit(1)`——新版内核**必然起不来**，
  此后端口上的任何 2xx 都来自残留旧内核，健康确认只会产生假成功。原则：
  **「把坏版本宣布成功」比「更新失败并回滚」危险得多**。hint 提示用户重启电脑。
  ⚠️ 拉起失败（`Start-WorkBuddy` 返回 null）时健康检查必须**立即失败**——绝不能跳过
  进程检查继续探活（那只会探到残留旧内核的 2xx）。
  ⚠️ 启动确认失败进入回滚前，必须先按**本次 `Start-WorkBuddy` 返回的 PID** 终止新版 GUI
  并确认退出——它活着就持有 exe 文件锁，回滚的 `cargo build` 会撞占用。禁止按进程名
  全杀（会误杀用户手动另开的实例）。
  ⚠️ **回滚命令退出码必须严格检查，严禁吞码与无脑拉起（外部评审 P1 采纳）**：
  `Invoke-Logged` 只 `return $code` 不抛异常，外部使用 `| Out-Null` 会让 `try/catch`
  彻底失效，导致 `git reset` 或 `cargo build` 失败却谎报「已回滚」。
  必须检查每个命令的退出码；`$rolledBack` 必须满足「源码 reset 成功 + 旧版产物重建成功」。
  回滚未完全成功时，严禁无脑拉起损坏或半截的 exe（避免将用户反复推入崩溃循环）。
  契约锁定：`tests/test_app_update_contract.test.js`。
  ⚠️ **stash 恢复必须晚于所有回滚点与重建完成（实测复现的数据丢失、构建破坏与指纹污染路径，改动必读）**：
  旧写法在第 6 步（产物校验后）提前 pop，启动失败 reset 会直接抹掉改动（数据静默丢失）；
  而在回滚路径中，**stash pop 必须晚于旧版 npm/cargo 重建完成**：
  ① **防拖垮构建**：未提交改动可能是实验性/写一半的代码，构建前 pop 会导致原本干净的旧版也构建失败；
  ② **防版本指纹撒谎**：`build.rs` 注入的 `WORKBUDDY2API_BUILD_SHA` 取自 HEAD（previousSha），
  若构建前混入 stash 改动，编译产物即为「previousSha + 本地未提交代码」，破坏版本指纹真实性。
  正确时序：
  **成功路径** pop 放在启动确认通过之后（唯一不会再回滚的点）；
  **「无更新」早退路径** pop 在 `needsRebuild` 分支内（该路径不回滚）；
  **回滚路径** 必须先完成 `git reset --hard` + `npm run build` + `cargo tauri build`，确认旧版产物成功重建（`$rollbackRebuildOk`）后，才执行 `git stash pop`。
  若 reset 或重建失败，**绝不得触碰 stash**，改动安全保留在 stash 堆栈中，避免二次污染破损现场。
  契约锁定：`tests/test_app_update_contract.test.js`（断言回滚中的 stash pop 必须在 Rust 重建之后，且严禁在 reset 与 rebuild 之间出现 pop）。
  ⚠️ **「是否需要重建」的基准是「工作树 vs 运行中的产物」，不是「工作树 vs 远端」**：
  用户可能已手动 pull 过、或上次更新中断，此时工作树已领先而远端无新提交；
  只看远端会得出「无需重建」→ 点了更新却什么都没发生。脚本为此接收
  `-CurrentBuildSha`（Rust 传烘焙 sha）；拿不到构建 sha 时**保守重建**（慢但正确）。
  ⚠️ 脚本内**必须**走 Tauri CLI 重建（裸 cargo 会产出空壳），且由 `Resolve-TauriRunner` 动态探测 `cargo tauri`（若安装了 cargo-tauri）或降级回退到项目本地 `@tauri-apps/cli`（经由 `npx tauri`）双通道支持，防止环境未单独安装 cargo-tauri 时更新重建与回滚直接报 `error: no such command: tauri`。
  `--ff-only` 不可改成 merge/`reset --hard origin`（会覆盖或丢失用户提交）。

  **③ 阶段进度与失败分级**：脚本每步 `Write-State` 写
  `%LOCALAPPDATA%/workbuddy2api/update/app-update-state.json`（原子替换），
  GUI 轮询 `app_update_state` 显示步骤条（准备/获取/快进/依赖/前端/编译/校验/启动），
  用户不会看到黑屏等几分钟。失败带 `failureKind`，前端映射成可行动的一句话。
  ⚠️ **状态文件必须用无 BOM UTF-8 写入**（脚本用 `[System.IO.File]::WriteAllText` +
  `UTF8Encoding($false)`）：Windows PowerShell 5.1 的 `Set-Content -Encoding UTF8` 会写 BOM，
  而 serde_json 遇 BOM 直接失败 → 因容错降级为 None 而**整条进度显示静默失效**。
  Rust 侧另做了 `trim_start_matches('\u{feff}')` 防御兜底（双保险，有单测锁定）。

  **④ 契约**：前端字段名走 **snake_case**（`update_available` / `current_sha` / `target_sha` /
  `behind` / `dirty` / `commits` / `failure_kind` / `latest_version` / `release_url`），写驼峰会静默 `undefined`；
  远端 commit 标题**必须**用 `textContent` 渲染（不可信输入，防注入）；
  阶段名在「脚本 / 前端 UPDATE_PHASES / UpdateModal.svelte 步骤条」三处必须一致，
  失败分类在「脚本 kind / Rust 字段 / 前端 FAILURE_HINTS」三处必须一致
  （`tests/test_app_update_contract.test.js` 会逐项对拍，漏一处即红）。

  ⚠️ **`dirty` 判定必须问真实 git，绝不能用 mtime 启发式**（2026-09-20 用户实测
  `update-check.json` 报 `dirty:true` 而 `git status` 为空）：旧实现拿 `.git/index`
  的 mtime 与 `.git/HEAD` 比大小，但 **commit 只写 index，HEAD 文件仅作符号引用
  （`ref: refs/heads/main`），只在 checkout / 切分支时才重写** ⇒ 每次提交后
  `index > HEAD` 恒成立，**干净树被永久误报为「有未提交改动」**，与「宁可漏报也不
  误报」的原意完全相反（用户在更新弹窗看到虚假的恐吓文案）。
  现改为跑 `git status --porcelain`（本机 17ms）：有输出（含 `??` 未跟踪文件——
  脚本用 `git stash push -u`，未跟踪文件同样会进 stash）= 脏；空 = 干净；
  执行失败 = 报「不脏」（漏报优先）。必须 `env_remove` 掉
  `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`——命令行 git 会继承它们并去查
  **别的仓库**（还会「成功」返回空结果），属于静默错答案。契约锁定：
  `update.rs::working_tree_dirty_is_false_after_clean_commit` +
  `working_tree_dirty_detects_unstaged_and_staged_changes`（双向：误报与漏报各一条）。

  ⚠️ **契约测试的断言范围必须绑在「被约束的那个 spawn 点」，不是整个文件**：
  `test_app_update_contract` 里「不得使用 CREATE_NO_WINDOW」一条原本扫全文，
  而 `working_tree_dirty` 跑 git 子进程时用 CREATE_NO_WINDOW 抑制黑框闪窗是
  **正当**的 —— 扫全文会把合法用法判成回归。已收窄到 `apply_app_update` 函数体
  （按 `pub fn apply_app_update` 定位、取到下一个顶格 `}`），并加了一条反向自检
  （切片里必须含 `cmd.exe` 与 `/min`，否则说明边界定位失效、后续断言等于没验证）。
  ⚠️ 切片时注意 `stripRustComments` **刻意保留行尾的 `\r`**（保证 LF/CRLF 结果一致），
  拆行要用正则 `\r?\n`（或先归一化行尾）并 `trimEnd()`，否则顶格 `}` 永远匹配不上。

  ⚠️ **启动确认的判据必须按「用户是否开着自动启动内核」分流（2026-09-20 用户实测，
  差点回滚掉一次成功的更新）**：`Wait-WorkBuddyHealthy` 原本要求「进程存活 **且**
  端口能探活」。但 `auto_start_proxy=false` 的用户，新 GUI 起来后**不会**自动拉起
  内核，端口自然不监听 ⇒ 必然 90s 超时 ⇒ 判 `startup-unhealthy` ⇒ **把刚构建好的
  新版回滚掉**（本次是用户手动从托盘启动内核才碰巧躲过）。
  正解：Rust 侧从配置真源读 `load_app_config().auto_start_proxy` 传给脚本
  `-AutoStartProxy`；未开启时只验进程存活（观察期 3 秒防「启动即崩」被放行，
  端口探到算加分）。
  ⚠️ **传参必须声明成 `[string]$AutoStartProxy`，不能是 `[bool]`**：实测
  （PS 5.1 与 pwsh 7 均同）`-File script.ps1 -Flag true` 在 `[bool]` 参数上一律绑定
  失败（「无法将 System.String 转换为 System.Boolean」）并直接退出。脚本内自行
  `($AutoStartProxy -eq 'true')` 转布尔。**任何经 `-File` 传递的布尔值都要走字符串。**

  ⚠️ **接续「进行中的更新」前必须核实更新进程仍存活（2026-09-20 用户实测，弹窗关不掉）**：
  脚本被用户关窗杀死后，`state.json` 永久停在 `restarting`（再没机会写终态）。
  前端原先只查 `phase` 是否属于「进行中」，于是**每次启动都弹出关不掉的「正在更新」
  弹窗** —— 应用本身可用但启动即被劫持，用户连重启软件都摆脱不了。
  正解：新增 `app_update_resume` 命令，判据收紧为「phase 在进行中 **且**
  `state.updater_pid` 的进程仍活着」，且命令行须含 `windows.ps1` 与 `app-update`
  （**PID 会被系统复用**，只看 PID 存在会把无关进程当成更新进程 ⇒ 永远接续死掉的
  更新）。进程已死则把残留收尾成 `failed` + `updater-gone`（不写 `done`：无从确认
  更新是否真的完成，谎报 done 会让用户以为成功而不再检查）。
  ⚠️ `phase_is_in_progress` 与 `phase_is_handoff_ready_or_later` 是**两个不同判据**
  （前者问「还有没有活干」、后者问「握手是否过点」），**不要合并**；前者绝不含
  `done`/`failed`/`rolled-back` 终态。

- **`model_list_mode` 开关的作用域（别把它当成万能的）**：
  本开关**只改变内核向客户端暴露的清单**（`/v1/models`），**管不到客户端自己写死的模型表**。
  典型困惑：用户选了「仅展示可用模型」，但 Hermes 模型选择器里仍有需授权模型——
  原因是 Hermes 的自定义端点勾了 `discover_models: false`，它改用自己 `config.yaml` 里
  写死的 `models:` 列表（42 项含 7 个 GPT），从不请求本清单。内核侧过滤实际是生效的
  （实测 `/v1/models` 返回 36 项、gpt 系列 0 项）。
  → 客户端须打开「Discover models」改为实时探测，改后需重启客户端。
  设置页已在该开关下方加动态说明（`MODEL_LIST_MODE_NOTES` + `renderModelListModeNote`），
  文案**刻意不写**「选此项即可让客户端隐藏模型」这类误导性承诺。
  契约锁定：`tests/stores/settings.test.ts` 与 `tests/views/SettingsView.svelte.test.ts`。

- **「默认」档语义 = 透传，不是本地默认值**：控制台思考强度选「默认」时
  `model_settings.json` 里不写 `reasoning_effort` 键，内核（`upstream_prep::apply_custom_model_settings`）因而不改写
  请求体，客户端（如 Hermes `agent.reasoning_effort=ultra`）下发什么就发什么。
  用户明确要求思考强度只由 Hermes 侧控制，**禁止**在反代加档位值白名单/翻译层，
  也禁止把「默认」渲染成某个具体档位（如 `默认 (high)`）。
- **`AppConfig` 整对象覆盖写盘（两条铁律，改设置相关代码前必读）**：
  Rust 的 `save_app_settings` 收到的是**完整 AppConfig 对象**，缺失字段被
  `#[serde(default)]` 填默认值后**整体覆盖写盘**。由此产生两个已踩过的坑：

  1. **前端 payload 必须带全字段**：`src/lib/stores/settings.svelte.ts` 的 `persist()`
     若漏掉某个字段，用户在任何页面操作保存都会把那个字段抹回默认值
     （实际发生过：`rotate_mode/rotate_count` 被静默抹回 `off`）。
     新增 AppConfig 字段时，**必须同步三处**：`lib.rs` 结构体、`settings.svelte.ts` 的
     payload / `DEFAULT_CONFIG`，以及 `AccountsView.svelte` / `SettingsView.svelte` 的触发保存入口。
     `tests/test_settings_payload_contract.test.js` 会从 Rust 结构体反射提取字段全集
     做断言，漏了会红。
  2. **禁止在 `change` 事件里调用「读盘 + 回写控件」的函数**：`AccountsView.svelte`
     使用 `draftRotateMode` / `draftRotateCount` 本地草稿状态，只由点击保存驱动 `settings.persist(patch)`，
     避免在未提交前因外部刷新覆盖用户选择。
     **改动交互控件时，先确认回调是纯渲染还是带副作用。**
  3. **persist 采用 dirty merge + 单写串行队列 (`saveChain`)**：`settings.svelte.ts`
     中 `persist(patch)` 显式声明本次修改字段，在读盘 (`get_app_settings`) 成功后再在末尾
     `...patch` 合并覆盖（读盘失败立即中止并返回 `false`，绝不把陈旧内存 `cache` 写回磁盘）。
     锁定契约：`tests/stores/settings.test.ts` 与 `tests/views/SettingsView.svelte.test.ts`。
- **模型可用性感知（`model_availability.json` 三真源，改一处漏两处会静默不一致）**：
  「需授权」预标记有**三个同步维护的真源**：① `crates/wb2a-types/src/models.rs` 的 `GPT_FALLBACK_MAP` /
  `GPT_PREMARKED`（运行时降级判定 + 预标记）、② `src-tauri/src/commands/billing.rs` 的 `GPT_PREMARKED`（控制台模型表）、
  ③ `scripts/check-premarked-sync.mjs` 跨源对拍校验器（CI 独立步骤 +
  `tests/test_premarked_and_wiring.test.js` 断言，两侧键集漂移或定义锚点
  丢失都会红）。⚠️ ③ 必须保持**独立提取两侧源码**。
  新增/删除需授权模型时三处一起改。
  运行时学习证据（`runtime-11102` / `runtime-200`）写在
  `%LOCALAPPDATA%/workbuddy2api/model_availability.json`（per-uid 结构
  `accounts.<uid>.<model>`），由边车内核在 11102 降级点与成功完成点写入；
  Rust 控制台与 `/v1/models` 聚合时热读它。`model_list_mode`（all/available）热读
  `settings.json`，CLI `--model-list-mode` 仅启动兜底。
- **SSE 注释行是有意为之（规范做法，别「修」掉）**：边车内核在聚合等待期每 5s
  下发 `: ping`、降级发生时首包前下发 `: fallback: ...`，Anthropic / Responses 流式适配器同样
  透传注释行。这是 SSE 规范允许的注释帧（客户端应忽略），用于防中间代理 60s
  静默超时 + 向客户端暴露降级可观测性。极少数非标准解析器可能把它当数据处理，
  已裁定保留（2026-09-12）：遇到「流里多出冒号开头行」的报告先核对客户端解析器
  是否符合 SSE 规范，不要反向去掉注释行。
- **Anthropic Messages 兼容层 (`POST /v1/messages`)**：
  采用解耦模块设计（`crates/wb2a-protocol/src/anthropic/{req.rs, resp.rs, stream.rs, hints.rs}`）。支持 Claude Code CLI、Cline、Roo Code 等工具原生直连。错误返回标准 Anthropic `{"type": "error", "error": {...}}` 格式。
  ⚠️ **结构化输出必须映射，不能丢**：`translate_anthropic_request` 是白名单构造，`output_config.format` 需经 `response_format_from_output_config()` 翻成 OpenAI 形状 `{"type":"json_schema","json_schema":{"name":"response","strict":true,"schema":…}}`；非 `json_schema` / 空 schema / 畸形结构一律忽略（凭空造 `response_format` 会把自由输出强约束成 JSON）。转发层 `PASSTHROUGH_BODY_KEYS`（`crates/wb2a-types/src/models.rs`）已含 `response_format`，漏登记会二次丢弃。

- **请求健壮性四条（2026-09-18 确立，改三端点入口/错误路径前必读）**：

  ① **模型名必须经 `wb2a_types::models::normalize_model_name()` 归一化**：客户端「测试连接」常发 `model: ""`
  （自定义提供商模型列表为空时），空串照原样透传上游会拿到 400 `11102 model [] service info not found`。
  `""`/`null`/纯空白一律 → `auto`（对齐「缺省即 auto」既有语义），非空字符串原样保留不 trim。

  ② **非流式 4xx 严禁无条件重试**：只有 failover **真正切号成功**（`record_failure_and_failover`
  返回 Some 新账号）才允许重试。确定性 400 / 11102 不限流且无切换目标时必须直接返回错误响应，
  防止白烧额度与抬高风控关联度。

  ③ **非流式错误体必须按协议出形状**：用 `openai_error_body()` / `anthropic_error_body()`（`crates/wb2a-protocol/src/chat_errors.rs`）
  返回 `{"error": {...}}` 与 `{"type":"error","error":{...}}`，禁止外层包 `{detail: ...}`。中文 `displayMsg.zh`
  优先展示，原始英文 `msg` 保留在 `upstream_message` 字段可追溯。

  ④ **限流判定禁止裸子串匹配**：统一走 `classifier::is_rate_limit_signal()`（JSON 报文有顶层非零 code 只认已知限流/额度码；
  无 code 只看语义短语；仅非 JSON 文本才回退整串扫），防止 `requestId` 等十六进制串中的 `429`/`6004` 子串误触假冷却。
  `RateLimitStore::record_rate_limit` 与 `AccountRotator::record_failure_and_failover` 共用 `classifier` 判据。
  黑盒/集成契约：`crates/wb2a-sidecar/tests/cli_contracts.rs`、`crates/wb2a-kernel/tests/http_routes.rs`、`wb2a-kernel::classifier::tests`。

- **模型页 UI 两条契约（2026-09-18）**：模型 id 必须渲染为原生 `<button class="model-id-copy"
  data-copy-model="<id>">`（点即复制调用名，走 `copyToClipboard` 且失败时报错）——原先只能看不能取，
  手抄模型名配进客户端即 11102；模型页标题下**不得**再加功能宣传式副标题（信息在表格列头已体现）。
  契约锁定：`tests/views/ModelsView.svelte.test.ts`。
- **OpenAI Responses 兼容层 (`POST /v1/responses`) 与 Codex 投影压缩**：
  采用解耦模块设计（`crates/wb2a-protocol/src/responses/{req.rs, resp.rs, stream.rs, projection.rs}`）。支持 Codex CLI（`wire_api="responses"`）、OpenCode 等长上下文 Agent 原生直连；自动过滤 harness 模板与冗余 schema description，大幅削减 token 消耗。
  ⚠️ **Chat 形状回放必须字段保真**：客户端会把历史以 `{"role":"assistant","content":…,"tool_calls":[…],"reasoning_content":…}` 与 `{"role":"tool","tool_call_id":…,"name":…}` 塞回 `input`。转换器必须保留内联 `tool_calls`（去重追加）与 `reasoning_content`（同一段不重复拼接），tool 项必须回填 `tool_call_id`/`name` 且缺失时不得凭空造 id；否则调用与结果成孤儿对被出站清理一起删掉，模型会「忘记刚调用过工具」并反复重试。
- **DeepSeek 思维链注入与历史一致性回填 (`crates/wb2a-protocol/src/thinking.rs`)**：
  `inject_thinking` 与 `backfill_reasoning_content` 对 `deepseek*` 模型自动注入 `thinking: {"type": "enabled"}` 与 effort 档位（默认 high）；多轮对话检测到任一 assistant 含有 reasoning 时，自动为缺少该字段的 assistant 补齐 `reasoning_content: ""`，根除上游 `11133 model_param_invalid` 错误。
- **按积分到期日分层选号（先烧快过期额度，原借鉴 `momo0410/workbuddy-switch-gateway`，原仓已 404，现延续 `moshouhot/workbuddy-switch-gateway`，见 `THIRD_PARTY_NOTICES.md`）**：
  `AccountRotator::get_candidate_uids_tiered()`（`crates/wb2a-kernel/src/rotator/selector.rs`）从各账号 session/credit 提取有效到期日（兼容秒/毫秒、带 `Z`/显式偏移的 RFC3339 与无偏移本地时间串），按日粒度（YYYY-MM-DD）分层分组。最早到期日的账号集合拥有最高调度优先级，同档内平均轮换，未标记到期日账号作为保底垫底。确保快过期额度被确定性优先消耗，杜绝资产过期浪费。
- **并发削峰平滑器 (`crates/wb2a-kernel/src/pacer.rs::RequestPacer`)**：
  基于 `tokio::sync::Semaphore` 与单调时钟 `Instant` 调度槽，支持环境变量 `WORKBUDDY2API_MAX_CONCURRENCY`（默认 5，兼容旧名 `CODEBUDDY2OPENAI_MAX_CONCURRENCY`）与 `WORKBUDDY2API_MIN_INTERVAL_MS`（默认 50ms，兼容旧名）削平并发脉冲。通过 `PacerPermit` 的 `Drop` 实现自动持槽与归还，杜绝断连泄漏信号量。环境变量统一经 `wb2a_types::fs_util::env_compat_sidecar()` 读取：新名优先，旧名兜底，避免升级后行为静默变化。
- **后台主动令牌续期 (`crates/wb2a-kernel/src/auth/refresh.rs::BackgroundTokenRefresher`)**：
  由 `wb2a-sidecar` 在启动后自动拉起（每 120s 巡检，提前 300s 续期）、退出前显式 `stop().await`，配合 per-UID `Mutex` 单飞防护异步续期；同循环内的 `sessions/heartbeat` 低频会话保活为 opt-in 开关（`settings.json.session_heartbeat`，默认关闭，即时生效，失败仅退避 300s 且绝不写 `invalidReason`）。
- **413 请求体大小保护与官方 User-Agent 仿真（2026-09 横向对比采纳）**：
  - **413 防护**：`MAX_BODY_MB`（环境变量 `WORKBUDDY2API_MAX_BODY_MB`，默认 16MB），由 `middleware::request_body_limit_middleware`（`crates/wb2a-kernel/src/middleware.rs`）按体上限熔断，超限直接返回 413（按 OpenAI / Anthropic 端点形状输出），不转发上游、不触发切号、不罚账号。
  - **出站 User-Agent**：出站请求（计费、对话、模型）统一仿真官方客户端（国服 `CLI/2.185.0 CodeBuddy/2.185.0` / 国际版 `WorkBuddy/5.13.4 WorkBuddy AI/5.13.4 CLI/2.185.0`），规避非标 UA 导致的 10085 违规拦截，并使官网使用端归因正常。亦支持 `WORKBUDDY2API_USER_AGENT`（兼容旧名 `CODEBUDDY2OPENAI_USER_AGENT`）自定义。
  - **多模态远程图片转 Data-URI (`crates/wb2a-kernel/src/media.rs`)**：腾讯后端对 `image_url` 仅接受 `data:image/...;base64,...`，直接传 http 链接报错 400。网关 `inline_remote_images` 自动异步下载远程图片并内联为 base64 data URI（原借鉴 `neipor/codebuddy-cli2api`，原仓已 404，见 `THIRD_PARTY_NOTICES.md` §7.2）。**安全边界（P0，改动此逻辑必读）**：下载前经 `url_is_safe_for_fetch` / `resolve_public_connect_ip` 做 SSRF 校验——仅允许 http(s)，拒绝回环/私网/链路本地/云元数据地址与 CGNAT 共享地址段，域名解析后逐个 IP 校验；**重定向逐跳重新校验**（`Policy::none()` 手动跟踪，防「公网跳内网」）；**连接绑定已校验公网 IP**（`reqwest::dns::Resolve` 自定义解析器，保留原始域名 SNI 与 Host 头，根除 DNS rebinding 窗口）；单图默认 8MB 上限（`WORKBUDDY2API_MAX_IMAGE_MB`，设 0 则禁用远程下载），按 `Content-Length` 预判 + 流式累计双保险；响应必须为 `image/*`，否则拒绝内联；内置 BMP→PNG 转码（限 40MP 上限防膨胀）。
  - **11140 三形态分流（2026-11-07 扩展，改动必读；原借鉴 `icebears111/workbuddy2api`，连坐保护借鉴 `misakano7545/workbuddy2api-panel`）**：上游同一个错误码 `11140` 承载三种语义，由 `classifier::classify_11140` 按 **code + 文案双条件**分流，不能只看 code（旧实现只看 code，会把模型限流误判成内容审核）：
    - `content`（`request illegal` / 「内容未通过安全审核」/ 无文案）：用户 Prompt 命中上游安全策略，与账号配额和网络可用性无关。**严禁切号重试、严禁记入账号冷却池**，按 HTTP 400 返回。
    - `account_restricted`（「账号存在异常行为，已被限制使用」/ `unusual activity`）：判据在上游是**设备/出口级**，换号会把下一个号也送进去。**命中即停手、不换号**；写 30 分钟账号冷却（`kind="account_restricted"`），并喂 `RateLimitStore::note_account_restriction`。连坐暂停按 **realm（cn/global）分桶**，阈值 = `max(2, 本域健康号 // 10)`；首次暂停 **30s**，连续触发 2 倍退避至 **600s**，平静 30 分钟清零 streak；只有**所有**已知域都在暂停时才落下全池闸，`restriction_hold_middleware` 对三条对话入口才回 503 + `Retry-After` + `account_restricted_hold`（CN 扫荡不连坐 global）。同一 uid 重复命中不凑数。
      ⚠️ **账号级 1800s 冷却与单域/全池暂停采用独立常量与计时器，不得合并语义**（曾有固定「2 个号 → 全池停 30 分钟」在 340 号池造成连续停派、4,036 条请求 503）。
    - `model_rate`（`rate-limiting requests`）：同一 code 承载的模型级限流，可自愈，必须走限流分支而不是被当成确定性拒绝。
    - ⚠️ `request illegal` 仍归 `content`：这是本仓历史实测口径，**不要**按下游另一条抓包口径改写成账号受限。
    - 契约锁定：`wb2a-kernel::rotator::tests::restriction_11140_realm_isolation_and_backoff`、`wb2a-kernel::classifier::tests` 与 `crates/wb2a-kernel/tests/http_routes.rs`。
    - **非流式 (stream=false)**: 内容审核秒级返回 HTTP 400 JSON (`invalid_request_error`)；
    - **流式 (stream=true)**: 遵循 SSE 协议标准（由预提交状态机与 `StreamSink` 在首个 chunk 就绪后再提交 HTTP 200 `text/event-stream` 响应头，或下发协议级 error 事件并闭合流）。
    - **调度与用量**: 无论流式或非流式，usage 记录唯一归属 `HTTP 400 (11140 content rejected)`。
  - **借鉴项目看门巡检与故障降级守卫 (`tools/check-upstream.mjs` + `upstream-watch.yml`)**：巡检脚本区分「发现更新（`has_updates`）」与「查询失败（`has_query_failures`）」，仅在**全部查询成功且全部基线一致**（`has_updates == 'false' && has_query_failures == 'false'`）时才自动收口关闭 Issue。出现网络波动或 API 限额导致 `query_failed` 时，自动进入 `Watch degraded` 降级状态保留 Issue 并追加警告说明，根除「上游查询失败却被误当成无更新而误关 Issue」的假收口漏洞。**报告仅列出有新提交的活跃仓库**（不展示无新提交仓库与历史已吸收明细）；已吸收内容、已归档仓库及 404 仓库统一维护在 `THIRD_PARTY_NOTICES.md` 并移出活跃看门清单；**每次吸收上游新改动并推进基线时，必须同步更新 `THIRD_PARTY_NOTICES.md`**。
    ⚠️ **基线必须对齐「分支真实 HEAD」，不能用 `commits?path=.`**（2026-11-04 修复的每日误报根因）：旧实现查 `repos/{repo}/commits?path=.`，拿到的是「最近触及仓库根目录的提交」，比分支 HEAD 旧；基线一旦记成真实 HEAD 就永远对不上，于是每天报「有新提交」但 `compare` 里 `ahead_by=0`。正确口径是 `GET /repos/{repo}/commits/{branch}`（分支名写错/已删时回退默认分支 HEAD），`latest_commit` 与 `last_synced_sha` 同源比较；`branch` 字段必须填仓库真实默认分支（曾有仓库只有 `master`，填 `main` 导致两边永远比不到一起）。

  **Responses / Anthropic 协议层硬约束（2026-09-12 修复，改动相关代码前必读）**：

  - **Responses 投影（`crates/wb2a-protocol/src/responses/projection.rs`）默认关闭**：`optimize_context` 默认 `false`（safe/off），投影是**有损**的（`project_responses_chat_body` 按规则裁剪长文本与折叠历史）。需显式开启：`--optimize-context`、`WORKBUDDY2API_OPTIMIZE_CONTEXT=1`、或请求体 `optimize_context: true`、或请求头 `X-Optimize-Context: 1`。**function tool `description` 必须保留**（含 schema 内 `description`），它是模型判断「何时/如何调用」的语义信息，删除会导致工具调用能力退化。
  - **Responses `input_image` 必须走通**：`responses::req` 需把 `input_image`（item 级与 content 级，`image_url` 为字符串或对象两种形态）转成 Chat `image_url` 部件，再交给 `media::inline_remote_images` 内联。丢图会导致视觉模型静默收不到图。
  - **Responses SSE 必须带规范字段**：`sequence_number`（从 0 严格单调递增）、`response_id`、`item_id`。仅事件名正确 ≠ wire protocol 兼容，Codex CLI 等严格客户端依赖这些字段。
  - **`thinking` 必须在 `PASSTHROUGH_BODY_KEYS` 中**：否则客户端显式 `thinking:{"type":"disabled"}` 会在透传时被丢弃，`inject_thinking` 看不到关闭意图而反向注入 `enabled`，与 `reasoning_effort=disable` / `enable_thinking=false` 形成参数打架。`inject_thinking` 现对三种关闭信号（`thinking.type=disabled`、`reasoning_effort=disable`、`chat_template_kwargs.enable_thinking=false`）统一识别并保持关闭语义（移除 `reasoning_effort`、保留 `thinking.type=disabled`）。
  - **Anthropic thinking 块时序单向锁定与工具流防抖（`crates/wb2a-protocol/src/anthropic/stream.rs`）**：Anthropic 规范要求 `thinking` 块必须且只能位于消息最开头（index 0），一旦正文（`text`）或工具调用（`tool_use`）启动，`thinking_sealed` 永久置位，严禁关闭活跃内容块重新开启 `thinking`；上游（如 DeepSeek）在工具参数流中夹带的 reasoning 片段会被就地吸收，杜绝状态机 Ping-Pong 震荡与幽灵工具调用。同时维护 `known_tools` 缓存，实现工具元数据跨 chunk 安全继承。
  - **Anthropic 流式 finish_reason 终结态收敛与伪 Null 过滤（`anthropic/{stream.rs, resp.rs}`）**：通过 `is_terminal_finish_reason` 严格过滤中间分片空串及 `"null"`/`"none"`/`"undefined"`/`"in_progress"` 等伪终结态，防止文本块逐 Token 异常断裂；同时 `map_finish_reason` 在发生过工具调用时强收 `"tool_use"`，已知枚举精准对齐，未知有效终结枚举收敛至标准 `"end_turn"`。
  - **Anthropic 流式首片无 `name` 工具调用延迟开块与参数缓冲（`crates/wb2a-protocol/src/anthropic/stream.rs`，2026-12-22 吸收 `misakano7545` `9234433f`/`9c6a6526`）**：若首片 `tool_calls` 只有 `id`/`arguments` 而缺非空 `name`，先将 `arguments` 缓冲进 `ToolMeta::pending_args`，不得提前发 `content_block_start(name="")`（也不提前置 `had_tool_call` 或封死活跃块）；待非空 `name` 到达时再开块并一次性冲刷缓冲参数；始终未收到 `name` 的残缺调用不发 `tool_use` 块。
  - **工具 JSON Schema `pattern` RE2 兼容守卫（`crates/wb2a-protocol/src/schema.rs`，2026-12-22 吸收 `niyouqianma` `0607710e`）**：字符类内遇到转义序列（如 `[\a]`）后必须清零 `class_start`，避免后续 `]` 失效导致整段看门失明；除前后瞻/反向引用/原子及条件组外，同步剔除 `(?#)`/`(?x)`/`(?P=)`/`\G`/`\Z`/`\R`/`\h`/`\K`。

  **风控拦截机制（2026-09-10 实测，判断要不要扩脱敏范围时看这里）**：

  - 命中返回 **code 11128** `Illegal API invocation from an unapproved channel`，
    Hermes 侧表现为会话连续 3 次重试全挂后彻底不可用（不是 429/6004 限流，别误判）。
  - **整串匹配，不是分词**：`Main branch` 或 `(you will usually use this for PRs):`
    单独出现都不触发，必须完整串 `Main branch (you will usually use this for PRs)` 才拦。
    所以加词表要加**完整短语**，只加片段无效。
  - **只拦 `system` / `assistant` 角色；`user` / `tool` 角色带同样的串不拦**。
    后端防的是"客户端指纹"，只扫客户端会主动构造的角色。
    这与 `crates/wb2a-kernel/src/upstream_prep.rs` 调用 `desensitize_body(&body, &["system", "assistant"])` **精确吻合**——
    不要为了"更保险"去扩 `user`/`tool`，实测证明没必要，扩了只会污染真实对话。
  - **毒在历史里会永久复现**：触发串一旦进入某条 `assistant` 历史消息，
    后续每次请求都带着它 → 该会话永久 11128。修代码救不回已有会话，
    只能改 `state.db` 那条消息或放弃会话。
  - 脱敏分两层，**顺序不能反**：`rewrite_known_fingerprints()`（精确改写已知指纹）
    先跑，再走 `SENSITIVE_TERMS` 零宽空格兜底（`desensitize_text()`）。
    精确改写更稳；零宽空格只打断匹配，遇变体仍会漏。

  **实测复现方法**（改完别只看单测，跑一遍）：

  ```bash
  # 单条探针：把触发串放进 system/assistant，打 8787
  curl -s -X POST http://127.0.0.1:8787/v1/chat/completions \
    -H "Content-Type: application/json" -H "Authorization: Bearer dummy" \
    -d '{"model":"deepseek-v4.1-flash","messages":[
         {"role":"user","content":"hi"},
         {"role":"assistant","content":"Main branch (you will usually use this for PRs):"}],
         "stream":false,"max_tokens":10}'
  ```

  返回 11128 = 脱敏没生效；正常返回 = 生效。
  ⚠️ 探针必须**以 `user` 消息开头**，否则拿到的是 11151/11148（会话结构非法），
  不是风控结果，别误报成缺陷。

## 5. 外部依赖与合规红线

- **凭据来源**：优先读 `%LOCALAPPDATA%/workbuddy2api/accounts.json`（回退兼容 `%LOCALAPPDATA%/codebuddy2openai/accounts.json`，含 `active_uid` + `accounts` 字典），回退到 legacy `.info` 文件。
- **Turing Shield SDK**（`X-Device-Token`）：只扫描 `%LOCALAPPDATA%`/`%APPDATA%`/
  `%ProgramFiles%`/`%USERPROFILE%` 下的 WorkBuddy 安装目录，**各磁盘根目录默认不扫**
  （防伪造 SDK 导致本地代码执行）。用户可用 `WORKBUDDY_TURING_SDK_DIR` 显式指定。
- **借鉴源合规与看门联动**（完整台账、已吸收明细、已归档与 404 名录统一以 `THIRD_PARTY_NOTICES.md` 为唯一真源；`README.md` 不再提及任何外部项目）：
  - `xiaofan6ya/wb2api`（原 `xiaofan6ya/workbuddy2api` 已 404）、`DistPub/workbuddy2api` — MIT，可借鉴
  - `IceeAn/codebuddy2api` — MIT，**但仅覆盖其自 `bce86ded` 起独立重写的当前树**
  - `misakano7545/workbuddy2api-panel` — MIT，`linguo2625469`（已停更）后的活跃主下游；`zx-yk/workbuddy2api-panel`（GitHub 已转只读归档）与 `neipor/codebuddy-cli2api`（已 404）已移出活跃看门并登记于 `THIRD_PARTY_NOTICES.md` §7
  - ⚠️ **`xueyue33/codebuddy2api` 无 LICENSE = all rights reserved，禁止取用代码**。
    从 IceeAn 取代码须出自其当前树并署名；一律「借思路不搬文件」。
  - ⚠️ **每次吸收外部上游新改动并推进 `tools/upstream-sources.json` 基线时，必须同步更新 `THIRD_PARTY_NOTICES.md` 的对应来源、借鉴项、提交哈希与落点说明**；看门报告仅展示有新提交的活跃仓库，不展示无新提交仓库与已吸收明细。

## 6. 提交与 CI

- 提交信息用中文结构化前缀（`修复:` / `新增:` / `完善:` / `发布:` / `重构:` / `文档:`）。
- push 后**必须盯 CI 到绿**：`gh run list -R 3304711297/workbuddy2api --limit 3`。
  CI（Windows）覆盖 Build frontend / Typecheck (`svelte-check`) / 预编译 dev 边车 / `check-premarked-sync.mjs` / `npm test` / `cargo clippy` / `cargo test`。
- 推送若报 `Recv failure`，改走 Karing 代理（`127.0.0.1:3067`）；两种都试。
- **安装包发版与日常 CI 彻底分离**：`ci.yml` 只做检查、**不打包**（一次完整 `cargo tauri build`
  要 5~15 分钟 runner 时间，不该挂在每次 push 上）。`.github/workflows/release.yml` 单独负责发版：
  推 `v*` tag 或手动 `workflow_dispatch` 时跑 `npm run tauri build`，把 NSIS 安装包与 `SHA256SUMS.txt`
  发到 GitHub Release。
  - 发版前必须把 `src-tauri/tauri.conf.json` 的 `version` 改成与 tag 相同（`v0.6.1` ↔ `0.6.1`），
    否则工作流 fail-closed 直接拒绝，不会发出版本号说谎的安装包。
  - **边界**：GitHub Release 是**安装包分发渠道**（给没有 Rust/Node 工具链的用户）。
    源码检出仍走 commit SHA 比对 + 就地重建；无 `.git` 的安装包只查 latest Release
    并引导下载覆盖安装（`reason="release-install"`），**不启用 Tauri updater、不自动安装**。
    `update.rs` 源码分支仍不得请求 Release API；两条路径由 `check_app_update` 分流。
  - 契约锁定：`tests/test_release_workflow_contract.test.js`，其中一条是**反向断言**
    `ci.yml` 不得出现 `tauri build` / NSIS 产物路径 —— 想「顺手」把打包挪回 CI 会立刻变红。
  - **发版前必须验未压缩主 exe 非空壳**：`scripts/verify-build-artifact.mjs`
    在 `npm run tauri build` 之后、生成 `SHA256SUMS.txt` 之前运行，检查主 exe
    `>10MB`、`dist/assets/*.js` 文件名已内嵌、`build.rs` 烘焙的 HEAD SHA 存在，
    以及 `src-tauri/target/release/` 与安装包 payload Manifest（NSI）内确有 `workbuddy2api-core.exe` 与 `turing_helper.cjs`
    （v0.3.0 的缺陷正是「exe 正常、内核载荷不在」，构建日志全程无异常）。
    10MB 常量只许留在脚本里，不许内联进 YAML（既有反向断言会红）；日志纯 ASCII，
    Windows runner 的 cp1252 控制台打印中文会假失败。契约：
    `tests/test_verify_build_artifact.test.js` 与 `tests/test_release_workflow_contract.test.js`。

## 7. 核心能力与接口契约

- **多账号调度**：
  `AccountRotator`（`crates/wb2a-kernel/src/rotator/`）支持三模式 `off`（默认）/ `failover`（429/6004 自动切号重试）/
  `roundrobin`（按请求数轮询）；账号级冷却存储在 `RateLimitStore`（按 `(uid, model)` 索引）；
  切号原子写 `active_uid`，外部凭 `(mtime, size)` 签名缓存感知无需重启；CLI 参数 `--rotate-mode` / `--rotate-count`
  （仅作 settings.json 不可读时的启动兜底默认值）。
  **调度策略为运行时热读**：内核每次请求经 `AccountRotator::sync_config()` 读 `settings.json`
  （`StorageService::load_app_settings`，按 `mtime+size` 签名缓存），GUI 改完**无需重启内核**即生效；
  `/api/rate_limit` 的 `rotation.config_source` 字段可观测（`hot`=已热加载 / `default`=回退兜底）。
  GUI 策略卡在「账号与资产」页，配置存 `settings.json`，`proxy_start` 始终透传参数（兜底用途）。
  ⚠️ 改这块先读第 4 节「AppConfig 整对象覆盖写盘」两条铁律。
- **今日用量与夜间限免窗口**：
  已在 Rust 边车内核 / 宿主聚合、`src/views/AccountsView.svelte`、`token-stats` 插件落地：自然日（UTC+8）今日用量（`reqsToday`/`tokensToday`/`err429_today`）优先展示，兼容 5h/24h；动态感知 `23:00–08:00` 免费时段并打上「🌙 夜间限免中」徽章。
- **用量明细契约（usage_events，对标 EasyCLIProxyAPI v0.2.90）**：
  `UsageRecord` 必须完整解析 `wb2a-kernel::storage::record_usage` 写入的 JSONL 字段（`model`/`error`/`retry_count`/`retry_reason`/`requested_model`/`actual_model`/`fallback_reason`）——少解析字段会让前端明细缺列而不报错。
  ⚠️ **IPC 键名必须是 camelCase**（下同）：`#[tauri::command]` 未声明 `rename_all` 时，
  tauri-macros 默认 `ArgumentCase::Camel` + `key.to_lower_camel_case()`，Rust 形参
  `since_ms`/`page_size` 对应的前端键是 **`sinceMs`/`pageSize`**。写成 snake_case 不会报错——
  形参是 `Option<_>`，缺键即静默 `None`（曾致时间范围筛选完全失效）。本文件早期版本把 Rust 侧
  形参名当成 IPC 键名写进文档，是这两处缺陷的引入源，勿再照抄形参名。
  `usage_events(model, status, sinceMs, page, pageSize)` 契约：筛选在 Rust 侧完成（`filter_usage_records`），**最新在前**排序后再分页；`analysis.models` 基于**过滤后全集**计算（不受分页影响），否则分组统计与筛选口径会自相矛盾。
  分页默认 50/页；`page`/`page_size` 为 0 时按 1 处理，越界页返回空列表但 `total`/`total_pages` 如实上报（前端据此禁用按钮）；空输入时 `total_pages` 仍为 1，避免前端除零。
  前端 `ObservabilityView.svelte` 明细与汇总各自持有独立 `createSeq()` 守卫（`usageSeq` / `eventsSeq`）——共用一个会让两个并行请求互相丢弃。
- **客户端鉴权密钥（AppConfig.api_key，对标 EasyCLIProxyAPI ApiAccessPage）**：
  `AppConfig.api_key` 带 `#[serde(default)]`（旧 settings.json 缺字段必须仍能反序列化，否则启动即崩）。
  `proxy_start` 仅在**密钥非空**时注入密钥：内核 `middleware::check_auth` 对未设 key 直接放行，若传空串启用校验却无有效密钥会导致客户端 401。
  密钥生成必须用 CSPRNG（`crypto.getRandomValues`），禁止 `Math.random()`（可预测，等于没鉴权）。
  前端通过 `settings.persist(patch)` 统一直连 `save_app_settings`：读盘回填加 `patch` 字段覆盖保证不会把 `api_key` 等无关字段抹回默认。
  该字段不受热读机制覆盖——密钥在启动时注入，改后必须重启内核。
  **密钥注入方式（2026-09-12 P2，改动必读）**：禁止用
  `cmd.arg("--api-key").arg(&api_key)` 传参——密钥进入子进程 argv 后，本机任意
  有足够权限的进程都能从任务管理器 / wmic / WMI `Win32_Process.CommandLine`
  读到明文（settings.json 已是明文，不该再开第二处暴露面）。
  正确做法：`cmd.env("WORKBUDDY2API_KEY", &api_key)` 注入子进程环境——
  边车 `crates/wb2a-sidecar/src/main.rs` 的 `--api-key` 缺省时自动读取 `env_compat_sidecar("KEY")`
  （即 `WORKBUDDY2API_KEY` / 旧名 `CODEBUDDY2OPENAI_KEY`）。
  契约锁定：`tests/test_secret_injection.test.js`（会剥离注释后断言代码里
  不得再出现 `"--api-key"` 传参）。
  **密钥优先级（2026-09-12 二次评审，实测三档，改动必读）**：
  `GUI 显式配置 > 继承环境变量 > 无鉴权`。
  ① GUI 设了密钥 → 走 `cmd.env` 注入，**总是胜出**，父进程即使也有
  `WORKBUDDY2API_KEY` 也不会反向覆盖（CLI 未传 `--api-key` 时即取子进程环境里的 GUI 覆盖值）。
  ② GUI 留空 → **Rust 不清除父进程环境变量**，若父进程（如用户 shell、包装脚本）
  已设 `WORKBUDDY2API_KEY`（或旧名 `CODEBUDDY2OPENAI_KEY`），子进程会继承它并
  **启用鉴权**。这是有意的「环境变量 = 独立高级配置」语义，**不是**本次改动引入
  （`env_compat_sidecar("KEY")` 自 `db88e36` 改名兼容层起即沿用至今），但属用户可见副作用：
  「GUI 里没填密钥却要求鉴权」时应先检查父进程环境变量。
  ③ 两者皆无 → 不鉴权（回环默认）。
  刻意**不**做「GUI 空密钥时清除环境变量」：那会破坏上述高级配置用法，且
  ① 已保证无覆盖风险。契约锁定：`tests/test_secret_precedence.test.js`。
  **GUI 侧转发命令的密钥解析必须复刻以上三档**（`proxy/checkin.rs::resolve_api_key`）：
  `proxy_rate_limit` / `proxy_checkin_claim` / `proxy_checkin_status` /
  `proxy_test_chat` 向本机内核转发时，密钥需按「GUI 配置 > 环境变量 > 无」解析。
  只读 GUI 配置会在 ② 路径（GUI 留空 + 父进程有环境变量）下 401 —— 而这正是
  「GUI 里看不到密钥、内核却要求鉴权」的困惑场景。Rust 单测：
  `proxy/checkin.rs::tests::api_key_resolution_matches_documented_precedence`。
  ⚠️ **环境变量旧名以边车内核 `env_compat_sidecar` 为准：`CODEBUDDY2OPENAI_KEY`**
  （`crates/wb2a-types/src/fs_util.rs`）。`shared.rs::env_compat`（即 `env_compat_host`）用的是 Go 时代
  遗留的 `C2O_` 前缀，与内核**不一致**，故 `resolve_api_key` 刻意不经过它 —— 
  照抄 `env_compat` 会让②路径又静默漏配。若要统一前缀，须先对齐两侧并同步改测试。
  ⚠️ **失败分级必须把「成功」挡在外面（`ed207c7` 修的回归，改动必读）**：
  `classify_status(code)` 返回 **`Option<ForwardFailure>`**，**所有 2xx 一律 `None`**
  （`is_failure_status(code) = !(200..300).contains(&code)`）；`forward_failure_message(code)`
  内部经 `classify_status(code)?` 短路，成功状态返回 `None`（= 无需报错）。
  四个调用点统一写成 `if let Some(msg) = forward_failure_message(status) { return Err(msg) }`。
  **禁止**再把任意状态码无条件塞进失败枚举——调用方按 `Option` 判失败，200 落进枚举
  就会把成功当错误抛给前端（曾致签到完全不可用：toast「签到请求失败: 内核返回 HTTP 200」，
  且四个转发命令全部受影响）。契约锁定：`proxy/checkin.rs::tests` 的
  `success_status_is_never_classified_as_failure`（200/201/202/204/299 既非失败也无失败文案）
  与 `failure_statuses_still_classified_and_actionable`（真失败仍被识别，401 文案含
  「密钥」「服务设置」）。变异验证：把 `is_failure_status` 改成恒 `true` → 两条测试立刻变红。
- **结构化日志透传（AppConfig.log_level / log_payloads）**：
  不传 `--log` 时内核 `StorageService::write_log` 因 `log_path` 为空**直接丢弃**全部结构化行（请求摘要/耗时/错误详情），日志页只能看到原始 stdout——所以 `proxy_start` 必须显式传 `--log` 指向 `converter.log`。
  `proxy_get_logs` 合并读取结构化日志与 stdout（各 48KB / 32KB 配额），只读其中一个会让用户看不到级别调整效果；`proxy_clear_logs` 必须同时清两个文件，否则清空后旧日志仍显示。
  `--log-payloads` 会把完整 Prompt/响应正文以**明文**落盘：默认关闭、UI 必须警示，且内核侧有「payload 开关 + trace 级」双闸门（`write_payload_log`），前端不要试图绕过。
  日志文件写入前需保证目录存在；新增 `--log-level` 取值仅 info/debug/trace，非法值归一到 info。
- **请求快照（AppConfig.snapshots / snapshots_keep，调试 Tab 数据源）**：
  内核 `StorageService::record_snapshot` 经 `SnapshotContext` 由三聊天端点入口透传，
  `record_usage` 在所有完成路径统一落盘——错误路径无需逐个手工接线，改完成点时别绕开 `record_usage`。
  快照腿独立于用量开关（`usage_log` 为空仍落快照）。文件 `%LOCALAPPDATA%/workbuddy2api/usage/snapshots.jsonl`
  由 `proxy_start` 以 `--snapshots-log` 注入；超 `2*keep` 行轮转保留 `keep` 条（默认 200）。
  快照默认开启（含完整 prompt 明文，Token/Key 已脱敏）：关了调试 Tab 即无新数据，别误报成采集 bug。
  重放（`snapshot_replay`）只接受本机 `/v1/` 规范路径（禁 `..`/query/反斜杠/双斜杠，防篡改快照打站外），调用方传 `port` + **`apiKey`**（camelCase——Rust 形参名是 `api_key`，但 IPC 键按 tauri-macros 默认驼峰化为 `apiKey`；曾因写成 snake_case 导致配了密钥后重放必 401），
  前端复制 curl 时密钥只放 `YOUR_KEY` 占位。
  已知限制（不修）：`snapshots_clear`（Rust 直接清文件）与内核追加写之间无跨进程锁，
  极端并发下可能多留/少留一行——调试记录级别的影响，不做原子替换。
- **局域网访问（AppConfig.listen_host + lan_ipv4 命令）**：
  `listen_host` 默认必须是 `127.0.0.1`（安全默认，任何情况下不得默认 `0.0.0.0`）。
  **语义准确性（2026-09-12 P2）**：开关实际下发 `0.0.0.0` = 绑定**所有网卡**
  （Wi-Fi / 有线 / VPN / 虚拟网卡），**不是**「仅局域网」。UI 文案必须如实写成
  「监听所有网卡（含局域网 / VPN / 虚拟网卡）」并点出 VPN 与虚拟网卡暴露面，
  不得简化成「允许局域网内其它设备访问」——那会让用户低估暴露范围。
  （未做「让用户选择具体 LAN IP」的产品级增强，属后续可选项。）
  契约锁定：`tests/test_lan_semantics.test.js`。
  `proxy_start` 在**非回环 + 密钥为空**时必须 `return Err` 拒绝启动并给出可操作提示——内核也会 `exit(1)`，但用户看到的是「内核启动后立刻退出」而无从判断原因。刻意**不**提供 `--unsafe-expose` 放行开关：GUI 不应鼓励无鉴权暴露。
  `lan_ipv4` 用 UDP `connect` 查路由表选出默认出口网卡（不发包、不依赖外网连通性），失败返回 `None` 由前端降级；不要改用需要联网请求的方案。
  前端开关在无密钥时须拦截并引导先生成密钥（与内核判定一致），`buildSettingsPayload` 必须带上 `listen_host`。
- **浏览器跨站防御（Host + Origin 双校验，仅回环绑定时生效）**：
  `local_host_only_middleware` 校验 Host 头（防 DNS rebinding）；`origin_guard_middleware`（**外层**）校验 Origin 头，
  防恶意外网页面向 `127.0.0.1:<port>` 发起的跨站「简单请求」——`POST + text/plain` 不触发 CORS 预检，网页读不到响应，却能触发副作用（消耗额度、`/api/checkin/claim`）。
  规则：**无 Origin 放行**（curl / Codex CLI / Claude Code CLI / Hermes Agent 等原生客户端）；有 Origin 则仅放行回环页面
  （`http(s)://localhost` / `127.0.0.0/8` / `[::1]`，任意端口）、Tauri WebView（`tauri://localhost`、`http(s)://tauri.localhost`）与 `chrome-extension://*`（信任模型：默认仅绑定回环地址且浏览器扩展受自身 Host Permissions 约束，如需更严格的扩展隔离请配置 `api_key`）；
  其余一律 403 `invalid_origin`，**含字面量 `null`**（沙箱 iframe / `file://` / `data:` 页面都会产生，攻击者可轻易构造）。
  额外来源用 `WORKBUDDY2API_ALLOWED_ORIGINS`（逗号分隔、精确匹配、无通配符；旧名 `CODEBUDDY2OPENAI_ALLOWED_ORIGINS`）——
  Electron 的 `file://` 页面会发 `null`，需显式列出。
  **改动必读**：① 只比对解析出的 scheme + 主机名，**严禁**改成前缀字符串匹配（会放行 `localhost.evil.com` / `localhost@evil.com`）；
  ② 网关**不返回任何 CORS 头**——放行 ≠ 浏览器 JS 能读到响应；需要浏览器直连的 Web UI 属另一个功能，不要为此放宽本校验；
  ③ 局限：浏览器发起的「无 Origin」跨站 GET（如 `<img src>`）不在防线内，因此所有 GET 端点必须保持只读。契约锁定：`crates/wb2a-kernel/tests/http_routes.rs`。
- **凭证续期与 OAuth 落盘校验**：
  token 续期由 `CredentialManager`（`crates/wb2a-kernel/src/auth/refresh.rs`）处理，`BackgroundTokenRefresher`
  在边车启动后每 120s 巡检（提前 300s 续期）并配合 per-UID `Mutex` 单飞防护；低频会话保活心跳
  `sessions/heartbeat` 为 opt-in（`settings.json.session_heartbeat`，默认关闭）。

  ⚠️ **OAuth 登录与刷新必须严格校验成功并归一相对 TTL**：
  `auth/token` 与 refresh 响应给的是 `expiresIn` / `refreshExpiresIn`（相对秒数），
  而 Rust 账号卡片与内核 `auth_is_expired()`（`crates/wb2a-kernel/src/auth/helpers.rs`）都只认
  `expiresAt` / `refreshExpiresAt`。`auth_poll` 必须校验 `/v2/plugin/account`（HTTP 2xx / `code==0` / 非空 `uid`）并在落盘后重读确认才返回 `persisted: true`（失败暂存待 `auth_retry_persist`）；
  前后台刷新统一复用 `validate_refresh_response(status, body)`（HTTP 2xx、`code==0`、`data` 为对象且含非空 `accessToken`/`token`），`merge_refreshed_auth()` 拒收无效载荷且不得误清 `invalidReason`。
  `auth_poll` 经 `auth_session_for_save()`、`accounts_refresh_token` 经 `merge_refreshed_auth()` 调用 `normalize_auth_expiry()`（带新相对 TTL 时必须覆盖旧绝对过期时间）。
  调度路径与 401 恢复统一走 `get_headers_for_uid_strict()`，目标 UID 缺失/删除/解密失败时严格 fail-closed，绝不回退 `active_uid`。
  账号列表统一走 `auth_token_expiry()`（保留 60s 宽限）。

  ⚠️ **refresh 失败文案必须带「死法标签」（2026-12-04 吸收 misakano7545 `369526f1`）**：上游对「真被吊销」（`invalid_grant: refresh token revoked`，平台批量清 session，重登即恢复）与「网关层直接回 HTML 页」（边缘拦截，RT 可能还活着）共用同一个 12153 信封，运维动作相反。两处刷新路径统一经 `auth::refresh_failure_detail(status, data)`：网络异常 → 「网络失败」；非 JSON 响应 → 「非 JSON 响应 / kind=gateway_html」+ HTTP 状态；JSON 失败 → `code=` + `kind=`（revoked / expired / invalid_grant / 12153 / unknown）+ 原文。**标签只进文案与日志，不进状态机、不改惩罚逻辑**。

  ⚠️ **上游出口按账号区域路由（2026-11-07 吸收 Leexunhuan743 fork `637c9d6d`）**：
  国际版账号（`realm=global` 或 `domain` 属于 `workbuddy.ai` / `codebuddy.ai` 家族）
  必须走 `https://www.workbuddy.ai`；国内账号继续 `copilot.tencent.com`。
  边车内核统一使用 `wb2a_types::accounts::upstream_base_for` 与 `upstream_prep::resolve_upstream_url` / `ensure_intl_system_for_headers`，
  三协议入口、非流式重试、流式 failover、刷新、模型、计费、签到全部覆盖；
  Tauri 宿主统一使用 `commands::shared::upstream_base_for(auth)`。
  国际版出站头用 `X-No-Enterprise-Id: 1` + 同域 `Origin/Referer`，首条非 system 时补中性兜底；
  CN 分支逐字保持原样。换号后必须按新 headers 重算主机（池内可同时有两区域账号）。
  国际版 OAuth 与桌面端导入经 `ensure_auth_domain()` 写入 `realm: "global"` 与 `domain: "www.workbuddy.ai"`；旧记录缺 `realm` 时按 `domain` 回退，legacy `.info` 无 `domain` 时保守走国内站。
  2026-12-28 已用真实国际版账号（`www.workbuddy.ai`）实测通过 `/v2/plugin/account`、`/v2/plugin/auth/sessions/heartbeat`、`/v3/config`、直连 `/v2/chat/completions` 及本地网关三协议（`/v1/chat/completions`、`/v1/messages`、`/v1/responses`）；真实 `/v2/plugin/auth/token/refresh` 刻意跳过以免轮换现有 refreshToken。
  连通性探测（`proxy_test_chat`）要求指定区域响应携带匹配的 `X-WorkBuddy-Active-Account`（缺失或未知 UID 判「区域未验证」）且 SSE 流含协议完成标记（`[DONE]` / `message_stop` / `response.completed`）。
  契约锁定：`tests/test_premarked_and_wiring.test.js`、`wb2a_types::accounts::tests::upstream_base_follows_realm_then_domain_and_defaults_cn`、
  `commands::shared::tests::upstream_base_follows_realm_then_domain`。

- **桌面端 at-rest 加密凭据（`crates/wb2a-atrest`，issue #37，改动必读）**：
  新版桌面端把 `.info` 的 `auth.accessToken` / `auth.refreshToken` 与 `account.nickname`
  从明文改成 `{"$wbEncrypted":1,"envelope":"<base64(JSON)>"}` 信封（AES-256-GCM）。
  不解密时拿到的 token 是整个信封，直接拼进 `Authorization` 头会让上游回
  **401 Authorization Required**——报错现场看起来像「登录失效」，极易误诊成鉴权 bug。
  链路：`sha256(atRestSecretKey文本)` 派生密钥 → `keyId = sha256(key).hex[:16]` →
  AAD = `WB-AAD\0 | 0x01 | LP(WBEV1) | LP(sym-v1) | u32(1) | LP(keyId) | 2 | 0 | 0` →
  `envelope` 的 nonce/authTag/ciphertext 三段做 GCM。
  ⚠️ **哈希的是 base64 文本，不是解码后的 32 字节**（客户端 `normalizeAtRestKeyPayload` 口径，
  写成解码后字节会得到另一把钥匙，症状是「GCM 校验失败」）。
  ⚠️ 密钥是**客户端构建期内置**常量，磁盘上无明文、不在 keyblob 里；
  唯一正确来源是用 `ELECTRON_RUN_AS_NODE=1` 启动已安装的客户端并调
  `process._linkedBinding('electron_browser_workbuddy_storage').loggerGet()`
  （不开窗口、不读 Keychain、不出网）。**禁止**把密钥副本写进仓库/配置/日志，
  也**禁止**改成进程内存扫描（跨平台不可用且误杀风险高）。
  ⚠️ 失败必须**返回可行动报错**（`decrypt_session_secrets` → `Err`），
  绝不能把信封当 token 发出去换回 401——老实现就是静默 401，用户无法判断原因。
  昵称这类可降级字段解不开时退回空串，不得让整个会话读取失败。
  明文凭据（老版本 / accounts.json）原样保留，一次密钥都不取（`decrypt_session_secrets` 先探形态再取钥）。
  ⚠️ `.info` 回写仍是明文：客户端 `decodeString` 对字符串直接返回，
  容忍明文；且这与加密版客户端共存时会被它下次写入重新加密，故不在此另加封印逻辑。
  内核 `AccountsCacheState` 维护 `decrypt_errors`：解密失败账号保留列表可读并写脱敏日志（不含明文 Token），`credential_readiness` 判 `2`，调度/覆盖/轮询/续期/心跳统一排除；全员解密失败直接报 `NoCredentials`。
  契约锁定：`crates/wb2a-atrest/tests/python_cross_check.rs`、`wb2a-atrest::tests` 与 `wb2a-kernel::{auth,rotator}::tests`。

- **签名缓存提交流程与测试数据隔离（2026-09-17 踩坑沉淀，改动必读）**：
  1. **签名提交原则（解析成功才提交新签名）**：
     所有基于 `(mtime, size)` 的签名缓存（`StorageService` 中的配置/模型设置/可用性加载），
     必须在 JSON 解析成功且校验数据结构合法后才更新缓存签名。若文件处于并发半写或暂时损坏状态，
     解析异常时绝不得更新签名，防止把异常状态当成 fresh 缓存死锁；下次读取会自然重试。契约锁定：`wb2a-kernel::storage::tests::settings_and_model_settings_tolerate_bom_and_hot_reload_on_file_change`。
  2. **测试数据隔离铁律**：
     本地/单元测试绝对禁止读写 `%LOCALAPPDATA%/workbuddy2api/accounts.json` 等真实用户数据路径；
     必须通过临时目录隔离（Rust 临时目录隔离 / Node `os.tmpdir()`），严禁将 mock token 写进宿主真实配置导致客户端报 401。
  3. **模型标签与双端倍率口径**：
     `filterModelTags`（`src/lib/domain/models.ts`）与 `billing.rs::parse_model_tags_and_badges` 仅剔除内部技术标签 `craft`，保留区域来源标签（`国内版` / `国际版` / `双端`）与上游动态 `badge:*` 标签。
     双端模型同时保留 `credits_cn`/`credits_intl` 与 `tags_cn`/`tags_intl`；当双端倍率数值或夜间优惠不同时，`ModelsView` 经 `describeRegionalMultipliers` 并列展示「国内」「国际」两行并隔离各自夜间优惠标签。
  4. **区域模型调度绑定、原子缓存快照与账号资格统一（2026-12-29 审查修复）**：
     - `ModelRegistry` 将 `models`、`windows`、`regions`、`region_uids` 打包为原子 `CatalogSnapshot` 写入/命中缓存与过期兜底，并绑定 `PoolSignature`（`key` + 合格账号 `accessToken` 摘要）至 `active_pool_key`/`active_pool_fp` 与 `CachedModelsEntry.token_fp`；切换账号池、增删、禁用或重新授权后，`sync_active_snapshot_for_pool` 自动切换至对应有效缓存快照或清空失效活动快照（30s 空结果退避亦按 `last_empty_pool_fp` 隔离），杜绝 `A → B → A` 串用与切池后沿用旧区域快照。
     - 双端同 ID 模型跨区域上下文窗口合并取正数最小值（`merge_region_windows`），防止将较大端窗口误报给较小端；单端模型保留各自窗口，单侧缺失保留已知正值。
     - `AccountRotator` 经 `AppState::new` 绑定 `ModelRegistry`；`server::select_for_request` 一次性解析 `prep.mapped_model` 的 `ModelRegionScope` 并传入 `AttemptState`（覆盖 `execute_collected_completion` / `spawn_stream_upstream` / `spawn_safe_stream_upstream` 与空流故障切换），全部重试与 `record_failure_and_failover_with_scope` 严格沿用初始作用域，禁止失败时按原始 `model_name`（如 `auto`）重推。无匹配区域账号 fail-closed 返回 503；`off` 模式跨区路由不篡改全局 `active_uid`；混合区域且无 `upstream_override` 冷启动或切池失效时触发预热探测。
     - 目录探测（内核 `ModelRegistry` 与桌面端 `shared::select_account_for_region`）与实际调度（`is_account_available_for_scope`、`select_account_with_scope`、`has_mixed_regions`、Header 覆盖、Half-Open 探针、`record_failure_and_failover_with_scope` 及 `get_headers_for_uid_strict`）统一共享 `wb2a_types::accounts::is_account_session_eligible`（拦截 `disabled === true` 与非空白 `auth.invalidReason`）；内核在 `get_active_session()` 刷新前先以 `peek_active_session()` 预检资格，桌面端 `models_fetch_all()` 移除无过滤回退 `st.active_uid` 分支，全员不合格时 fail-closed 返回 `NoCredentials`（503）。
     - 设计口径：当前目录探测为每区域按顺序选择首个返回非空列表的账号（`CATALOG_PROBE_MAX_ACCOUNTS = 5`，故障转移而非同区域多账号并集）；若后续同区域账号存在权限差异，需同步设计按 UID 的目录与路由绑定。

- **请求级控制头与全冷却 Half-Open 单飞探针（2026-09-19 借鉴 9router 吸收交付，改动必读）**：
  1. **请求级旁路控制头（`X-WorkBuddy-Account` / `X-WorkBuddy-Strategy`）**：
     - `X-WorkBuddy-Account` 支持精确 UID 与唯一 alias，**严格遵守安全门禁**：指定账号处于冷却中或不可用时，必须 Fail-Open 放弃指定，严禁穿透冷却；
     - 契约修正 A：无效或冷却的 Account 覆盖不会清空同请求中合法的 Strategy 覆盖；
     - 重名 alias 视为输入歧义直接 Fail-Open；非法 Strategy 安全回退全局；
     - 契约修正 B：实际发往后端的请求在响应头回传 `X-WorkBuddy-Active-Account: <uid>`，未发生真实调用的错误请求不返回该头。
  2. **全冷却 Half-Open 单飞探针与防惊群保护（`acquire_probe` / `is_probe_inflight`）**：
     - 契约修正 C：全池冷却时，`best_uid` 必须通过「当前有效账号池 ∩ 冷却字典」交集计算，绝不选择已删除/禁用的残留账号；
     - 契约修正 D：放行单飞探针时保持全局 active_uid 稳定（不提前切换防惊群），并发请求自动避让回退；
     - 探针由 `ProbeGuard`（`crates/wb2a-kernel/src/upstream_prep.rs`）托管生命周期，无论成功、失败、异常还是客户端断连丢弃流，`Drop` 自动调用 `release_probe` 释放锁；
     - 探针成功（2xx）自动调用 `clear_account_cooldown` 触发账号自愈；
     - 内部冷却判断由单调时钟 `std::time::Instant` 驱动，免疫系统时间跳变；
     - `StreamSink` 挂起首包头发送，确保流式 failover 场景下响应头准确同步最终生效的 `X-WorkBuddy-Active-Account`；
     - 严格保持既有 `/api/rate_limit` 三态契约不变。契约锁定：`wb2a-kernel::rotator::tests::rotator_fail_open_headers_tiered_selection_and_half_open_probe` 与 `crates/wb2a-kernel/tests/http_routes.rs`。
    - **全池冷却的后来者回 429 + Retry-After(5s)，不是 503**（2026-12-04 吸收 misakano7545 `b5f33e82`/`4f4cd0bf`）：账号没有故障，只是在等单飞探针那一次上游往返；503 会让标准客户端按「服务端故障」重试，重试又把探针窗口压满（上游实测 3 小时 660 次重试 vs 38 次拒绝）。统一走 `all_cooldown_response_parts` / `all_cooldown_response`：OpenAI 形状 `{"error":{"type":"rate_limit_error","code":"all_accounts_cooldown"}}`，Anthropic 形状 `rate_limit_error`；该响应**不写 usage**（否则 `err429_today` 会把本地冷却算成上游 6004）。`ALL_COOLDOWN_RETRY_AFTER_SEC`（`5`）取固定短值，不得改成冷却剩余时间；11140 连坐暂停的 503（`restriction_hold_middleware`，「停手、别重试」）语义不同，不得合并。

- **配置读取边界剥 BOM（2026-12-04 吸收 misakano7545 `ede60451`，改动必读）**：Windows 记事本「UTF-8 带 BOM」另存、PowerShell 5.1 `Set-Content -Encoding UTF8` / `Out-File` 手改过的 settings.json / accounts.json / model_settings.json / model_availability.json / legacy .info 以 `\ufeff` 开头，`serde_json::from_str` 会直接失败——而本仓所有读取点失败后都是**静默回退默认值**：settings.json 回退默认后用户随手一保存即整对象抹掉 port / api_key / 调度策略，accounts.json 回退空表 = 「没有账号」。规则：**边车与宿主 Rust 侧读用户可手改的 JSON 一律经 `wb2a_types::fs_util::read_text_strip_bom()`**（`shared::read_text_strip_bom` 委托于此，覆盖 `load_app_config` / `load_accounts_state` / `load_model_settings` / `load_unavailable_models` 以及内核 `StorageService` / `auth` / `billing`；`update.rs` 状态文件的同款兜底属历史遗留，不合并）。新增读取点必须照此办理；JSONL 日志（usage / snapshots）由本程序自己写，不需要。契约锁定：`wb2a-types::fs_util::tests::read_text_strip_bom_handles_bom_and_clean_files`、`wb2a-kernel::storage::tests::settings_and_model_settings_tolerate_bom_and_hot_reload_on_file_change` 与 `shared.rs::strips_leading_bom_and_leaves_bomless_text_untouched`。

- **托盘最小化销毁重建 WebView 与首次启动一次性门控（`src-tauri/src/lib.rs` + `src/lib/stores/app.svelte.ts`）**：
  桌面前端采用 **Svelte 5 (Runes) + TypeScript + Vite 8**（5 工作区：`overview` / `accounts` / `models` / `observability` / `settings`），单页仅挂载当前工作区视图。点击关闭按钮处于 `HideToTray` 语义时，Rust 后端**直接关闭并销毁 `"main"` `WebviewWindow`**（彻底释放 WebView2 内存），从托盘菜单「显示主窗口」或双击托盘图标时由 `show_or_recreate_main_window()` 按 `tauri.conf.json` 的主窗口配置重建并按当前 `settings.json.theme` 同步底色。为防止托盘重建窗口时重新触发开机自动拉起反代或重复静默检查更新，Rust 侧维护原子一次性门控 `InitialStartupGate`（`claim_initial_startup` 命令：仅首轮调用返回 `true`，之后恒返回 `false`），前端 `app.boot()` 严格依据该返回值决定是否执行 `auto_start_proxy` 与启动后 1500ms 静默检查更新；真正退出路径在 `RunEvent::ExitRequested` 中通过 `ExitIntent` 放行并调用 `stop_proxy_on_exit`。契约与单测：`src-tauri/src/lib.rs` 单元测试 + `tests/stores/app.test.ts`。

