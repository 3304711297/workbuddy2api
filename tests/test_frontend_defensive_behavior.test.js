/**
 * 前端防御机制行为覆盖契约测试
 *
 * 原生 DOM 桩行为测试已整体迁移至 Vitest + @testing-library/svelte 真组件/Store 运行时测试
 * （`npm test` 串联执行 `node --test` 与 `vitest run`）：
 *   - OAuth 轮询在途守卫与终态作废：tests/components/OAuthDrawer.svelte.test.ts
 *   - 陈旧健康检查响应丢弃与重启按钮门控：tests/stores/app.test.ts + tests/components/TopCommandBar.svelte.test.ts
 *   - 日志贴底跟随、上滚暂停自动滚动与清空二次确认：tests/views/ObservabilityView.svelte.test.ts
 *   - openExternal 协议白名单与 noopener：tests/domain/open-external.test.ts
 *   - 工作区记忆（sessionStorage）与旧版 Tab 映射：tests/components/LeftRail.svelte.test.ts + tests/stores/app.test.ts
 *
 * 本文件锁定上述行为测试在 Vitest 套件中真实存在，防止被误删或跳过。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');

function assertActiveVitestCase(src, needle, what) {
  assert.ok(src.includes(needle), `Vitest 套件缺失行为测试：${what}`);
  assert.ok(!src.includes('test.skip(') && !src.includes('describe.skip('), `${what} 所在测试文件不得跳过用例`);
}

test('auth_poll 并发守卫与终态停止轮询由 OAuthDrawer Vitest 覆盖', () => {
  const src = read('tests/components/OAuthDrawer.svelte.test.ts');
  assertActiveVitestCase(
    src,
    '上游 auth_poll 挂起时并发严格为 1；成功后停止轮询、关闭抽屉并通知刷新',
    'auth_poll 单飞与终态作废'
  );
  assert.ok(
    src.includes('expect(pollCalls).toBe(1)') && src.includes('advanceTimersByTimeAsync(6000)'),
    'OAuthDrawer 行为测试必须实际推进定时器验证并发为 1 且终态无后续轮询'
  );
});

test('陈旧健康检查丢弃与停止态重启禁用由 app + TopCommandBar Vitest 覆盖', () => {
  const appTest = read('tests/stores/app.test.ts');
  const topTest = read('tests/components/TopCommandBar.svelte.test.ts');
  assertActiveVitestCase(appTest, 'stopProxy 作废在途的陈旧 checkHealth 响应', 'checkHealth 陈旧响应丢弃');
  assert.ok(
    appTest.includes('expect(app.running).toBe(false)') &&
      appTest.includes('expect(app.canRestart).toBe(false)'),
    'app.test.ts 必须断言停止后 canRestart 为 false 且不被陈旧 ok 覆盖'
  );
  assertActiveVitestCase(topTest, '离线时仅启用启动按钮', 'TopCommandBar 按钮门控');
  assert.ok(
    topTest.includes('expect(restartBtn).toBeDisabled()'),
    'TopCommandBar.svelte.test.ts 必须断言离线时重启按钮禁用'
  );
});

test('日志上滚不跳底、贴底自动跟随与清空二次确认由 ObservabilityView Vitest 覆盖', () => {
  const obsTest = read('tests/views/ObservabilityView.svelte.test.ts');
  assertActiveVitestCase(obsTest, '日志滚动测量', '日志上滚暂停自动滚动与清空二次确认');
  assertActiveVitestCase(obsTest, '日志贴底保持自动跟随', '日志贴底跟随与空图清理');
  assert.ok(
    obsTest.includes("toBe('false')") &&
      obsTest.includes('expect(pre.scrollTop).toBe(100)') &&
      obsTest.includes('expect(pre.scrollTop).toBe(600)') &&
      obsTest.includes("not.toHaveBeenCalledWith('proxy_clear_logs'"),
    'ObservabilityView.svelte.test.ts 必须验证 scrollTop 保持与取消清空不调用后端'
  );
});

test('openExternal 协议白名单与 noopener 由 domain/open-external Vitest 覆盖', () => {
  const extTest = read('tests/domain/open-external.test.ts');
  assertActiveVitestCase(extTest, '拒绝 javascript: / file: / data: 等危险协议', 'openExternal 协议拦截');
  assert.ok(
    extTest.includes("'noopener,noreferrer'") && extTest.includes('https://copilot.tencent.com/login'),
    'open-external.test.ts 必须同时验证危险协议拦截与合法链接 noopener 兜底'
  );
});

test('工作区切换写入 sessionStorage 由 LeftRail + app Vitest 覆盖', () => {
  const railTest = read('tests/components/LeftRail.svelte.test.ts');
  const appTest = read('tests/stores/app.test.ts');
  assertActiveVitestCase(railTest, '切换工作区写入 sessionStorage["workbuddy2api.tab"]', 'LeftRail sessionStorage 写入');
  assertActiveVitestCase(appTest, '工作区切换写入 sessionStorage', 'app store sessionStorage 往返恢复');
});
