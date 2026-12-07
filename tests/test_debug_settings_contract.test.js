import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const SETTINGS_JS = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'stores', 'settings.svelte.ts'), 'utf-8');
const APP_STORE_JS = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'stores', 'app.svelte.ts'), 'utf-8');
const OBS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'ObservabilityView.svelte'), 'utf-8');

test('调试工作区：app.svelte.ts 映射 debug 子标签并在切换时自动加载快照', () => {
  assert.ok(APP_STORE_JS.includes("'debug'"), 'app.svelte.ts 缺少 debug 子视图映射');
  assert.ok(
    OBS_VIEW.includes("sub === 'debug'") && OBS_VIEW.includes('loadSnapshots'),
    'ObservabilityView.svelte 未在切换 debug 时加载快照'
  );
});

test('调试工作区：ObservabilityView 提供快照调试导航与 Master-Detail 面板', () => {
  assert.ok(OBS_VIEW.includes('快照调试'), 'ObservabilityView 缺少快照调试标签');
  assert.ok(OBS_VIEW.includes('master-detail'), 'ObservabilityView 缺少快照 Master-Detail 面板');
});

test('调试工作区：ObservabilityView 导出加载/重放/导出能力', () => {
  for (const fn of ['loadSnapshots', 'replaySelectedSnapshot', 'copyReplayCurl', 'clearSnapshots']) {
    assert.ok(OBS_VIEW.includes(fn), `ObservabilityView 缺少 ${fn}`);
  }
  assert.ok(OBS_VIEW.includes('snapshots_list'), 'ObservabilityView 未调用 snapshots_list');
  assert.ok(OBS_VIEW.includes('snapshot_replay'), 'ObservabilityView 未调用 snapshot_replay');
  const call = /invokeTauri(?:<[^>]+>)?\(\s*'snapshot_replay'\s*,\s*\{([^}]*)\}/.exec(OBS_VIEW);
  assert.ok(call, 'ObservabilityView 未找到 snapshot_replay 调用');
  assert.ok(/\bapiKey\b/.test(call[1]), 'snapshot_replay 载荷必须用 apiKey');
  assert.ok(!/\bapi_key\s*:/.test(call[1]), 'snapshot_replay 载荷不得使用 api_key');
});

test('快照开关进设置契约：DEFAULT_CONFIG 与 persist 脏合并覆盖', () => {
  const start = SETTINGS_JS.indexOf('export const DEFAULT_CONFIG');
  assert.ok(start > -1, '未找到 DEFAULT_CONFIG');
  const block = SETTINGS_JS.slice(start, SETTINGS_JS.indexOf('});', start));
  assert.ok(block.includes('snapshots:'), 'DEFAULT_CONFIG 漏 snapshots（会被整对象覆盖抹回默认）');
  assert.ok(block.includes('snapshots_keep:'), 'DEFAULT_CONFIG 漏 snapshots_keep');
  assert.ok(
    SETTINGS_JS.includes('this.buildSettingsPayload(patch, disk ?? {})'),
    'persist 必须以磁盘为 base 并仅覆写显式 patch 字段'
  );
});
