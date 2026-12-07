import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const SETTINGS_STORE = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'stores', 'settings.svelte.ts'), 'utf-8');
const SETTINGS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'SettingsView.svelte'), 'utf-8');

function sliceFrom(needle, src = SETTINGS_STORE) {
  const start = src.indexOf(needle);
  assert.ok(start > -1, `未找到 ${needle}`);
  return start;
}

test('persist 接收 dirty patch 参数', () => {
  sliceFrom('persist(patch: Partial<AppConfig> = {}): Promise<boolean>');
});

test('buildSettingsPayload 接收 patch 且在 payload 末尾展开（patch 优先级最高）', () => {
  const start = sliceFrom('buildSettingsPayload(');
  const block = SETTINGS_STORE.slice(start, SETTINGS_STORE.indexOf('async refreshLanIp', start));
  assert.ok(
    block.includes('...patch'),
    'buildSettingsPayload 必须展开 patch，否则 dirty 字段无法覆盖磁盘旧值'
  );
  const spread = block.indexOf('...patch');
  const tail = block.slice(spread);
  assert.ok(
    /\.\.\.patch,?\s*\}/.test(tail),
    `...patch 之后不得再覆盖其他键（实际尾部: ${tail.slice(0, 60)}）`
  );
});

test('LAN 开关保存必须走 dirty patch（否则磁盘 127.0.0.1 会覆盖刚设置的 0.0.0.0）', () => {
  const start = sliceFrom('async function toggleLanAccess(', SETTINGS_VIEW);
  const block = SETTINGS_VIEW.slice(start, start + 800);
  assert.ok(
    /settings\.persist\(\{\s*listen_host:/.test(block),
    'LAN 开关必须以 settings.persist({ listen_host: ... }) 显式声明 dirty 字段'
  );
});

test('日志级别与正文落盘保存必须走 dirty patch', () => {
  assert.ok(
    /settings\.persist\(\{\s*log_level:/.test(SETTINGS_VIEW),
    'log_level 必须以 settings.persist({ log_level: ... }) 保存'
  );
  assert.ok(
    /settings\.persist\(\{\s*log_payloads:/.test(SETTINGS_VIEW),
    'log_payloads 必须以 settings.persist({ log_payloads: ... }) 保存'
  );
});

test('模型清单模式保存必须走 dirty patch', () => {
  assert.ok(
    /settings\.persist\(\{\s*model_list_mode:/.test(SETTINGS_VIEW),
    'model_list_mode 必须以 settings.persist({ model_list_mode: ... }) 保存'
  );
});

test('生成、编辑与清空密钥都必须走 dirty patch（清空曾因空输入回灌永远清不掉）', () => {
  assert.ok(
    /settings\.persist\(\{\s*api_key:\s*key\s*\}\)/.test(SETTINGS_VIEW),
    '生成密钥必须以 settings.persist({ api_key: key }) 保存'
  );
  assert.ok(
    /api_key:\s*''/.test(SETTINGS_VIEW),
    '清空密钥必须显式写入 api_key: \'\''
  );
  assert.ok(
    /api_key:\s*trimmed/.test(SETTINGS_VIEW),
    '手动编辑密钥必须以 settings.persist({ api_key: ... }) 保存'
  );
});

test('buildSettingsPayload 以磁盘 base 为底、仅合并显式 patch（无陈旧全局缓存回灌）', () => {
  const persistStart = sliceFrom('persist(');
  const persistEnd = SETTINGS_STORE.indexOf('generateApiKey(', persistStart);
  const persistBlock = SETTINGS_STORE.slice(persistStart, persistEnd);
  assert.ok(
    persistBlock.includes('this.buildSettingsPayload(patch, disk ?? {})'),
    'persist 必须把 disk 作为 base、patch 作为覆盖项传给 buildSettingsPayload'
  );
});

test('persist 仍须先读磁盘真源再写盘（保留既有防陈旧缓存契约）', () => {
  const start = sliceFrom('persist(');
  const end = SETTINGS_STORE.indexOf('generateApiKey(', start);
  const block = SETTINGS_STORE.slice(start, end);
  const readIdx = block.indexOf("'get_app_settings'");
  const writeIdx = block.indexOf("'save_app_settings'");
  assert.ok(readIdx > -1, 'persist 必须先调用 get_app_settings 读取磁盘真源');
  assert.ok(writeIdx > readIdx, '读取必须发生在写入之前');
});
