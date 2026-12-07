/**
 * 每日签到按钮反代服务门控契约测试
 *
 * 需求：未启动反代服务前（app.running === false），签到按钮必须处于禁用状态，
 * 不可点击；反代启动后才恢复可用并同步当日签到状态；反代停止后再次禁用。
 * 运行时 DOM 交互与点击触发在 tests/views/AccountsView.svelte.test.ts 中验证。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const ACCOUNTS_SVELTE = fs.readFileSync(path.join(ROOT, 'src', 'views', 'AccountsView.svelte'), 'utf8');
const APP_STORE = fs.readFileSync(path.join(ROOT, 'src', 'lib', 'stores', 'app.svelte.ts'), 'utf8');
const ACCOUNTS_VITEST = fs.readFileSync(
  path.join(ROOT, 'tests', 'views', 'AccountsView.svelte.test.ts'),
  'utf8'
);

test('签到按钮受 !app.running 派生门控并在点击函数头部早退保护', () => {
  assert.ok(
    /const\s+checkinDisabled\s*=\s*\$derived\([\s\S]*!app\.running[\s\S]*checkinPending[\s\S]*checkedInToday/.test(
      ACCOUNTS_SVELTE
    ),
    'AccountsView.svelte 必须由 !app.running / checkinPending / checkedInToday 派生 checkinDisabled'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('id="btn-daily-checkin"') &&
      ACCOUNTS_SVELTE.includes('disabled={checkinDisabled}') &&
      ACCOUNTS_SVELTE.includes('title={checkinTitle}'),
    'AccountsView.svelte 中 #btn-daily-checkin 必须绑定 disabled={checkinDisabled} 与 title={checkinTitle}'
  );
  assert.ok(
    /if\s*\(\s*!app\.running\s*\)\s*return\s+['"][^'"]*启动反代/.test(ACCOUNTS_SVELTE),
    'checkinTitle 必须在 !app.running 时提示先启动反代服务'
  );
  const claimFn = ACCOUNTS_SVELTE.slice(ACCOUNTS_SVELTE.indexOf('async function claimDailyCheckin'));
  assert.ok(
    /if\s*\(\s*checkinDisabled\s*\)\s*return;/.test(claimFn.slice(0, 200)),
    'claimDailyCheckin 头部必须检查 checkinDisabled 并直接早退'
  );
});

test('未启动反代时不请求 proxy_checkin_status；服务上线后联动同步并在离线时复位', () => {
  const syncFn = ACCOUNTS_SVELTE.slice(
    ACCOUNTS_SVELTE.indexOf('async function refreshCheckinStatus'),
    ACCOUNTS_SVELTE.indexOf('async function loadAll')
  );
  assert.ok(
    /if\s*\(\s*!app\.running\s*\)\s*return;/.test(syncFn),
    'refreshCheckinStatus 在 !app.running 时不得调用 proxy_checkin_status'
  );
  assert.ok(
    syncFn.includes("invokeTauri<CheckinStatusResult>('proxy_checkin_status'"),
    'refreshCheckinStatus 必须调用 proxy_checkin_status'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('unsubStatus = app.onServiceStatusChange((isRunning) =>') &&
      /if\s*\(\s*isRunning\s*\)\s*\{[\s\S]*refreshCheckinStatus\(\)/.test(ACCOUNTS_SVELTE) &&
      /checkedInToday\s*=\s*false/.test(ACCOUNTS_SVELTE),
    'AccountsView 必须订阅 app.onServiceStatusChange，上线刷新状态、离线清除当日缓存态'
  );
  assert.ok(
    APP_STORE.includes('onServiceStatusChange(') &&
      APP_STORE.includes('statusListeners'),
    'app.svelte.ts 必须实现 onServiceStatusChange 广播机制'
  );
});

test('签到完成后 checkedInToday 置为 true 使按钮保持禁用，finally 仅复位 checkinPending', () => {
  const claimFn = ACCOUNTS_SVELTE.slice(
    ACCOUNTS_SVELTE.indexOf('async function claimDailyCheckin'),
    ACCOUNTS_SVELTE.indexOf('async function refreshToken')
  );
  assert.ok(
    /checkedInToday\s*=\s*true/.test(claimFn) &&
      /finally\s*\{\s*checkinPending\s*=\s*false;/.test(claimFn),
    'claimDailyCheckin 成功后必须保持 checkedInToday = true，且 finally 仅复位 checkinPending'
  );
  assert.ok(
    ACCOUNTS_VITEST.includes('反代上线后签到按钮自动解锁并在签到完成后锁定为今日已签到'),
    'Vitest 套件必须包含实时渲染的签到门控解锁与锁定测试'
  );
});
