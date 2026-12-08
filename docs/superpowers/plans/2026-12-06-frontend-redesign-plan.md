# WorkBuddy2API 前端全面重构 + HideToTray 生命周期改造 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 `index.html` + `src/*.js`（原生 JS + 1,911 行 CSS）整体替换为 Svelte 5 + TypeScript 的 5 工作区 Geek-IDE 控制台，同时把 `HideToTray` 从「隐藏窗口」改为「销毁 WebView + 托盘重建」，并把 280 条既有测试迁移为不降级的行为/组件/跨层契约测试。

**Architecture:** Rust 侧只改 `lib.rs` 生命周期（新增 `InitialStartupGate` + `claim_initial_startup` 命令、`ExitRequested` 拦截、`show_or_recreate_main_window` 助手），业务命令与事件名零改动；前端侧按 `lib/api`（IPC 桥接）→ `lib/domain`（纯函数）→ `lib/stores`（`.svelte.ts` runes 状态）→ `components`/`views`（Svelte 组件）四层拆分，样式收敛到 `src/styles/*.css` 设计 Token；测试侧保留 `node --test` 跑跨语言契约，新增 Vitest + `@testing-library/svelte` + jsdom 跑真实行为与组件。

**Tech Stack:** Tauri v2（不变）、Svelte 5（Runes）、TypeScript 5、Vite 6、Vitest、`@testing-library/svelte`、jsdom、`svelte-check`。

**Spec:** `docs/superpowers/specs/2026-12-06-frontend-redesign-design.md`

## Global Constraints

- 绝不执行 `npm run tauri build` / `cargo tauri build`；代码与测试全绿后只通知「可以构建了」，由仓库主手动构建。
- 绝不触碰运行中的反代链路：不得 kill `converter.py` / `python.exe` / `workbuddy2api.exe`，不得占用或改动 8787 监听；改 `src-tauri/src/*.rs` 后只跑 `cargo test`，不重建 exe。
- 打包 CSP 为 `script-src 'self'`（无 `unsafe-inline`/nonce）：禁止内联 HTML 事件属性（`onclick="..."`），禁止 Svelte `{@html ...}`；`public/theme-preset.js` 继续以 `<script src>` 外部同步加载。
- IPC 键名大小写锁定：`model_save_config` → `{ modelId, reasoningEffort }`；`usage_events` → `{ page, pageSize, model?, status?, sinceMs? }`；`snapshot_replay` → `{ id, port, apiKey }`；`AppConfig` 与更新信息字段一律 `snake_case`（`update_available` / `current_sha` / `failure_kind` / `hermes_proxy_base_url`）。
- `vite.config.js` 文件名与 `base: './'`、`outDir: 'dist'`、`target: 'chrome105'`、`__APP_VERSION__` / `__GIT_HASH__` / `__BUILD_FINGERPRINT__` 注入保持不变，产物必须落在 `dist/assets/index-*.js`（`scripts/verify_build_artifact.py` 与 `windows.ps1` 依赖）。
- 磁盘配置格式零改动：`settings.json` / `accounts.json` / `window.json` / `model_settings.json` 保持 100% 向后兼容。
- 所有用户可见文案为简体中文；所有数值（端口、UID、token、延迟、倍率、时间）使用等宽 + `font-variant-numeric: tabular-nums`。
- 文本对比度必须满足 WCAG 2.1 AA（小字 `≥ 4.5:1`），且 `--text-muted` 亮度严格弱于 `--text-secondary`（两主题）。
- 提交信息使用结构化中文（`修复: …` / `完善: …` / `文档: …` / `重构: …`），每完成一个任务提交一次。
- 工作树中已有的未提交改动（`converter.py`、`request_pacer.py`、`src-tauri/src/commands/*.rs`、`src/*.js`）属于既有 WIP：只读参考、不回滚、不覆盖；补丁快照已存 `%LOCALAPPDATA%\hermes\cache\scratch\wb2a-wip\`。

## Review Focus

1. **托盘重开窗口时误拉起已被用户停止的内核** —— 用户在托盘停掉内核后点开界面，`auto_start_proxy=true` 会把内核重新拉起。必须由 `claim_initial_startup` 只在进程首次开窗返回 `true` 来门控。
2. **`CloseAction::Quit` 模式下点托盘左键导致整程序退出** —— 托盘左键「隐藏」必须走 `window.destroy()`（绕过 `CloseRequested`），不得复用会触发关闭策略的路径。
3. **最后一个窗口销毁后进程直接退出** —— WebView 销毁会触发 `ExitRequested { code: None }`，必须同步 `api.prevent_exit()`，否则托盘与内核一起消失。
4. **窗口尺寸在 `<500ms` 去抖窗口期内关闭导致记忆丢失** —— 关闭/销毁前必须同步落盘当前逻辑尺寸。
5. **迁移后 IPC 键名大小写或字段名写错导致静默失效**（`pageSize`/`sinceMs`/`apiKey`/`hermes_proxy_base_url`/`update_available`）—— 每个都要有断言真实载荷键名的测试，而不是只断言「调用了某命令」。
6. **迁移后前端把后端不存在的字段当 0 渲染**（hourly 桶字段、`server.protocols`、`fallbacks`）—— 用「前端消费的每个字段必须出现在 Rust 桶构造里」的跨层测试锁住。
7. **Svelte 编译产物把内联事件带进 `dist/index.html` 触发 CSP 阻断** —— 必须对 `index.html` 与构建后的 `dist/index.html` 同时断言无内联脚本/事件属性。

---

## Task 1: Rust 生命周期改造（WebView 销毁/重建 + 首次启动门控）

**Files:**
- Modify: `src-tauri/src/lib.rs`（`run_app`、新增 `InitialStartupGate` / `claim_initial_startup` / `show_or_recreate_main_window`）
- Test: `src-tauri/src/lib.rs` 内 `#[cfg(test)] mod window_lifecycle_tests`

**Interfaces:**
- Produces: `pub struct InitialStartupGate(pub std::sync::atomic::AtomicBool);`、`#[tauri::command] pub fn claim_initial_startup(state: State<'_, InitialStartupGate>) -> bool`（首次 `true`，之后恒 `false`）、`pub fn show_or_recreate_main_window(app: &tauri::AppHandle)`（存在则 show/unminimize/set_focus，不存在则按 `app.config().app.windows` 重建 `"main"` 并套用 `load_window_size()`）、`fn flush_window_size_now(app: &tauri::AppHandle)`（同步写 `window.json`）。前端 Task 5 依赖 `claim_initial_startup` 命令名与布尔返回值。

- [ ] **Step 1: 写失败测试（首次启动门控 + 窗口重建决策 + 尺寸同步落盘）**

在 `src-tauri/src/lib.rs` 末尾新增 `#[cfg(test)] mod window_lifecycle_tests`，包含：
```rust
#[test]
fn initial_startup_gate_returns_true_only_once() {
    let gate = InitialStartupGate::new();
    assert!(gate.claim(), "进程内首次开窗必须返回 true");
    assert!(!gate.claim(), "第二次（托盘重开）必须返回 false");
    assert!(!gate.claim(), "后续所有开窗都必须返回 false");
}

#[test]
fn initial_startup_gate_is_atomic_across_threads() {
    let gate = std::sync::Arc::new(InitialStartupGate::new());
    let winners = (0..8).map(|_| { let g = gate.clone(); std::thread::spawn(move || g.claim()) })
        .collect::<Vec<_>>().into_iter().filter_map(|h| h.join().ok()).filter(|v| *v).count();
    assert_eq!(winners, 1, "并发开窗也只允许一个线程拿到首次启动权");
}

#[test]
fn recreate_decision_matches_window_existence() {
    // 纯函数化：把「窗口存在 → 复用；不存在 → 重建」抽成可测判定
    assert!(should_recreate_main_window(false));
    assert!(!should_recreate_main_window(true));
}

#[test]
fn flush_window_size_writes_latest_logical_size() {
    let state = WindowSizeState::new(30);
    state.update(1024.0, 768.0);
    let calls = std::sync::Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
    let sink = calls.clone();
    flush_window_size_with_sink(&state, move |w, h| { sink.lock().unwrap().push((w, h)); });
    assert_eq!(calls.lock().unwrap().as_slice(), &[(1024.0, 768.0)]);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cd src-tauri && cargo test --quiet window_lifecycle_tests`
Expected: FAIL（`InitialStartupGate` / `should_recreate_main_window` / `flush_window_size_with_sink` 未定义）

- [ ] **Step 3: 实现门控类型与命令**

在 `lib.rs` 顶部 `pub struct ProxyHandle` 旁新增：
```rust
pub struct InitialStartupGate(std::sync::atomic::AtomicBool);
impl InitialStartupGate {
    pub fn new() -> Self { Self(std::sync::atomic::AtomicBool::new(true)) }
    pub fn claim(&self) -> bool { self.0.swap(false, std::sync::atomic::Ordering::SeqCst) }
}

#[tauri::command]
fn claim_initial_startup(state: State<'_, InitialStartupGate>) -> bool { state.claim() }
```
并在 `run_app()` 的 `.manage(...)` 链中加入 `.manage(InitialStartupGate::new())`，在 `invoke_handler` 列表中加入 `claim_initial_startup`。

- [ ] **Step 4: 实现重建判定、尺寸同步落盘与 `show_or_recreate_main_window`**

```rust
fn should_recreate_main_window(window_exists: bool) -> bool { !window_exists }

pub(crate) fn flush_window_size_with_sink<F: FnOnce(f64, f64)>(state: &WindowSizeState, sink: F) {
    let (w, h) = state.get_latest();
    if w > 0.0 && h > 0.0 { sink(w, h); }
}

pub fn show_or_recreate_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    let Some(cfg) = app.config().app.windows.iter().find(|w| w.label == "main").cloned() else { return; };
    if let Ok(window) = tauri::WebviewWindowBuilder::from_config(app, &cfg).build() {
        if let Some((w, h)) = load_window_size() { let _ = window.set_size(tauri::LogicalSize::new(w, h)); }
        let _ = window.show();
        let _ = window.set_focus();
    }
}
```

- [ ] **Step 5: 改造关闭/退出/托盘路径**

1. `.on_window_event` 的 `CloseRequested` 分支：先 `flush_window_size_now(window.app_handle())`；`CloseAction::HideToTray` **删除** `api.prevent_close()` 与 `window.hide()`（放行销毁）；`CloseAction::Quit` 保持 `stop_for_exit` 后放行关闭。
2. `tauri_plugin_single_instance` 回调与托盘菜单 `"open"` 分支改为调用 `show_or_recreate_main_window(app)`。
3. 托盘左键单击：窗口存在且可见时改为 `let _ = window.destroy();`（绕过 `CloseRequested`），否则 `show_or_recreate_main_window(app_handle)`。
4. `run_app()` 结尾由 `.run(tauri::generate_context!())` 改为 `.build(tauri::generate_context!()).expect(...).run(|_app, event| { if let tauri::RunEvent::ExitRequested { api, code, .. } = event { if code.is_none() { api.prevent_exit(); } } })`。

- [ ] **Step 6: 运行测试确认通过**

Run: `cd src-tauri && cargo test --locked --quiet`
Expected: PASS（既有 131 条 + 新增 4 条全绿）

- [ ] **Step 7: 提交**

```bash
git add src-tauri/src/lib.rs
git commit -m "重构: HideToTray 改为销毁 WebView 并支持托盘重建窗口"
```

---

## Task 2: Vite + Svelte 5 + TypeScript + Vitest 脚手架与设计 Token

**Files:**
- Modify: `package.json`、`vite.config.js`、`index.html`
- Create: `svelte.config.js`、`tsconfig.json`、`vitest.config.ts`、`src/main.ts`、`src/App.svelte`、`src/styles/tokens.css`、`src/styles/base.css`、`src/vite-env.d.ts`、`tests/setup/vitest-setup.ts`
- Delete: `src/*.js`（除保留期外全部由后续任务替换；本任务先只删除 `src/main.js` 与 `src/style.css` 的引用，把旧模块移入 `src/legacy/` 以便后续任务对照）
- Test: `tests/test_frontend_build_contract.test.js`（新增，node --test）

**Interfaces:**
- Produces: `npm run check`（`svelte-check --tsconfig ./tsconfig.json`）、`npm run build`（Vite → `dist/`）、`npm test`（`node --test tests/*.test.js && vitest run`）、`src/styles/tokens.css` 中的 `--bg-app` / `--bg-sidebar` / `--bg-card` / `--bg-elevated` / `--border` / `--accent` / `--text-primary` / `--text-secondary` / `--text-muted` / `--success` / `--warning` / `--danger`（含 `[data-theme="light"]` 覆盖）、`src/main.ts` 挂载入口、`src/App.svelte` 根组件。

- [ ] **Step 1: 写失败测试（构建与 Token 契约）**

创建 `tests/test_frontend_build_contract.test.js`（`node:test`），断言：
```js
test('package.json 暴露 check/build/test 脚本且 test 同时跑 node 与 vitest', () => {
  const pkg = JSON.parse(fs.readFileSync('package.json', 'utf-8'));
  assert.ok(pkg.scripts.check.includes('svelte-check'));
  assert.ok(pkg.scripts.build.includes('vite build'));
  assert.ok(pkg.scripts.test.includes('node --test') && pkg.scripts.test.includes('vitest run'));
});

test('index.html 只保留挂载点与外部主题脚本，且无内联脚本/事件', () => {
  const html = fs.readFileSync('index.html', 'utf-8');
  assert.ok(html.includes('<div id="app"></div>'));
  assert.ok(html.includes('theme-preset.js'));
  assert.ok(!/<script(?![^>]*\bsrc=)[^>]*>[\s\S]*?\S[\s\S]*?<\/script>/.test(html), '不得存在内联脚本');
  assert.ok(!/\son(?:click|change|input|submit|load|error)\s*=/.test(html), '不得存在内联事件属性');
});

test('设计 Token 在两主题下满足 WCAG AA 且层级未压平', () => {
  const css = fs.readFileSync('src/styles/tokens.css', 'utf-8');
  // 复用 tests/test_text_contrast_contract.test.js 的 luminance/contrast 口径
  // 断言 --text-muted 对 --bg-card(dark) 与 --bg-sidebar(light) ≥ 4.5:1，且亮度弱于 --text-secondary
});
```

- [ ] **Step 2: 运行测试确认失败**

Run: `npm test`
Expected: FAIL（脚本与文件不存在）

- [ ] **Step 3: 安装依赖并写配置**

```bash
npm install --save-dev svelte @sveltejs/vite-plugin-svelte typescript svelte-check vitest @testing-library/svelte @testing-library/jest-dom @testing-library/user-event jsdom
```
`svelte.config.js`：`import { vitePreprocess } from '@sveltejs/vite-plugin-svelte'; export default { preprocess: vitePreprocess() };`
`tsconfig.json`：`{ "compilerOptions": { "target": "ES2022", "module": "ESNext", "moduleResolution": "bundler", "strict": true, "noEmit": true, "types": ["vite/client", "@testing-library/jest-dom"], "verbatimModuleSyntax": true, "skipLibCheck": true }, "include": ["src", "tests", "vite.config.js", "vitest.config.ts"] }`
`vitest.config.ts`：`defineConfig({ plugins: [svelte(), svelteTesting()], test: { environment: 'jsdom', setupFiles: ['./tests/setup/vitest-setup.ts'], include: ['tests/**/*.svelte.test.ts', 'tests/**/*.test.ts'] } })`
`vite.config.js`：仅新增 `import { svelte } from '@sveltejs/vite-plugin-svelte'` 与 `plugins: [svelte()]`，其余（`base` / `define` / `build` / `server`）逐字保持。
`index.html`：整文件替换为 `<head>`（meta、title、`<script src="./theme-preset.js"></script>`、`<link rel="stylesheet" href="/src/styles/tokens.css">` + `/src/styles/base.css` 由 Vite 处理）+ `<body><div id="app"></div><script type="module" src="/src/main.ts"></script></body>`。

- [ ] **Step 4: 写 Token 与基础样式**

`src/styles/tokens.css` 按 spec 第 5.1 节色板逐值写入 `:root`（dark）与 `[data-theme="light"]`；`src/styles/base.css` 写 `body`（`background: var(--bg-app); color: var(--text-primary); font-family: 'Inter','Segoe UI',system-ui,sans-serif; user-select: none; overflow: hidden; height: 100vh`）、`.mono`（`font-family: var(--font-mono); font-variant-numeric: tabular-nums`）、`:focus-visible` 焦点环、滚动条与 `.hidden` 工具类。

- [ ] **Step 5: 写挂载入口与根组件骨架**

`src/main.ts`：
```ts
import './styles/tokens.css';
import './styles/base.css';
import './lib/stores/error.svelte';   // 必须最先 import：模块加载即注册 window error/unhandledrejection
import { mount } from 'svelte';
import App from './App.svelte';
mount(App, { target: document.getElementById('app')! });
```
`src/App.svelte`：仅渲染 `<main class="app-shell">` 与一行 `WorkBuddy2API` 占位（后续任务填充）。
`src/vite-env.d.ts`：`/// <reference types="svelte" />` + `declare const __APP_VERSION__: string; declare const __GIT_HASH__: string; declare const __BUILD_FINGERPRINT__: string;`

- [ ] **Step 6: 运行验证**

Run: `npm run check && npm run build && npm test`
Expected: `svelte-check` 0 error；`dist/assets/index-*.js` 存在；`node --test` 中新增 3 条契约全绿，`vitest run` 无失败（暂无组件测试时 0 测试通过）。

- [ ] **Step 7: 提交**

```bash
git add package.json package-lock.json vite.config.js index.html svelte.config.js tsconfig.json vitest.config.ts src/main.ts src/App.svelte src/styles src/vite-env.d.ts tests/test_frontend_build_contract.test.js tests/setup
git commit -m "重构: 引入 Svelte 5 + TypeScript + Vitest 脚手架与设计 Token"
```

---

## Task 3: 基础层（IPC 桥接 + 并发守卫 + 纯函数域模块）

**Files:**
- Create: `src/lib/api/tauri.ts`、`src/lib/domain/guards.ts`、`src/lib/domain/models.ts`、`src/lib/domain/usage.ts`、`src/lib/domain/rotation.ts`、`src/lib/domain/commit-changelog.ts`、`src/lib/domain/agents-snippets.ts`、`src/lib/domain/open-external.ts`
- Test: `tests/domain/guards.test.ts`、`tests/domain/models.test.ts`、`tests/domain/usage.test.ts`、`tests/domain/rotation.test.ts`、`tests/domain/commit-changelog.test.ts`、`tests/domain/agents-snippets.test.ts`、`tests/domain/open-external.test.ts`、`tests/domain/ipc-payload.test.ts`

**Interfaces:**
- Produces:
  - `invokeTauri<T>(cmd: string, args?: Record<string, unknown>): Promise<T>`（非 Tauri 环境抛错且 `console.log` 只打命令名不打参数）
  - `openExternal(url: string): Promise<boolean>`（仅 `http:`/`https:` 放行）
  - `listenEvent(name: string, cb: (payload: unknown) => void): Promise<() => void>`
  - `setWindowBackgroundColor(theme: 'dark' | 'light'): Promise<void>`
  - `createSeq(): { next(): number; isCurrent(n: number): boolean }`、`createSingleFlight(): { run<T>(fn: () => Promise<T>): Promise<T>; busy(): boolean }`
  - `isNightWindowNow(date: Date): boolean`、`getNextWindowBoundaryDelayMs(now: Date): number`、`getMultiplierNum(credits: unknown): number | null`、`formatMultiplier(n: number | null): string`、`getModelMultiplierInfo(model, now): { base, effective, effectiveRateStatus }`、`sortModelsByCredits(models, dir: 'asc' | 'desc' | null)`、`filterModelTags(tags: string[]): string[]`
  - `summarizeClipped(hourly, sinceMs): { requests, ok, failed, inputTokens, outputTokens }`、`rangeToSinceMs(range: '4h'|'24h'|'today'|'7d'|'30d'|'all', now: number): number | null`
  - `deriveRotationWarning(mode: string, count: number): string | null`
  - `parseCommitHeader`、`buildCommitChangelog`、`totalItems`（沿用现实现语义）
  - `buildClaudeCodeSnippet(baseUrl, apiKey): string`、`buildCodexConfigSnippet(baseUrl, apiKey): string`

- [ ] **Step 1: 写失败测试**

`tests/domain/open-external.test.ts`：断言 `javascript:`/`file:`/`data:`/非法 URL 返回 `false` 且不调用 `open`；`https://example.com` 返回 `true`。
`tests/domain/guards.test.ts`：断言 `createSeq()` 的 `next()` 单调递增、`isCurrent()` 对陈旧序号返回 `false`；`createSingleFlight()` 并发 3 次调用只执行 1 次底层函数、其余等待同一 Promise。
`tests/domain/models.test.ts`：断言 `isNightWindowNow` 对北京时间 23:00 与 07:59 为 `true`、08:00 与 22:59 为 `false`；`getMultiplierNum` 对 `'—'`/`undefined`/非数值返回 `null`（绝不为 `-1`）、对 `'0'` 返回 `0`、对 `'1.5x'` 返回 `1.5`；`sortModelsByCredits` 在 `desc` 与 `asc` 下未知倍率都排末尾、`0` 在 `asc` 排最前、在 `desc` 排在正倍率之后；`filterModelTags` 过滤大小写不敏感的 `'craft'`。
`tests/domain/usage.test.ts`：断言 `rangeToSinceMs('all') === null`、`rangeToSinceMs('4h', now) === now - 4*3600e3`；`summarizeClipped` 只累加 `ts >= sinceMs` 的桶并返回 `requests/ok/failed/inputTokens/outputTokens`。
`tests/domain/rotation.test.ts`：断言 `deriveRotationWarning('roundrobin', 1)` 返回包含 `N=1` 的中文警告，其它组合返回 `null`。
`tests/domain/commit-changelog.test.ts`：沿用现有 `tests/test_app_update_contract.test.js` 中对 `HIDDEN_TYPES` / `FALLBACK_GROUP` / 分组上限（3 组 × 4 条 / 总 6 条）的断言，改为直接 import TS 模块。
`tests/domain/agents-snippets.test.ts`：断言生成的 Claude Code 片段包含 `ANTHROPIC_BASE_URL` 与原样 API Key（含 `$&` / `$$` 不被展开），Codex 片段包含 `wire_api = "responses"`、`~/.codex/config.toml` 与 `/v1/responses`。
`tests/domain/ipc-payload.test.ts`：用假 `window.__TAURI__.core.invoke` 断言 `invokeTauri('usage_events', { page: 1, pageSize: 50, sinceMs: 123 })` 发出的载荷键名严格为 `page`/`pageSize`/`sinceMs`（无 `page_size`/`since_ms`），`invokeTauri('snapshot_replay', { id, port, apiKey })` 键名为 `apiKey`，`invokeTauri('model_save_config', { modelId, reasoningEffort })` 键名为 `modelId`/`reasoningEffort`；非 Tauri 环境调用抛错且 `console.log` 输出不含参数值。

- [ ] **Step 2: 运行测试确认失败**

Run: `npx vitest run tests/domain`
Expected: FAIL（模块不存在）

- [ ] **Step 3: 实现 `open-external.ts` 与 `guards.ts`**

`openExternal`：`let u: URL; try { u = new URL(url) } catch { return false }`；`if (u.protocol !== 'http:' && u.protocol !== 'https:') return false`；Tauri 环境 `await window.__TAURI__.shell.open(u.href)`，否则 `window.open(u.href, '_blank', 'noopener,noreferrer')`；返回 `true`。
`createSeq`：闭包计数器，`next()` 自增返回，`isCurrent(n)` 比较 `n === counter`。
`createSingleFlight`：保存 in-flight Promise，`run` 时若已存在直接复用，否则赋值并在 `finally` 清空。

- [ ] **Step 4: 实现 `tauri.ts` 与域模块**

`invokeTauri`：`const t = (globalThis as any).window?.__TAURI__; if (!t?.core?.invoke) { console.log(`[Mock Invoke] ${cmd}`); throw new Error(`Tauri API 不可用：${cmd}`); } return t.core.invoke(cmd, args) as Promise<T>;`（刻意不打 `args`）。
`models.ts` / `usage.ts` / `rotation.ts` / `commit-changelog.ts` / `agents-snippets.ts`：把 `src/models.js`、`src/usage.js`、`src/accounts.js`、`src/commit-changelog.js`、`src/agents.js` 中的对应纯逻辑逐条迁移为带类型的 TS 函数，算法保持等价（`isNightWindowNow` 用 `UTC+8` 偏移计算；`getNextWindowBoundaryDelayMs` 对齐下一个 `00:00 UTC`/`15:00 UTC` 并加 `1000ms` 缓冲）。

- [ ] **Step 5: 运行测试确认通过**

Run: `npx vitest run tests/domain`
Expected: PASS（全部域测试绿）

- [ ] **Step 6: 变异验证**

依次临时改坏三处并确认对应测试变红后改回：① `getMultiplierNum` 未知返回 `-1`；② `openExternal` 放行 `file:`；③ `summarizeClipped` 忽略 `sinceMs` 过滤。记录三条「改坏→变红→改回→变绿」结果。

- [ ] **Step 7: 提交**

```bash
git add src/lib tests/domain
git commit -m "重构: 抽出 IPC 桥接与纯函数域模块并补齐单测"
```

---

## Task 4: 状态层（stores）

**Files:**
- Create: `src/lib/stores/app.svelte.ts`、`src/lib/stores/settings.svelte.ts`、`src/lib/stores/toast.svelte.ts`、`src/lib/stores/confirm.svelte.ts`、`src/lib/stores/error.svelte.ts`、`src/lib/stores/update.svelte.ts`
- Test: `tests/stores/settings.test.ts`、`tests/stores/toast.test.ts`、`tests/stores/confirm.test.ts`、`tests/stores/error.test.ts`、`tests/stores/update.test.ts`、`tests/stores/app.test.ts`

**Interfaces:**
- Consumes: Task 3 的 `invokeTauri`、`createSeq`、`createSingleFlight`。
- Produces:
  - `settings`: `load(): Promise<void>`、`persist(patch: Partial<AppConfig>): Promise<boolean>`（内部 `saveChain` 串行 + 写前读盘失败即中止 + `dirty-merge`）、`buildSettingsPayload(patch: Partial<AppConfig>): AppConfig`、`snapshot(): AppConfig`
  - `toast`: `push(msg: string, type?: 'info'|'success'|'warning'|'error'): void`、`list: ToastItem[]`、`dismiss(id: number): void`
  - `confirm`: `ask(opts: { title?: string; message: string; okText?: string; cancelText?: string; danger?: boolean }): Promise<boolean>`、`state: { open: boolean; ... }`、`resolve(value: boolean): void`
  - `error`: 模块加载即注册 `window` `error` / `unhandledrejection`；`current: { message: string; detail: string } | null`、`dismiss()`、`reload()`
  - `update`: `check(opts: { silent: boolean; force?: boolean }): Promise<void>`、`resumeInFlight(): Promise<void>`、`startApply(): Promise<void>`、`state: { phase, message, failureKind, ... }`、`isApplying: boolean`
  - `app`: `workspace: 'overview'|'accounts'|'models'|'observability'|'settings'`、`subTab: Record<string, string>`、`running: boolean`、`port: number`、`healthSeq`、`checkHealth(): Promise<void>`、`startPolling()`、`stopPolling()`、`setWorkspace(ws)`、`setSubTab(ws, tab)`、`boot(): Promise<void>`（调用 `claim_initial_startup` 决定是否执行 `auto_start_proxy` 与启动静默更新检查）

- [ ] **Step 1: 写失败测试**

`tests/stores/settings.test.ts`（用 vi.mock 替换 `src/lib/api/tauri`）：
```ts
test('persist 串行化写入，最大并发为 1', async () => {
  // 连续触发 5 次 persist，断言 get_app_settings/save_app_settings 的调用顺序为严格交替且 save 之间不重叠
});
test('写前读盘失败时中止写入，绝不覆盖磁盘', async () => {
  // get_app_settings reject → persist 返回 false 且 save_app_settings 调用次数为 0
});
test('dirty-merge 只覆盖 patch 中的键且支持显式清空', async () => {
  // patch = { api_key: '' } → 写出的 settings.api_key === ''，其余字段来自磁盘值
});
test('buildSettingsPayload 覆盖 AppConfig 全部字段', () => {
  // 读取 src-tauri/src/lib.rs 的 `pub <field>:` 列表，逐个断言 payload 中存在同名字段
});
```
`tests/stores/confirm.test.ts`：并发两次 `ask()` 时前一次必须以 `false` 结算；`resolve(true)`/`resolve(false)` 正确结算。
`tests/stores/toast.test.ts`：`push` 后 3s 自动进入淡出、随后从 `list` 移除。
`tests/stores/error.test.ts`：`window.dispatchEvent(new ErrorEvent('error', { message: 'boom' }))` 后 `current.message` 含 `boom`；`unhandledrejection` 的 `reason` 被截断到 2000 字符以内用于 UI，完整值仍进 `console.error`。
`tests/stores/update.test.ts`：`check({ silent: true })` 默认 `force=false`，`check({ silent: false, force: true })` 传 `force: true`；`resumeInFlight()` 必须先调 `app_update_resume` 再打开弹窗；`phase === 'failed'`/`'done'` 停止轮询。
`tests/stores/app.test.ts`：`boot()` 在 `claim_initial_startup` 返回 `true` 且 `auto_start_proxy=true` 时调用 `proxy_start`；返回 `false` 时绝不调用 `proxy_start`；`checkHealth()` 用 seq 丢弃陈旧响应；`visibilitychange` 隐藏时停止轮询、可见时恢复并立即补一次检测。

- [ ] **Step 2: 运行测试确认失败**

Run: `npx vitest run tests/stores`
Expected: FAIL

- [ ] **Step 3: 实现 stores**

`settings.svelte.ts` 关键实现（保持现有语义）：
```ts
let saveChain: Promise<unknown> = Promise.resolve();
export async function persist(patch: Partial<AppConfig>): Promise<boolean> {
  const run = async (): Promise<boolean> => {
    let disk: AppConfig;
    try { disk = await invokeTauri<AppConfig>('get_app_settings'); }
    catch { return false; }            // 读盘失败 → 中止，绝不用缓存覆盖磁盘
    const merged = buildSettingsPayload(patch, disk);
    await invokeTauri('save_app_settings', { settings: merged });
    state.cfg = merged;
    return true;
  };
  const p = saveChain.then(run, run);
  saveChain = p.catch(() => {});
  return p;
}
```
`buildSettingsPayload(patch, disk)`：`{ ...disk, ...patch }`（`patch` 永远在最后，显式 `''` 清空生效）。
`app.svelte.ts` 的 `boot()`：
```ts
const first = await invokeTauri<boolean>('claim_initial_startup');
await settings.load();
if (first && settings.snapshot().auto_start_proxy && !state.running) { /* 800ms 后 proxy_start + 600ms 后 checkHealth */ }
if (first) setTimeout(() => update.check({ silent: true }), 1500);
setTimeout(() => update.resumeInFlight(), 800);
await checkHealth(); await loadAgents(); await loadModels(); startPolling();
```
其余 store 按 Interfaces 描述实现；`error.svelte.ts` 必须作为副作用模块在 `main.ts` 最先 import。

- [ ] **Step 4: 运行测试确认通过**

Run: `npx vitest run tests/stores`
Expected: PASS

- [ ] **Step 5: 变异验证**

改坏三处确认变红后改回：① `persist` 去掉 `saveChain` 串行；② `persist` 读盘失败仍继续写；③ `boot()` 忽略 `claim_initial_startup` 返回值。

- [ ] **Step 6: 提交**

```bash
git add src/lib/stores tests/stores
git commit -m "重构: 实现 Svelte 5 状态层并锁定保存链与启动门控"
```

---

## Task 5: 壳体与五大工作区组件

**Files:**
- Create: `src/components/LeftRail.svelte`、`src/components/TopCommandBar.svelte`、`src/components/ToastStack.svelte`、`src/components/ConfirmModal.svelte`、`src/components/ErrorOverlay.svelte`、`src/components/UpdateModal.svelte`、`src/components/OAuthDrawer.svelte`、`src/components/ModelEditModal.svelte`、`src/views/OverviewView.svelte`、`src/views/AccountsView.svelte`、`src/views/ModelsView.svelte`、`src/views/ObservabilityView.svelte`、`src/views/SettingsView.svelte`、`src/styles/components.css`
- Modify: `src/App.svelte`
- Test: `tests/views/*.svelte.test.ts`（5 个）、`tests/components/*.svelte.test.ts`（4 个）

**Interfaces:**
- Consumes: Task 3 域函数与 Task 4 stores；Rust 36 条命令。
- Produces: 完整可交互 UI；`App.svelte` 组合 `LeftRail` + `TopCommandBar` + 5 个 view + `ToastStack` + `ConfirmModal` + `ErrorOverlay` + `UpdateModal` + `OAuthDrawer` + `ModelEditModal`。

- [ ] **Step 1: 写失败组件测试**

`tests/components/TopCommandBar.svelte.test.ts`：服务离线时「启动」可用、「停止」与「重启」禁用；`proxy_start` 在途时三按钮全部禁用，且 `proxy_start` 返回后直到 `checkHealth()` 完成前「启动」保持禁用；「测试连通性」离线时禁用。
`tests/components/OAuthDrawer.svelte.test.ts`：`auth_begin` 在途时点「取消」，陈旧响应返回后不得调用 `shell.open` 也不得启动轮询；上游挂起时 `auth_poll` 并发严格为 1；`{ code: 0, data: {...} }` 后停止轮询并关闭抽屉。
`tests/views/AccountsView.svelte.test.ts`：① `state.running === false` 时签到按钮禁用且 title 含「反代」或「启动」，点击不得触发 `proxy_checkin_claim`；② `accounts_list` reject 时渲染错误卡与重试按钮，不得渲染「未登录」空态；③ 轮换策略 `change` 只做纯 UI 渲染（不调 `get_app_settings`）；④ 保存后回读校验并展示 `config_source`；⑤ 展示 `rotation.soonest_expire_day`（临期）、`fallbacks`（降级）、`server.protocols` / `server.maxBodyMb`。
`tests/views/ModelsView.svelte.test.ts`：模型 ID 点击走 `copyToClipboard`；`model_save_config` 载荷只含 `modelId` 与 `reasoningEffort`（绝不含 `contextWindow`）；`availability === 'unavailable'` 的模型带「需授权」标签；标签筛选项 `tabindex="0"` 且 `role="button"`、`Space`/`Enter` 可触发。
`tests/views/ObservabilityView.svelte.test.ts`：① 用量范围切换先用缓存重绘再后台刷新，且过期响应被 seq 丢弃；② `usage_events` 载荷键名为 camelCase；③ 日志上滑时 `aria-pressed="false"` 且写入后 `scrollTop` 不被重置；④ 清空日志需经确认弹窗，取消则不调 `proxy_clear_logs`；⑤ 快照列表失败时不得提示「快照已刷新」；⑥ `snapshot_replay` 载荷键名为 `apiKey`。
`tests/views/SettingsView.svelte.test.ts`：端口输入 `99999` 被拒并保持旧值；未设 API Key 时开启 LAN 访问被阻止；API Key 由 `crypto.getRandomValues` 生成 32 位十六进制且源码中不得出现 `Math.random()`；「模型清单模式」说明文案不含「需重启」；高级运行时提示同时包含「环境变量」与「重启」。
`tests/views/OverviewView.svelte.test.ts`：端点卡不得硬编码「OpenAI 兼容」，协议徽章随 `server.protocols` 渲染；`proxy_test_chat` 载荷含 `protocol`；三协议端点 URL 端口随 `state.port` 联动。
`tests/components/LeftRail.svelte.test.ts`：切换工作区写入 `sessionStorage['workbuddy2api.tab']`；旧值 `'oauth'` / `'logs'` / `'usage'` / `'debug'` / `'agents'` 能映射到新工作区与子标签。

- [ ] **Step 2: 运行测试确认失败**

Run: `npx vitest run tests/views tests/components`
Expected: FAIL

- [ ] **Step 3: 实现壳体与样式**

`App.svelte`：
```svelte
<script lang="ts">
  import LeftRail from './components/LeftRail.svelte';
  import TopCommandBar from './components/TopCommandBar.svelte';
  import ToastStack from './components/ToastStack.svelte';
  import ConfirmModal from './components/ConfirmModal.svelte';
  import ErrorOverlay from './components/ErrorOverlay.svelte';
  import UpdateModal from './components/UpdateModal.svelte';
  import OAuthDrawer from './components/OAuthDrawer.svelte';
  import ModelEditModal from './components/ModelEditModal.svelte';
  import { app } from './lib/stores/app.svelte';
  import { onMount } from 'svelte';
  onMount(() => { app.boot(); });
</script>
<div class="app-shell">
  <LeftRail />
  <div class="app-main">
    <TopCommandBar />
    <div class="app-body">
      {#if app.workspace === 'overview'}<OverviewView />{:else if ... }
    </div>
  </div>
  <ToastStack /><ConfirmModal /><ErrorOverlay /><UpdateModal /><OAuthDrawer /><ModelEditModal />
</div>
```
`src/styles/components.css`：按钮（primary / secondary / danger / ghost / sm）、徽章、卡片、表格、开关（`opacity: 0` 视觉隐藏，禁止 `display: none`）、分段标签、抽屉、模态、Toast、进度条、日志终端（固定 `#0b0d11` / `#151821`）、`.log-console-hint`（固定色且对比度 `≥ 4.5:1`）。

- [ ] **Step 4: 实现 5 个工作区与 4 个组件**

按 spec 第 4.2 节逐视图实现，所有 IPC 调用通过 `invokeTauri` 并使用 Task 3/4 的类型；所有动态文本使用 `{expr}`（禁用 `{@html}`）；日志终端保留固定深色底与滚动几何测量逻辑（写入前测 `scrollHeight - scrollTop - clientHeight < 8`）。

- [ ] **Step 5: 运行测试确认通过**

Run: `npm run check && npx vitest run`
Expected: `svelte-check` 0 error；组件测试全绿

- [ ] **Step 6: 变异验证**

改坏四处确认变红后改回：① 顶栏去掉 `lifecyclePending` 门控；② OAuth 取消后不校验 `pollGen`；③ 签到按钮忽略 `state.running`；④ `snapshot_replay` 载荷改成 `api_key`。

- [ ] **Step 7: 提交**

```bash
git add src/components src/views src/styles src/App.svelte tests/views tests/components
git commit -m "重构: 实现五大工作区与全局组件并补齐组件测试"
```

---

## Task 6: 契约测试迁移与脚本同步

**Files:**
- Modify: `tests/test_frontend_capability_parity.test.js`、`tests/test_ipc_contract_and_csp.test.js`、`tests/test_text_contrast_contract.test.js`、`tests/test_frontend_defensive_contracts.test.js`、`tests/test_frontend_defensive_behavior.test.js`、`tests/test_audit_frontend_fixes.test.js`、`tests/test_checkin_proxy_gate.test.js`、`tests/test_models_multiplier_sort.test.js`、`tests/test_model_tags_and_dynamic_billing.test.js`、`tests/test_accounts_p0.test.js`、`tests/test_api_key_management.test.js`、`tests/test_app_update_contract.test.js`、`tests/test_debug_settings_contract.test.js`、`tests/test_frontend_ux_round2.test.js`、`tests/test_hermes_detection_contract.test.js`、`tests/test_hermes_manual_guide.test.js`、`tests/test_multi_account_rotation.test.js`、`tests/test_rate_limit_attribution_frontend.test.js`、`tests/test_settings_dirty_merge.test.js`、`tests/test_settings_payload_contract.test.js`、`tests/test_settings_save_chain.test.js`、`tests/test_usage_events_frontend.test.js`
- Delete: `tests/helpers/dom-stub.mjs`（不再需要）、`src/*.js` 旧模块、`src/style.css`
- Modify: `scripts/app-update/windows.ps1`（`$frontendInputsChanged` 正则）、`AGENTS.md`（前端章节）
- Test: 上述全部 + 新增 `tests/test_dist_csp_contract.test.js`

**Interfaces:**
- Consumes: Task 2–5 的产物。
- Produces: `npm test` 全绿且覆盖原有全部防线；`windows.ps1` 能识别新前端输入文件。

- [ ] **Step 1: 写失败测试（构建产物 CSP 契约 + 新前端输入识别）**

新增 `tests/test_dist_csp_contract.test.js`（node --test）：若 `dist/index.html` 存在则断言其中无内联 `<script>` 内容、无内联事件属性、无 `onclick=` 形式的 HTML 属性；并断言 `src/**/*.svelte` 中不出现 `{@html`。
修改 `tests/test_app_update_contract.test.js` 增加断言：`scripts/app-update/windows.ps1` 的 `$frontendInputsChanged` 正则必须同时匹配 `src/`、`index.html`、`vite.config.js`、`package.json`、`package-lock.json`、`tsconfig.json`、`svelte.config.js`、`vitest.config.ts`。

- [ ] **Step 2: 运行测试确认失败**

Run: `npm run build && npm test`
Expected: 新增/修改的契约 FAIL

- [ ] **Step 3: 迁移源码扫描型契约为行为/结构契约**

对每个受影响的 `tests/*.test.js`：
- 把「扫描 `index.html` / `src/*.js` / `src/style.css` 具体字符串」改为「扫描 `src/**/*.svelte` + `src/**/*.ts` 的等价约束」或「调用真实模块断言行为」（Task 3–5 已覆盖的行为直接删除重复断言，保留跨层断言）。
- 保留并更新这些跨层断言：Rust `AppConfig` 字段 ↔ `buildSettingsPayload` 全覆盖；`proxy.rs` hourly 桶字段 ↔ `summarizeClipped` 消费字段；`update.rs` `failureKind` 字面量 ↔ `FAILURE_HINTS` 全覆盖；`billing.rs` `ModelBadge`/`badges` ↔ 模型徽章渲染；`converter.py` `/api/checkin/status` ↔ 前端签到；`agents.rs` `hermes_proxy_base_url` snake_case ↔ 前端读取。
- `tests/test_text_contrast_contract.test.js` 改为读取 `src/styles/tokens.css`，背景真值断言更新为新色板（dark `--bg-card`、light `--bg-sidebar`），其余对比度与层级断言逻辑不变。
- `tests/test_hermes_manual_guide.test.js` 保持「禁止一键配置/移除 Hermes」断言，扫描目标改为 `src/views/ModelsView.svelte` 与 `src/components/**`。

- [ ] **Step 4: 删除旧前端与 DOM 桩**

```bash
git rm -q src/accounts.js src/agents.js src/commit-changelog.js src/debug.js src/error-handler.js src/logs.js src/main.js src/models.js src/oauth.js src/service.js src/settings.js src/state.js src/tabs.js src/update-check.js src/usage.js src/utils.js src/style.css tests/helpers/dom-stub.mjs
```
删除后 `git grep -n "src/.*\.js" tests/` 必须为空（除 `vite.config.js`）。

- [ ] **Step 5: 同步更新脚本与文档**

`scripts/app-update/windows.ps1` 第 842 行正则改为：
```powershell
if ($file -match '^(src/|index\.html$|vite\.config\.js$|package\.json$|package-lock\.json$|tsconfig\.json$|svelte\.config\.js$|vitest\.config\.ts$)') {
```
`AGENTS.md`：把「桌面前端」章节改为 Svelte 5 + TS 目录结构说明与新的测试基线数字；补记 `HideToTray` 现在销毁 WebView、托盘会重建窗口、首次启动门控 `claim_initial_startup` 的语义。

- [ ] **Step 6: 运行全量前端验证**

Run: `npm run check && npm run build && npm test`
Expected: 全绿（`node --test` + `vitest run`），`dist/assets/index-*.js` 存在且 `dist/index.html` 无内联脚本。

- [ ] **Step 7: 提交**

```bash
git add -A
git commit -m "重构: 迁移前端契约测试至 Svelte 架构并同步更新脚本与文档"
```

---

## Task 7: 全量本地验证与交付

**Files:** 无新增（仅验证与收尾）

**Interfaces:** 无

- [ ] **Step 1: 前端全量**

Run: `npm run check && npm run build && npm test`
Expected: 0 error / 0 fail

- [ ] **Step 2: Rust 全量**

Run: `cd src-tauri && cargo test --locked --quiet`
Expected: 全绿（含 Task 1 新增 4 条）

- [ ] **Step 3: Python 全量（含隔离运行器）**

Run: `./.venv/Scripts/python.exe -m pytest tests/ -q && ./.venv/Scripts/python.exe tests/run_isolated_tests.py`
Expected: 全绿（922 基线不变）

- [ ] **Step 4: 构建产物真伪校验**

Run: `npm run build && python scripts/verify_build_artifact.py`（若脚本要求 exe 存在则跳过该步，仅记录 `dist/assets/index-*.js` 存在性）
Expected: `dist/assets/index-*.js` 存在；`dist/index.html` 资源全相对路径

- [ ] **Step 5: LF/CRLF 双检出验证**

Run: 在 `git config core.autocrlf false` 的临时 clone（或 `git stash` 后 `git checkout -- .` 风险过高时改为 `git -c core.autocrlf=false ls-files | xargs` 校验）下重跑 `npm test` 与 `pytest`
Expected: 两档全绿

- [ ] **Step 6: 清理临时产物并通知**

删除 `%LOCALAPPDATA%\hermes\cache\scratch` 下本次产生的临时探针；确认仓库内无 `.bak`/临时脚本残留（`git status --short` 只含预期文件）。
最终向用户报告：改动清单、验证证据、以及「可以构建了」（由用户执行 `npm run tauri build`）。

---

## Self-Review 记录

- **Spec 覆盖**：spec 第 4 节 5 工作区 → Task 5；第 5 节 Token → Task 2；第 6 节 Rust 生命周期 → Task 1；第 7 节目录 → Task 2–5；第 8 节测试迁移 → Task 6；Review Focus 7 条均已在 Task 1/4/5/6 的步骤中落为具体测试。
- **类型一致性**：`claim_initial_startup`（Task 1）↔ `app.boot()`（Task 4）；`invokeTauri` / `createSeq` / `createSingleFlight` / 域函数签名在 Task 3 定义、Task 4/5 消费，命名一致。
- **比例**：本计划只固定接口、测试断言与命令，不预写组件实现体。
