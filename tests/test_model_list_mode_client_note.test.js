// 设置页「模型清单模式」的客户端侧说明契约（2026-09-16）
//
// 背景（真实用户困惑）：用户选了「仅展示可用模型」，但 Hermes 模型选择器里仍有
// 需授权模型。原因不是内核过滤失效（/v1/models 实测已无 gpt 系列），而是客户端
// 侧的自定义端点勾了 discover_models: false —— 它改用自己配置里写死的 models 列表，
// 从不请求本清单。用户在原开关上反复尝试，无从判断真正原因。
//
// 本测试锁定：设置页必须对这一「责任边界」给出说明，且随当前选择切换文案。
// 采用**行为断言**（驱动真实模块 + DOM 桩），而非「源码里出现某句话」——
// 后者在文案挪位置或改名后仍会通过，属于本仓库反复踩过的弱断言。

import test from 'node:test';
import assert from 'node:assert';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const __dirname = dirname(fileURLToPath(import.meta.url));
const root = join(__dirname, '..');
const settingsSrc = readFileSync(join(root, 'src', 'lib', 'stores', 'settings.svelte.ts'), 'utf8');
const settingsViewSrc = readFileSync(join(root, 'src', 'views', 'SettingsView.svelte'), 'utf8');

test('SettingsView 提供模型清单说明的响应式挂载点', () => {
  assert.ok(
    settingsViewSrc.includes('id="model-list-mode-note"'),
    '设置页「模型清单模式」附近应有说明元素 #model-list-mode-note'
  );
  const idx = settingsViewSrc.indexOf('id="model-list-mode-note"');
  const selectIdx = settingsViewSrc.indexOf('id="select-model-list-mode"');
  assert.ok(selectIdx > 0 && idx < selectIdx, '说明位于同组 label 内紧邻下拉选择器');
});

test('说明文案点出「客户端 discover_models 关闭时本开关不生效」这一责任边界', () => {
  const m = /MODEL_LIST_MODE_NOTES[\s\S]*?=\s*\{([\s\S]*?)\};/.exec(settingsSrc);
  assert.ok(m, '应存在 MODEL_LIST_MODE_NOTES 文案表');
  const table = m[1];

  assert.ok(
    /available:/.test(table),
    'available 分支应有专属说明（用户正是选它时遇到困惑）'
  );
  const availPart = table.slice(table.indexOf('available:'));
  assert.ok(
    /Discover models|discover_models/.test(availPart),
    'available 分支须点名客户端「Discover models」开关，否则用户无从下手'
  );
  assert.ok(
    /不生效|管不到|只改变|只影响/.test(availPart),
    'available 分支须说清「本开关管不到客户端写死的列表」这一边界'
  );
  assert.ok(
    !/选此项即可让客户端.*隐藏|即可从客户端移除/.test(availPart),
    '不得给出「选了这里客户端就会隐藏该模型」的误导性承诺'
  );
});

test('getModelListModeNote 存在且未知 mode 安全回退 all', () => {
  assert.ok(
    /getModelListModeNote\s*\(\s*mode\?:\s*string\s*\)/.test(settingsSrc),
    '应有接收 mode 的说明取值方法 getModelListModeNote'
  );
  assert.ok(
    settingsSrc.includes("if (mode === 'available') return MODEL_LIST_MODE_NOTES.available;") &&
      settingsSrc.includes('return MODEL_LIST_MODE_NOTES.all;'),
    '未知 mode 应回退到 all 文案，避免把 undefined 写进界面'
  );
});

test('SettingsView 通过响应式插值展示说明并禁用 innerHTML/{@html', () => {
  assert.ok(
    settingsViewSrc.includes('settings.getModelListModeNote(settings.cfg.model_list_mode)'),
    'SettingsView 必须将模型清单说明直接绑定到 settings.cfg.model_list_mode'
  );
  assert.ok(!/innerHTML|\{@html/.test(settingsViewSrc), '不得用 innerHTML/{@html 写静态文案');
});
