/**
 * 前端与内核能力对等性契约测试
 *
 * 背景：内核已交付多项能力（三协议网关、临期优先调度、静默降级感知、网关能力元数据、
 * Codex CLI 接入），此前 GUI 未消费，形成「后端已宣称 / 前端没跟上」的信息滞后。
 *
 * 本文件锁定前端必须消费的字段与必须存在的入口，防止再次漂移。
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

const OVERVIEW_SVELTE = fs.readFileSync(
  path.join(REPO_ROOT, 'src', 'views', 'OverviewView.svelte'),
  'utf-8'
);
const ACCOUNTS_SVELTE = fs.readFileSync(
  path.join(REPO_ROOT, 'src', 'views', 'AccountsView.svelte'),
  'utf-8'
);
const MODELS_SVELTE = fs.readFileSync(
  path.join(REPO_ROOT, 'src', 'views', 'ModelsView.svelte'),
  'utf-8'
);
const SETTINGS_SVELTE = fs.readFileSync(
  path.join(REPO_ROOT, 'src', 'views', 'SettingsView.svelte'),
  'utf-8'
);
const SNIPPETS_TS = fs.readFileSync(
  path.join(REPO_ROOT, 'src', 'lib', 'domain', 'agents-snippets.ts'),
  'utf-8'
);
const PROXY_RS = fs.readFileSync(
  path.join(REPO_ROOT, 'src-tauri', 'src', 'commands', 'proxy.rs'),
  'utf-8'
);

// ==================== P1：协议徽章 / Codex 卡片 / 临期优先 ====================

test('P1 看板端点卡标注三协议，而非仅 OpenAI 兼容', () => {
  assert.ok(
    OVERVIEW_SVELTE.includes('id="dash-protocol-badge"'),
    'OverviewView.svelte 缺少 dash-protocol-badge：端点卡徽章需可按内核上报协议数动态渲染'
  );
  assert.ok(
    !OVERVIEW_SVELTE.includes('>OpenAI 兼容<'),
    '端点卡不应再硬编码「OpenAI 兼容」——内核已支持三协议（chat/messages/responses）'
  );
});

test('P1 Agent 接入页提供 Codex CLI 卡片（Responses 协议引导）', () => {
  assert.ok(MODELS_SVELTE.includes('Codex CLI'), 'ModelsView.svelte 缺少 Codex CLI 卡片标题');
  assert.ok(
    MODELS_SVELTE.includes('id="codex-guide"'),
    'ModelsView.svelte 缺少 codex-guide 引导容器'
  );
  assert.ok(
    SNIPPETS_TS.includes('export function buildCodexSnippet(') &&
      MODELS_SVELTE.includes('buildCodexSnippet('),
    'ModelsView.svelte / agents-snippets.ts 缺少 buildCodexSnippet 引导生成函数'
  );
  assert.ok(
    SNIPPETS_TS.includes('wire_api'),
    'Codex 引导必须体现 wire_api="responses"（Codex CLI 的 Responses 协议开关）'
  );
  assert.ok(
    SNIPPETS_TS.includes('config.toml'),
    'Codex 引导必须指向 ~/.codex/config.toml'
  );
  assert.ok(
    SNIPPETS_TS.includes('/responses') && SNIPPETS_TS.includes('/v1'),
    'Codex 引导必须给出 /v1/responses 端点路径'
  );
});

test('P1 多账号策略卡展示「临期优先」到期日（消费 rotation.soonest_expire_day）', () => {
  assert.ok(
    ACCOUNTS_SVELTE.includes('rateLimit.rotation.soonest_expire_day'),
    'AccountsView.svelte 未消费 rotation.soonest_expire_day —— 内核已按到期日分层调度，GUI 应可见'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('临期'),
    'AccountsView.svelte 缺少「临期」相关展示文案'
  );
});

// ==================== P2：降级感知 / 网关能力元数据 ====================

test('P2 GUI 展示静默降级感知（消费 fallbacks 字段）', () => {
  assert.ok(
    ACCOUNTS_SVELTE.includes('rateLimit?.fallbacks'),
    'AccountsView.svelte 未消费 fallbacks —— 模型被静默降级时用户应在 GUI 看到'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('降级'),
    'AccountsView.svelte 缺少「降级」展示文案'
  );
});

test('P2 GUI 展示网关能力元数据（消费 server.protocols / maxBodyMb）', () => {
  assert.ok(
    ACCOUNTS_SVELTE.includes('rateLimit?.server') && OVERVIEW_SVELTE.includes('rateLimit?.server'),
    'AccountsView / OverviewView 未读取 server 元数据'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('rateLimit.server.protocols') &&
      OVERVIEW_SVELTE.includes('rateLimit?.server?.protocols'),
    'AccountsView / OverviewView 未消费 server.protocols'
  );
  assert.ok(
    ACCOUNTS_SVELTE.includes('rateLimit.server.maxBodyMb'),
    'AccountsView.svelte 未消费 server.maxBodyMb（413 防护上限应对用户可见）'
  );
});

// ==================== P3：三协议连通性测试 ====================

test('P3 连通性测试支持三种协议（前端入口 + 内核分发）', () => {
  assert.ok(
    OVERVIEW_SVELTE.includes('id="select-test-protocol"'),
    'OverviewView.svelte 缺少测试协议选择器 select-test-protocol'
  );
  assert.ok(
    OVERVIEW_SVELTE.includes("invokeTauri<TestChatResult>('proxy_test_chat'") &&
      /protocol:\s*testProtocol/.test(OVERVIEW_SVELTE),
    'OverviewView.svelte 未向 proxy_test_chat 传递 protocol 参数'
  );
  assert.ok(
    PROXY_RS.includes('protocol'),
    'proxy.rs 的 proxy_test_chat 未接收 protocol 参数'
  );
  // 协议分发：三条路径由同一函数按 proto 动态拼装（/v1/{path}，chat → chat/completions）
  assert.ok(
    PROXY_RS.includes('/v1/{path}'),
    'proxy.rs 未按 proto 动态拼装端点路径'
  );
  assert.ok(
    PROXY_RS.includes('"messages"') && PROXY_RS.includes('"responses"'),
    'proxy.rs 缺少 messages / responses 两种协议的分发分支'
  );
  // 三种协议的 SSE 增量解析必须各自实现（事件形态不同）
  assert.ok(
    PROXY_RS.includes('content_block_delta') || PROXY_RS.includes('/delta/text'),
    'proxy.rs 缺少 Anthropic Messages 的文本增量解析（delta.text）'
  );
  assert.ok(
    PROXY_RS.includes('response.output_text.delta'),
    'proxy.rs 缺少 Responses 的文本增量解析（response.output_text.delta）'
  );
});

// ==================== 运行时常量说明（不改后端透传） ====================

test('设置页标注高级运行时开关需环境变量且重启内核才生效', () => {
  assert.ok(
    SETTINGS_SVELTE.includes('id="runtime-advanced-hint"'),
    'SettingsView.svelte 缺少 runtime-advanced-hint：高级运行时开关不在 AppConfig 中，必须在界面标注配置方式与生效条件'
  );
  assert.ok(
    SETTINGS_SVELTE.includes('重启') && SETTINGS_SVELTE.includes('环境变量'),
    '运行时开关提示必须写明「环境变量」与「重启内核」两个要件'
  );
});
