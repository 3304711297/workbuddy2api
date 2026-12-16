import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const SETTINGS_JS = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'stores', 'settings.svelte.ts'), 'utf-8');
const ACCOUNTS_VIEW = fs.readFileSync(path.join(REPO_ROOT, 'src', 'views', 'AccountsView.svelte'), 'utf-8');
const ROTATION_DOMAIN = fs.readFileSync(path.join(REPO_ROOT, 'src', 'lib', 'domain', 'rotation.ts'), 'utf-8');
const LIB_RS = fs.readFileSync(path.join(REPO_ROOT, 'src-tauri', 'src', 'lib.rs'), 'utf-8');
const STORAGE_RS = fs.readFileSync(
  path.join(REPO_ROOT, 'crates', 'wb2a-kernel', 'src', 'storage.rs'),
  'utf-8'
);
const ROTATOR_RS = fs.readFileSync(
  path.join(REPO_ROOT, 'crates', 'wb2a-kernel', 'src', 'rotator', 'selector.rs'),
  'utf-8'
);

// 从 Rust AppConfig 中提取所有字段名（pub xxx:），作为前端 payload 必须覆盖的契约集
function extractAppConfigFields() {
  const start = LIB_RS.indexOf('pub struct AppConfig {');
  assert.ok(start > -1, '未找到 AppConfig 定义');
  const block = LIB_RS.slice(start, LIB_RS.indexOf('}', start));
  const fields = [];
  const re = /pub\s+([a-z_][a-z0-9_]*)\s*:/g;
  let m;
  while ((m = re.exec(block)) !== null) fields.push(m[1]);
  return fields;
}

test('AppConfig 字段全集可被提取（契约基线）', () => {
  const fields = extractAppConfigFields();
  // 至少包含这批已确认字段，防止解析失效导致后续断言空转
  for (const f of ['close_action', 'auto_start_proxy', 'show_debug_console', 'port', 'desensitize', 'rotate_mode', 'rotate_count']) {
    assert.ok(fields.includes(f), `AppConfig 缺少预期字段 ${f}（实际: ${fields.join(', ')}）`);
  }
});

test('settings store 的 DEFAULT_CONFIG + buildSettingsPayload 必须带全 AppConfig 全部字段（防整对象覆盖回滚）', () => {
  const fields = extractAppConfigFields();
  const start = SETTINGS_JS.indexOf('export const DEFAULT_CONFIG');
  assert.ok(start > -1, '未找到 DEFAULT_CONFIG');
  const block = SETTINGS_JS.slice(start, SETTINGS_JS.indexOf('});', start));

  const missing = fields.filter((f) => !block.includes(`${f}:`));
  assert.deepEqual(
    missing,
    [],
    `DEFAULT_CONFIG/buildSettingsPayload 漏字段 [${missing.join(', ')}]：save_app_settings 是整对象覆盖写盘，漏字段会被 serde default 静默抹回默认值`
  );
  assert.ok(SETTINGS_JS.includes('buildSettingsPayload('), '缺少 buildSettingsPayload');
});

test('persist 写盘前先读磁盘真源（防止陈旧缓存反向覆盖）', () => {
  const start = SETTINGS_JS.indexOf('persist(');
  assert.ok(start > -1, '未找到 persist');
  const end = SETTINGS_JS.indexOf('generateApiKey(', start);
  assert.ok(end > start, '未找到 persist 方法边界');
  const block = SETTINGS_JS.slice(start, end);
  assert.ok(
    block.includes("invokeTauri<Partial<AppConfig>>('get_app_settings'"),
    'persist 必须先调用 get_app_settings 读取磁盘真源再合并写回'
  );
  assert.ok(
    block.indexOf("get_app_settings") < block.indexOf("save_app_settings"),
    '读取必须发生在写入之前'
  );
});

test('saveRotationPolicy 写盘后做回读校验（防止静默失败伪装成功）', () => {
  const start = ACCOUNTS_VIEW.indexOf('async function saveRotationPolicy()');
  assert.ok(start > -1, '未找到 saveRotationPolicy');
  const block = ACCOUNTS_VIEW.slice(start, start + 1800);
  const saveIdx = block.indexOf('settings.persist(');
  const verifyIdx = block.indexOf("'get_app_settings'", saveIdx);
  assert.ok(saveIdx > -1, 'saveRotationPolicy 未调用 settings.persist');
  assert.ok(verifyIdx > saveIdx, 'saveRotationPolicy 写盘后必须回读 get_app_settings 校验');
  assert.ok(block.includes('保存调度策略失败'), '缺少失败用户提示');
});

test('rotation domain 不再声称单账号模式时也允许轮换（提示与实际一致）', () => {
  assert.ok(
    ROTATION_DOMAIN.includes('轮换调度无效（N=1 等价原地不动）'),
    '单账号提示语缺失或语义被改弱'
  );
});

test('change 事件只做纯渲染，绝不回读磁盘覆盖用户选择（闪回根因）', () => {
  const start = ACCOUNTS_VIEW.indexOf('function handleRotateModeChange(');
  assert.ok(start > -1, '未找到 handleRotateModeChange');
  const block = ACCOUNTS_VIEW.slice(start, start + 300);

  assert.ok(
    ROTATION_DOMAIN.includes('function deriveRotationSummary('),
    '缺少纯推导函数 deriveRotationSummary'
  );
  assert.ok(
    !block.includes('invokeTauri') && !block.includes('settings.load'),
    'change 事件严禁调用 invokeTauri 或 settings.load，防止磁盘旧值覆盖用户选择'
  );
});

test('纯推导函数 deriveRotationSummary 不触碰磁盘', () => {
  assert.ok(!ROTATION_DOMAIN.includes('invokeTauri'), 'deriveRotationSummary 必须是纯函数，不得调用 invokeTauri');
});

test('保存策略后不再声称需要重启（热读契约）', () => {
  assert.ok(
    !ACCOUNTS_VIEW.includes('需重启服务生效'),
    'UI 仍提示需重启——热读模式下应当即时生效'
  );
  assert.ok(
    ACCOUNTS_VIEW.includes('即时生效'),
    '保存成功提示应明确「即时生效」'
  );
  assert.ok(
    ACCOUNTS_VIEW.includes('config_source'),
    '保存后应回显内核运行态（config_source）'
  );
});

test('wb2a-kernel 实现 settings.json 热读（免重启生效）', () => {
  assert.ok(STORAGE_RS.includes('pub fn load_app_settings('), '缺少 load_app_settings 热读函数');
  assert.ok(STORAGE_RS.includes('pub fn file_sig('), '缺少 mtime+size 签名缓存机制');
  // rotator 必须以磁盘配置为准，CLI 仅兜底
  const start = ROTATOR_RS.indexOf('pub fn sync_config(');
  assert.ok(start > -1, '未找到 AccountRotator::sync_config');
  const block = ROTATOR_RS.slice(start, start + 1200);
  assert.ok(block.includes('load_app_settings('), 'sync_config 必须热读 settings.json');
  assert.ok(
    block.includes('disk_mode.unwrap_or(default_mode)'),
    'settings.json 必须优先于 CLI 默认参数（顺序反了会退回需重启的旧行为）'
  );
});


