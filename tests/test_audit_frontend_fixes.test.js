/**
 * 前端审计修复契约测试（P1/P2 竞态、按钮门控、字符串替换与刷新误报）
 *
 * 对应运行时交互测试分布于：
 *   - tests/stores/app.test.ts（启停互斥与 checkHealth 收口、stopProxy 作废陈旧健康检查）
 *   - tests/components/OAuthDrawer.svelte.test.ts（auth_begin 取消防重入、auth_poll 并发恒为 1 与终态停轮询）
 *   - tests/views/ObservabilityView.svelte.test.ts（snapshots_list 失败不误报「快照已刷新」）
 *   - tests/domain/agents-snippets.test.ts（含 $& / $$ 的密钥不触发正则替换展开）
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');

test('app store: 启动期间按钮互斥禁用，proxy_start 返回后在 checkHealth 收口前不得提前回亮', () => {
  const appStore = read('src/lib/stores/app.svelte.ts');
  const topBar = read('src/components/TopCommandBar.svelte');
  const overview = read('src/views/OverviewView.svelte');
  const appTest = read('tests/stores/app.test.ts');

  assert.ok(
    appStore.includes('awaitingPostActionHealth') &&
      /canStart\s*\(\)\s*(?::\s*boolean\s*)?\{\s*return\s+!running\s*&&\s*!lifecyclePending\s*&&\s*!awaitingPostActionHealth;/.test(appStore),
    'app.svelte.ts 必须同时受 running / lifecyclePending / awaitingPostActionHealth 门控 canStart'
  );
  assert.ok(
    overview.includes('disabled={!app.running || testRunning}') && topBar.includes('disabled={!app.canStart}'),
    'OverviewView 连通性测试与 TopCommandBar 启动按钮必须绑定门控状态'
  );
  assert.ok(
    appTest.includes('startProxy 期间三按钮互斥禁用'),
    'Vitest app.test.ts 必须覆盖 startProxy 门控收口测试'
  );
});

test('OAuthDrawer: auth_begin 在途取消后陈旧响应不得打开浏览器或启动轮询', () => {
  const drawer = read('src/components/OAuthDrawer.svelte');
  const drawerTest = read('tests/components/OAuthDrawer.svelte.test.ts');

  const beginFn = drawer.slice(drawer.indexOf('async function startOAuth'), drawer.indexOf('function cancelOAuth'));
  assert.ok(
    /const\s+gen\s*=\s*\+\+pollGen/.test(beginFn) &&
      (beginFn.match(/if\s*\(\s*gen\s*!==\s*pollGen\s*\)/g) || []).length >= 2,
    'startOAuth 必须在 await 前后校验 pollGen 代次'
  );
  assert.ok(
    drawerTest.includes('auth_begin 在途时点击取消'),
    'Vitest OAuthDrawer.svelte.test.ts 必须覆盖在途取消不拉起浏览器测试'
  );
});

test('ObservabilityView: #btn-refresh-debug 在 snapshots_list 失败时不得误报「快照已刷新」', () => {
  const obsView = read('src/views/ObservabilityView.svelte');
  const obsTest = read('tests/views/ObservabilityView.svelte.test.ts');

  const snapFn = obsView.slice(obsView.indexOf('async function loadSnapshots'), obsView.indexOf('async function clearSnapshots'));
  assert.ok(
    snapFn.indexOf("toast.push('快照列表已刷新'") > -1 &&
      snapFn.indexOf('} catch (err) {') > snapFn.indexOf("toast.push('快照列表已刷新'"),
    '成功提示必须位于 try 块内、catch 之前，失败时走 error toast 而不谎报已刷新'
  );
  assert.ok(
    obsTest.includes('快照刷新失败') || obsTest.includes('快照已刷新'),
    'Vitest ObservabilityView.svelte.test.ts 必须覆盖 snapshots_list 失败不误报测试'
  );
});

test('agents-snippets: patchHermesYamlApiKey 使用函数替换确保含 $& / $$ 密钥不展开', () => {
  const snippetsTs = read('src/lib/domain/agents-snippets.ts');
  const snippetsTest = read('tests/domain/agents-snippets.test.ts');

  assert.ok(
    /\.replace\([^)]+,\s*\(\)\s*=>/.test(snippetsTs),
    'patchHermesYamlApiKey 必须使用函数替换，防止 String.replace 将 $& / $$ 展开'
  );
  assert.ok(
    snippetsTest.includes('sk-$&-$$-literal'),
    'Vitest agents-snippets.test.ts 必须验证含 $& / $$ 的字面量密钥输出'
  );
});
