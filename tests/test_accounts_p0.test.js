import test from 'node:test';
import assert from 'node:assert';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const rootDir = path.resolve(__dirname, '..');

test('P0-3 AccountsView 不得引用或绑定 btn-refresh-usage，必须使用 btn-refresh-account-quota', () => {
  const accountsView = fs.readFileSync(path.join(rootDir, 'src', 'views', 'AccountsView.svelte'), 'utf-8');

  assert.strictEqual(
    accountsView.includes('btn-refresh-usage'),
    false,
    'AccountsView 中严禁出现 btn-refresh-usage（该 ID 专属 ObservabilityView 用量模块）'
  );

  assert.strictEqual(
    accountsView.includes('id="btn-refresh-account-quota"'),
    true,
    'AccountsView 必须使用唯一的 btn-refresh-account-quota'
  );
});

test('P0-3 ObservabilityView 用量统计模块保持拥有独立的 btn-refresh-usage', () => {
  const obsView = fs.readFileSync(path.join(rootDir, 'src', 'views', 'ObservabilityView.svelte'), 'utf-8');

  assert.strictEqual(
    obsView.includes('id="btn-refresh-usage"'),
    true,
    'ObservabilityView 用量统计模块必须保有独立的 btn-refresh-usage'
  );
});

test('B1 AccountsView 覆盖 nightFree、reqsToday 与 expired 状态呈现', () => {
  const accountsView = fs.readFileSync(path.join(rootDir, 'src', 'views', 'AccountsView.svelte'), 'utf-8');

  assert.strictEqual(
    accountsView.includes('nightFree'),
    true,
    'AccountsView 必须处理 nightFree 夜间免费标识'
  );
  assert.strictEqual(
    accountsView.includes('reqsToday'),
    true,
    'AccountsView 必须处理 reqsToday 今日统计字段'
  );
  assert.strictEqual(
    accountsView.includes('expired'),
    true,
    'AccountsView 必须处理 expired 恢复状态'
  );
});

