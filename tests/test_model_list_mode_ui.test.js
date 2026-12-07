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
const SETTINGS_JS = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'stores', 'settings.svelte.ts'), 'utf-8');
const SETTINGS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'SettingsView.svelte'), 'utf-8');

test('ModelsView 渲染不可用模型「需授权」徽章（availability=unavailable）', () => {
  assert.ok(
    MODELS_VIEW.includes("m.availability === 'unavailable'"),
    'ModelsView 必须识别 m.availability === unavailable 并渲染提示徽章'
  );
  assert.ok(
    MODELS_VIEW.includes('需授权'),
    '不可用模型必须有可见的「需授权」徽章文案'
  );
});

test('models 域函数与下拉筛选支持「需授权」虚拟标签', () => {
  assert.ok(
    MODELS_DOMAIN.includes("'需授权'") && MODELS_DOMAIN.includes('需授权:'),
    '「需授权」虚拟标签必须参与统计与筛选'
  );
});

test('settings store 透传 model_list_mode（整对象覆盖防回滚契约）', () => {
  const start = SETTINGS_JS.indexOf('export const DEFAULT_CONFIG');
  assert.ok(start > -1, '未找到 DEFAULT_CONFIG');
  const block = SETTINGS_JS.slice(start, SETTINGS_JS.indexOf('});', start));
  assert.ok(block.includes('model_list_mode:'), 'DEFAULT_CONFIG 缺少 model_list_mode 字段');
});

test('settings.persist 以磁盘为 base 并仅合并 dirty patch（保留 model_list_mode）', () => {
  const start = SETTINGS_JS.indexOf('persist(');
  assert.ok(start > -1, '未找到 persist');
  const end = SETTINGS_JS.indexOf('generateApiKey(', start);
  const block = SETTINGS_JS.slice(start, end);
  assert.ok(
    block.includes('this.buildSettingsPayload(patch, disk ?? {})'),
    'persist 未把 disk 与 patch 做合并，存在覆盖回滚风险'
  );
});

test('SettingsView 设置页含模型清单模式选择器', () => {
  assert.ok(
    SETTINGS_VIEW.includes('select-model-list-mode') && SETTINGS_VIEW.includes('模型清单'),
    '设置页必须提供模型清单模式（all/available）选择控件'
  );
});

test('模式切换为 available 时提示无需重启（内核热读 settings.json）', () => {
  const modelsSection = SETTINGS_VIEW.slice(
    SETTINGS_VIEW.indexOf('id="settings-models"'),
    SETTINGS_VIEW.indexOf('id="settings-logging"')
  );
  const modeNotes = SETTINGS_JS.match(/MODEL_LIST_MODE_NOTES[\s\S]*?\};/)?.[0] || '';
  const area = modelsSection + modeNotes;
  assert.ok(!area.includes('重启服务生效'), '清单模式切换应即时生效（热读），不得提示需重启');
});
