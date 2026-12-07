/**
 * 模型标签与动态夜间计费跨层契约测试
 *
 * 运行时算法细节同时由 tests/domain/models.test.ts 验证。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const MODELS_DOMAIN = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'domain', 'models.ts'), 'utf-8');
const MODELS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'ModelsView.svelte'), 'utf-8');
const ACCOUNTS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'AccountsView.svelte'), 'utf-8');
const BILLING_RS = fs.readFileSync(path.join(REPO_ROOT, 'src-tauri', 'src', 'commands', 'billing.rs'), 'utf-8');

test('models.ts 仅过滤 craft，不限制业务动态徽章', () => {
  assert.equal(
    MODELS_DOMAIN.includes("['CodeBuddy', 'WorkBuddy', '双端'].includes(t)"),
    false,
    'models.ts 不得将 tags 硬编码限制在 3 个来源端标签内，必须放行动态业务徽章'
  );
  assert.equal(
    MODELS_DOMAIN.includes("toLowerCase() !== 'craft'"),
    true,
    'models.ts 必须过滤 craft 标签'
  );
});

test('models.ts 与 ModelsView 接入夜间窗口计算与定时边界重算', () => {
  for (const sym of [
    'isNightWindowNow',
    'getNextWindowBoundaryDelayMs',
    'getModelMultiplierInfo',
    'describeMultiplier',
    'resolveBadgeAppearance',
  ]) {
    assert.ok(MODELS_DOMAIN.includes(`export function ${sym}`), `models.ts 缺少 ${sym}`);
  }
  for (const sym of [
    'isNightWindowNow',
    'getNextWindowBoundaryDelayMs',
    'describeMultiplier',
    'resolveBadgeAppearance',
  ]) {
    assert.ok(MODELS_VIEW.includes(sym), `ModelsView.svelte 未接入 ${sym}`);
  }
  assert.equal(MODELS_DOMAIN.includes('夜间免费'), true, 'models.ts 必须感知「夜间免费」标签');
  assert.equal(MODELS_DOMAIN.includes('夜间折扣'), true, 'models.ts 必须感知「夜间折扣」标签');
});

test('AccountsView 夜间徽章明确「指定模型」，避免误解为全站免费', () => {
  assert.equal(
    ACCOUNTS_VIEW.includes('指定模型') || ACCOUNTS_VIEW.includes('部分模型'),
    true,
    'AccountsView 夜间徽章文案必须包含「指定模型」或「部分模型」'
  );
});

test('billing.rs preserves badge tags and populates ModelBadge items', () => {
  assert.equal(BILLING_RS.includes('ModelBadge'), true, 'billing.rs 必须定义 ModelBadge 结构体');
  assert.equal(BILLING_RS.includes('badges'), true, 'billing.rs ModelMetaItem 必须包含 badges 字段');
});
