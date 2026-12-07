/**
 * 前端防御机制契约测试
 *
 * 锁定跨组件/跨 Store 的结构性防御关系（请求序号赋值与比较配对、在途守卫置位/复位、
 * 外链白名单、剪贴板失败检测、A11y 视觉隐藏与焦点样式、错误态隔离等）。
 * 注意：剥除注释后校验结构关系，防止说明性注释污染断言。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const ROOT = path.resolve(__dirname, '..');
const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf-8');

/** 剥注释：说明性注释会引用被否决的写法，污染结构性断言 */
const stripComments = (src) =>
  src
    .replace(/\/\*[\s\S]*?\*\//g, '')
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/^[ \t]*\/\/[^\n]*$/gm, '')
    .replace(/([^:])\/\/[^\n]*/g, '$1');

const TAURI_TS = stripComments(read('src/lib/api/tauri.ts'));
const GUARDS_TS = stripComments(read('src/lib/domain/guards.ts'));
const OPEN_EXT_TS = stripComments(read('src/lib/domain/open-external.ts'));
const APP_STORE = stripComments(read('src/lib/stores/app.svelte.ts'));
const SETTINGS_STORE = stripComments(read('src/lib/stores/settings.svelte.ts'));
const UPDATE_STORE = stripComments(read('src/lib/stores/update.svelte.ts'));
const ACCOUNTS = stripComments(read('src/views/AccountsView.svelte'));
const OVERVIEW = stripComments(read('src/views/OverviewView.svelte'));
const MODELS = stripComments(read('src/views/ModelsView.svelte'));
const OBS = stripComments(read('src/views/ObservabilityView.svelte'));
const OAUTH = stripComments(read('src/components/OAuthDrawer.svelte'));
const TOP_BAR = stripComments(read('src/components/TopCommandBar.svelte'));
const LEFT_RAIL = stripComments(read('src/components/LeftRail.svelte'));
const UPDATE_MODAL = stripComments(read('src/components/UpdateModal.svelte'));
const CSS = stripComments(read('src/styles/components.css'));

/**
 * 断言 createSeq 配对（next() 取值 + isCurrent() 校验）。
 */
function assertCreateSeqPair(src, seqVar, what) {
  assert.ok(
    new RegExp(`const\\s+${seqVar}\\s*=\\s*createSeq\\(\\)`).test(src) &&
      new RegExp(`${seqVar}\\.next\\(\\)`).test(src),
    `${what}：缺少 ${seqVar} = createSeq() 或 ${seqVar}.next()`
  );
  assert.ok(
    new RegExp(`${seqVar}\\.isCurrent\\(`).test(src),
    `${what}：${seqVar} 从未参与 isCurrent 校验 —— 只声明不校验等于没做防竞态`
  );
}

/** 断言存在「先置位 true、后置回 false」的在途守卫（只置位不复位会永久停摆） */
function assertInFlightGuard(src, what) {
  assert.ok(
    /[A-Za-z_]*[Pp]ending\s*=\s*true|[A-Za-z_]*[Ii]n[Ff]light\s*=\s*true/.test(src),
    `${what}：缺少在途置位（并发请求会叠加）`
  );
  assert.ok(
    /[A-Za-z_]*[Pp]ending\s*=\s*false|[A-Za-z_]*[Ii]n[Ff]light\s*=\s*false/.test(src),
    `${what}：在途标志未复位（一次失败后机制会永久停摆）`
  );
}

// ---------------------------------------------------------------------------
// 请求序号防竞态
// ---------------------------------------------------------------------------

test('guards.ts 的 createSeq 真正实现递增与相等校验', () => {
  assert.ok(/seq\s*\+=\s*1/.test(GUARDS_TS), 'createSeq 缺少序号自增');
  assert.ok(/return\s+token\s*===\s*seq/.test(GUARDS_TS), 'createSeq 缺少 isCurrent 等值校验');
});

test('并发加载模块各自持有「next() + isCurrent()」配对的请求序号', () => {
  assertCreateSeqPair(APP_STORE, 'healthSeq', 'app.svelte.ts 健康检查');
  assertCreateSeqPair(ACCOUNTS, 'loadSeq', 'AccountsView.svelte 账号数据');
  assertCreateSeqPair(OBS, 'snapshotsSeq', 'ObservabilityView.svelte 快照列表');
  assertCreateSeqPair(OBS, 'usageSeq', 'ObservabilityView.svelte 用量汇总');
  assertCreateSeqPair(OBS, 'eventsSeq', 'ObservabilityView.svelte 用量明细');
});

test('健康轮询：在途守卫 + 隐藏停表 + 可见重起（三者缺一都会退化）', () => {
  assertInFlightGuard(APP_STORE, 'app.svelte.ts 健康轮询');
  assert.ok(/visibilitychange/.test(APP_STORE), 'app.svelte.ts 未处理 visibilitychange（隐藏后仍 7×24 轮询）');
  assert.ok(/clearInterval\s*\(\s*healthPollTimer\s*\)/.test(APP_STORE), '隐藏时未清理轮询定时器');
  assert.ok(/startTimer\s*\(\)/.test(APP_STORE), '可见时未重新起表（隐藏一次后轮询永久停摆）');
});

test('看板运行架构由状态写活值，不再依赖硬编码占位', () => {
  assert.ok(
    OVERVIEW.includes('app.runtimeModeLabel') && APP_STORE.includes('runtimeModeLabel'),
    'OverviewView 未消费 app.runtimeModeLabel 动态运行架构标签'
  );
});

// ---------------------------------------------------------------------------
// 服务启停按钮门控
// ---------------------------------------------------------------------------

test('服务控制按钮按运行状态门控（停止态下「重启」不可点）', () => {
  assert.ok(
    /canRestart\s*\(\)\s*(?::\s*boolean\s*)?\{\s*return\s+running\s*&&\s*!lifecyclePending/.test(APP_STORE),
    'app.svelte.ts 中 canRestart 必须在 !running 时返回 false'
  );
  assert.ok(
    /id="btn-restart"[\s\S]*disabled=\{!app\.canRestart\}/.test(TOP_BAR),
    'TopCommandBar.svelte 未将 #btn-restart 绑定 disabled={!app.canRestart}'
  );
});

// ---------------------------------------------------------------------------
// OAuth 轮询重入（成功分支会写盘 + 切活跃账号，风险最高）
// ---------------------------------------------------------------------------

test('auth_poll 轮询有「在途守卫 + 终态作废」双重防护', () => {
  assertInFlightGuard(OAUTH, 'OAuthDrawer.svelte 轮询');
  assert.ok(
    /\+{2}\w*[Gg]en|\w*[Gg]en\s*\+\+/.test(OAUTH) &&
      /[!=]==?\s*\w*[Gg]en|\w*[Gg]en\s*[!=]==?/.test(OAUTH),
    'OAuthDrawer.svelte 缺少轮询代次递增与校验配对'
  );
});

// ---------------------------------------------------------------------------
// 日志页
// ---------------------------------------------------------------------------

test('日志自动滚动：必须做贴底判断（不得无条件跳底），且提供可切换开关', () => {
  assert.ok(
    !/logPreEl\.scrollTop\s*=\s*logPreEl\.scrollHeight/.test(OBS) ||
      /if\s*\(\s*shouldFollow\s*&&\s*logPreEl\s*\)\s*\{\s*logPreEl\.scrollTop\s*=\s*logPreEl\.scrollHeight/.test(OBS),
    'ObservabilityView.svelte 的自动跳底必须受 shouldFollow 贴底状态门控'
  );
  assert.ok(
    /scrollHeight/.test(OBS) && /scrollTop/.test(OBS) && /clientHeight/.test(OBS),
    'ObservabilityView.svelte 缺少贴底几何判断（无法知道用户是否已上滚）'
  );
  assert.ok(
    OBS.includes('id="btn-toggle-autoscroll"') && OBS.includes('aria-pressed={autoScroll}'),
    'ObservabilityView.svelte 缺少 #btn-toggle-autoscroll 开关或 aria-pressed 状态同步'
  );
});

test('日志清空需二次确认（排障证据链不可误删）', () => {
  const i = OBS.indexOf('async function clearLogs');
  assert.ok(i > -1, 'ObservabilityView.svelte 缺少 clearLogs');
  const body = OBS.slice(i, i + 450);
  const askIdx = body.indexOf('confirm.ask');
  const invokeIdx = body.indexOf('proxy_clear_logs');
  assert.ok(askIdx > -1 && invokeIdx > askIdx, 'ObservabilityView.svelte「清空日志」缺少 confirm.ask 二次确认');
});

// ---------------------------------------------------------------------------
// 外链协议白名单（半可信上游可下发 auth_url）
// ---------------------------------------------------------------------------

test('openExternal 实施协议白名单、不抛错、window.open 带 noopener', () => {
  const i = OPEN_EXT_TS.indexOf('export async function openExternal');
  assert.ok(i > -1, 'open-external.ts 缺 openExternal');
  const fn = OPEN_EXT_TS.slice(i);
  assert.ok(/new URL\(/.test(fn), 'openExternal 未解析 URL（无协议校验）');
  assert.ok(
    /protocol\s*!==\s*['"]https?:['"]|protocol\s*!==\s*['"]http:['"]/.test(fn),
    'openExternal 未比对 http:/https: 白名单'
  );
  assert.ok(/return false/.test(fn), 'openExternal 未以 false 表示拒绝（调用方无法区分成败）');
  assert.ok(/noopener,noreferrer/.test(fn), 'window.open 兜底缺 noopener,noreferrer');
});

test('源码更新不依赖 GitHub Release；安装包必须给 Release 下载入口', () => {
  assert.ok(
    UPDATE_STORE.includes('release_url') && UPDATE_STORE.includes('!res.supported'),
    'update.svelte.ts 未消费 !res.supported 与 release_url：安装包用户缺少下载入口'
  );
  assert.ok(
    UPDATE_MODAL.includes('openExternal') &&
      UPDATE_MODAL.includes('updateStore.statusState.releaseUrl'),
    'UpdateModal.svelte 未复用 openExternal 打开 releaseUrl（绕过协议白名单会增加钓鱼风险）'
  );
  assert.ok(
    !/__TAURI__[^\n]*shell[^\n]*\.open/.test(UPDATE_STORE) &&
      !/__TAURI__[^\n]*shell[^\n]*\.open/.test(UPDATE_MODAL),
    '更新模块仍直接调 shell.open，绕过应用层校验'
  );
  assert.ok(UPDATE_STORE.includes('apply_app_update'), 'update.svelte.ts 未调用 apply_app_update');
  assert.ok(UPDATE_STORE.includes('check_app_update'), 'update.svelte.ts 未调用 check_app_update');
});

test('Mock invoke 不得把含密钥的实参打进控制台', () => {
  const i = TAURI_TS.indexOf('Mock Invoke');
  assert.ok(i > -1, 'src/lib/api/tauri.ts 缺 Mock Invoke 分支');
  const line = TAURI_TS.slice(i, TAURI_TS.indexOf('\n', i));
  assert.ok(!/\bargs\b/.test(line), 'Mock invoke 仍引用 args（dev/浏览器环境会输出 api_key 明文）');
});

// ---------------------------------------------------------------------------
// 设置写入安全
// ---------------------------------------------------------------------------

test('读盘失败必须中止保存，且必须早于 save_app_settings', () => {
  const failIdx = SETTINGS_STORE.indexOf('读取磁盘配置失败');
  assert.ok(failIdx > -1, 'settings.svelte.ts 读盘失败分支未给出中止提示');
  assert.ok(
    /return false/.test(SETTINGS_STORE.slice(failIdx, failIdx + 200)),
    'settings.svelte.ts 读盘失败分支未中止（会带着陈旧 cache 写盘）'
  );
  assert.ok(
    SETTINGS_STORE.indexOf('save_app_settings', failIdx) > failIdx,
    'settings.svelte.ts 读盘失败后仍走到 save_app_settings'
  );
});

test('自动拉起/启动按 proxy_start 返回值区分「已启动」与「已在运行」', () => {
  assert.ok(
    /already-running/.test(APP_STORE),
    'app.svelte.ts 未消费 proxy_start 的 already-running 返回值'
  );
});

// ---------------------------------------------------------------------------
// 模型页 / 剪贴板
// ---------------------------------------------------------------------------

test('剪贴板复制必须走 copyToClipboard（带失败检测），不得裸调 writeText', () => {
  assert.ok(/data-copy-model=/.test(MODELS), 'ModelsView.svelte 缺模型复制按钮');
  assert.ok(/copyToClipboard/.test(MODELS), 'ModelsView.svelte 未复用 copyToClipboard（无失败检测）');
  assert.ok(
    !/navigator\.clipboard\.writeText/.test(MODELS),
    'ModelsView.svelte 仍直接调 writeText：剪贴板被拒时仍可能误提示'
  );
});

test('云端同步失败须给出可辨识提示（不得谎报成功）', () => {
  assert.ok(
    /同步失败/.test(MODELS),
    'ModelsView.svelte 未对同步失败路径给出提示'
  );
});

test('可点击的非按钮元素必须键盘可达（下拉项）', () => {
  assert.ok(/tag-menu-item/.test(MODELS), 'ModelsView.svelte 未渲染标签筛选项');
  assert.ok(/tabindex="0"/.test(MODELS), 'ModelsView.svelte 下拉项缺 tabindex，键盘无法到达');
  assert.ok(/role="button"/.test(MODELS), 'ModelsView.svelte 可点击元素缺 role="button"');
  assert.ok(/onkeydown=/.test(MODELS), 'ModelsView.svelte 缺键盘事件处理');
  assert.ok(/preventDefault/.test(MODELS), 'ModelsView.svelte 键盘处理缺 preventDefault（Space 会滚动页面）');
});

// ---------------------------------------------------------------------------
// 可访问性样式（必须真在 CSS 里，不能只是注释里提到）
// ---------------------------------------------------------------------------

test('开关 input 必须视觉隐藏但可聚焦（display:none 会让键盘/读屏用户无法操作）', () => {
  const m = /\.switch input\s*\{([^}]*)\}/.exec(CSS);
  assert.ok(m, 'components.css 未找到 .switch input 规则');
  assert.ok(!/display\s*:\s*none/.test(m[1]), '.switch input 用 display:none 隐藏，键盘与读屏不可达');
  assert.ok(/opacity\s*:\s*0/.test(m[1]), '.switch input 未采用视觉隐藏（应 1px + opacity:0）');
  assert.ok(
    /\.switch input:focus-visible\s*\+\s*\.switch-track/.test(CSS),
    'components.css 缺少开关的 :focus-visible 焦点指示'
  );
});

test('按钮焦点环与徽章类定义齐备', () => {
  assert.ok(/\.btn:focus-visible/.test(CSS), 'components.css 缺 .btn:focus-visible，Tab 到按钮无可见焦点');
  for (const cls of ['.badge-ok', '.badge-warn']) {
    assert.ok(CSS.includes(cls), `components.css 缺少 ${cls} 定义（会渲染成裸文字）`);
  }
});

// ---------------------------------------------------------------------------
// 错误态与状态清理
// ---------------------------------------------------------------------------

test('账号列表读取失败必须渲染错误态，而非伪装成「尚未登录」', () => {
  assert.ok(
    /accRes\.status\s*===\s*['"]fulfilled['"]/.test(ACCOUNTS) && /accRes\.reason/.test(ACCOUNTS),
    'AccountsView.svelte 未区分「列表为空」与「读取失败」'
  );
});

test('活跃账号与限流状态在服务停止后必须被清空（不得残留「当前活跃」）', () => {
  assert.ok(
    /if\s*\(\s*!next\s*\)\s*\{\s*activeAccountName\s*=\s*['"]['"]/.test(APP_STORE),
    'app.svelte.ts 服务停止后未清空 activeAccountName'
  );
  assert.ok(
    /else\s*\{[\s\S]*rateLimit\s*=\s*null/.test(ACCOUNTS),
    'AccountsView.svelte 服务停止后未清空 rateLimit'
  );
});

// ---------------------------------------------------------------------------
// 用量图表
// ---------------------------------------------------------------------------

test('用量图表空数据分支不会渲染残留数据柱或时间标签', () => {
  const svgStart = OBS.indexOf('<svg class="usage-svg"');
  const svgEnd = OBS.indexOf('</svg>', svgStart);
  assert.ok(svgStart > -1 && svgEnd > svgStart, 'ObservabilityView.svelte 缺少 usage-svg');
  const svg = OBS.slice(svgStart, svgEnd);
  const emptyBranch = svg.slice(svg.indexOf('clippedBuckets.length === 0'), svg.indexOf('{:else}'));
  assert.ok(emptyBranch.includes('暂无数据'), '空数据分支缺少「暂无数据」占位');
  assert.ok(!emptyBranch.includes('<rect') && !emptyBranch.includes('fmtUsageHour'), '空数据分支不得包含数据柱或时间轴文本');
});

// ---------------------------------------------------------------------------
// 更新检查 / Tab 记忆
// ---------------------------------------------------------------------------

test('静默更新检查失败必须落可辨识状态并绑定到入口 title', () => {
  assert.ok(/检查失败/.test(UPDATE_STORE), 'update.svelte.ts 静默失败无信号，用户无法区分「从未检查」与「检查失败」');
  assert.ok(/entryTitle\s*=/.test(UPDATE_STORE), 'update.svelte.ts 失败态未落到 entryTitle');
  assert.ok(LEFT_RAIL.includes('title={updateStore.entryTitle}'), 'LeftRail.svelte 未绑定 entryTitle');
});

test('Tab / 工作区切换写入存储并在启动时恢复', () => {
  assert.ok(/sessionStorage/.test(APP_STORE), 'app.svelte.ts 未持久化当前工作区');
  assert.ok(/sessionStorage\.setItem/.test(APP_STORE), 'app.svelte.ts 缺写入调用');
  assert.ok(/sessionStorage\.getItem/.test(APP_STORE), 'app.svelte.ts 缺读取调用');
  assert.ok(/this\.restoreWorkspaceFromStorage\(\)/.test(APP_STORE), 'app.svelte.ts boot 时未调用 restoreWorkspaceFromStorage()');
});
