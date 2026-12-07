/**
 * 模型表「计费倍率」排序的三态语义（免费 vs 未知）契约测试
 *
 * 运行时三态排序与单测同时由 tests/domain/models.test.ts 验证；
 * 本契约确保域函数与 Views 的实现不退化回 -1 混排语义。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, '..');
const MODELS_DOMAIN = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'domain', 'models.ts'), 'utf-8');
const MODELS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'ModelsView.svelte'), 'utf-8');

test('models.ts getMultiplierNum 使用三态 null 表示「未知」，绝不用 -1', () => {
  const start = MODELS_DOMAIN.indexOf('export function getMultiplierNum(');
  assert.ok(start > -1, '未找到 getMultiplierNum 实现');
  const fn = MODELS_DOMAIN.slice(start, MODELS_DOMAIN.indexOf('\nexport function ', start));
  assert.ok(
    !fn.includes('return -1'),
    'getMultiplierNum 不得以 -1 表示未知（否则免费 0 与未知会被混排）'
  );
  assert.ok(
    /credits === '—'\)\s*return null/.test(fn),
    '缺失/— 路径必须返回 null'
  );
  assert.ok(
    /parseFloat\(match\[1\]\)\s*:\s*null/.test(fn),
    '无可解析数字的兜底路径必须返回 null'
  );
});

test('models.ts sortModels 在升序和降序下都将 null（倍率未知）置底', () => {
  const start = MODELS_DOMAIN.indexOf('export function sortModels');
  assert.ok(start > -1, '未找到 sortModels 实现');
  const fn = MODELS_DOMAIN.slice(start, MODELS_DOMAIN.indexOf('\nexport function ', start));
  assert.ok(
    fn.includes('if (va === null) return 1;') && fn.includes('if (vb === null) return -1;'),
    'sortModels 必须在升/降序中统一将 null 置底'
  );
});

test('ModelsView 挂载 sortModels 与三态切换表头', () => {
  assert.ok(MODELS_VIEW.includes('sortModels('), 'ModelsView 未调用 sortModels');
  assert.ok(MODELS_VIEW.includes("toggleSort('credits')"), 'ModelsView 缺少倍率排序点击入口');
});
