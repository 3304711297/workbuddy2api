import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const ACCOUNTS_JS = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'AccountsView.svelte'), 'utf-8');

test('A AccountsView 账号列表不得将冷却提示硬绑定到 is_active', () => {
  assert.ok(
    !ACCOUNTS_JS.includes('${a.is_active ? coolingTip : \'\'}') &&
      ACCOUNTS_JS.includes('(c) => c.uid === acc.uid'),
    'AccountsView 必须按 uid 过滤 accountCooldowns 展示每账号独立冷却徽标'
  );
});

test('B AccountsView 必须支持账号级冷却状态判定 (uid 级别归因)', () => {
  assert.ok(
    ACCOUNTS_JS.includes('isActiveAccountLimited') && ACCOUNTS_JS.includes('accountCooldowns'),
    'AccountsView 必须消费后端返回的 isActiveAccountLimited 与 accountCooldowns 字段进行账号隔离'
  );
});

test('C AccountsView 在备用账号冷却而当前活跃账号正常时，体现「备用账号避让」而非误报当前受限', () => {
  assert.ok(
    ACCOUNTS_JS.includes('备用账号避让'),
    '当当前账号正常但备用账号被限时，应体现「备用账号避让」，避免误报当前活跃账号触发限流'
  );
});
