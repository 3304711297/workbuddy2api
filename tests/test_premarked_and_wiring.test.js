/**
 * 仓库跨源不变量校验（纯 Node 实现，零 Python 依赖）：
 *   1. models.rs (GPT_FALLBACK_MAP / GPT_PREMARKED) <-> billing.rs (GPT_PREMARKED) 三真源同步
 *   2. billing.rs::EFFORT_CATALOG 与官方实测矩阵一致性 + PASSTHROUGH_BODY_KEYS 透传任意 reasoning_effort
 *   3. wb2a-kernel 与 src-tauri/src/commands/{auth,billing}.rs 禁止硬编码国内站 URL（必须走区域路由）
 */

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { BILLING_RS, MODELS_RS, collectProblems } from '../scripts/check-premarked-sync.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

const OFFICIAL_EFFORT_MATRIX = {
  'deepseek-v4.1-flash': [['low', 'high', 'max'], 'high', true],
  'deepseek-v4-pro': [['low', 'high', 'xhigh'], 'high', true],
  'glm-5.3': [['low', 'high', 'max'], 'high', true],
  'glm-5.3-flash': [['low', 'high', 'max'], 'high', true],
  'glm-5.2': [['high', 'xhigh'], 'high', true],
  hy3: [['low', 'high'], 'high', false],
  'hy3-x': [['low', 'high'], 'high', false],
  'hy4-preview': [['high'], 'high', false],
  'gpt-6-astra': [['low', 'medium', 'high', 'xhigh', 'max'], 'high', true],
  'deepseek-v4-flash': [['high', 'xhigh'], 'high', true],
};

test('premarked GPT models stay synced across models.rs and billing.rs', () => {
  const problems = collectProblems(fs.readFileSync(MODELS_RS, 'utf8'), fs.readFileSync(BILLING_RS, 'utf8'));
  assert.deepEqual(problems, []);
});

test('billing.rs EFFORT_CATALOG matches official effort matrix and kernel passes through reasoning_effort', () => {
  const billing = fs.readFileSync(BILLING_RS, 'utf8');
  const block = /const EFFORT_CATALOG:\s*&\[EffortCatalog\]\s*=\s*&\[([\s\S]*?)\r?\n\];/.exec(billing);
  assert.ok(block, 'billing.rs 缺少 EFFORT_CATALOG 定义');

  const rowRe =
    /EffortCatalog\s*\{\s*id:\s*"([^"]+)",\s*efforts:\s*&\[([^\]]*)\],\s*default_effort:\s*"([^"]+)",\s*can_disable_thinking:\s*(true|false)\s*\}/g;
  const catalog = {};
  let m;
  while ((m = rowRe.exec(block[1])) !== null) {
    const [, mid, effortsRaw, defaultEffort, canDisable] = m;
    const efforts = [...effortsRaw.matchAll(/"([^"]+)"/g)].map((x) => x[1]);
    catalog[mid] = [efforts, defaultEffort, canDisable === 'true'];
  }

  for (const [mid, expected] of Object.entries(OFFICIAL_EFFORT_MATRIX)) {
    assert.deepEqual(catalog[mid], expected, `EFFORT_CATALOG.${mid} 与实测矩阵漂移`);
  }

  const modelsRs = fs.readFileSync(MODELS_RS, 'utf8');
  const ptBlock = /pub const PASSTHROUGH_BODY_KEYS:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\];/.exec(modelsRs);
  assert.ok(ptBlock && ptBlock[1].includes('"reasoning_effort"'), 'PASSTHROUGH_BODY_KEYS 缺少 reasoning_effort');
  assert.ok(!modelsRs.includes('EFFORT_WHITELIST') && !modelsRs.includes('SUPPORTED_EFFORTS'));

  const prepRs = read('crates/wb2a-kernel/src/upstream_prep.rs');
  assert.ok(!prepRs.includes('EFFORT_WHITELIST') && !prepRs.includes('SUPPORTED_EFFORTS'));
});

function collectRustFiles(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...collectRustFiles(full));
    } else if (entry.name.endsWith('.rs')) {
      out.push(full);
    }
  }
  return out.sort();
}

test('kernel and Tauri host upstream calls use region-aware base resolution without hardcoded CN URL', () => {
  const kernelSrcDir = path.join(ROOT, 'crates', 'wb2a-kernel', 'src');
  for (const full of collectRustFiles(kernelSrcDir)) {
    const rel = path.relative(kernelSrcDir, full);
    const src = fs.readFileSync(full, 'utf8');
    assert.ok(
      !src.includes('https://copilot.tencent.com'),
      `${rel} 不得硬编码国内站 URL（真源仅限 wb2a-types::accounts::UPSTREAM_BASE_CN）`
    );
  }

  for (const mod of ['upstream_stream.rs', 'upstream_safe.rs', 'upstream_collect.rs']) {
    const src = read(`crates/wb2a-kernel/src/${mod}`);
    assert.ok(src.includes('resolve_upstream_url('), `${mod} 缺少 resolve_upstream_url 区域判定`);
  }

  assert.ok(
    (
      read('crates/wb2a-kernel/src/auth/helpers.rs')
      + read('crates/wb2a-kernel/src/auth/refresh.rs')
    ).split('upstream_base_for(').length - 1 >= 2
  );
  assert.ok(read('crates/wb2a-kernel/src/models.rs').includes('upstream_base_for('));
  assert.ok(read('crates/wb2a-kernel/src/billing.rs').includes('upstream_base_for('));
  assert.ok(read('crates/wb2a-kernel/src/rotator/restriction.rs').includes('upstream_base_for('));

  const authCmd = read('src-tauri/src/commands/auth.rs');
  const billingCmd = read('src-tauri/src/commands/billing.rs');
  assert.equal(authCmd.split('super::shared::upstream_base_for(auth)').length - 1, 1);
  assert.equal(billingCmd.split('super::shared::upstream_base_for(auth)').length - 1, 2);
  assert.ok(!authCmd.includes('post("https://copilot.tencent.com/'));
  assert.ok(!billingCmd.includes('.get("https://copilot.tencent.com/') && !billingCmd.includes('.post("https://copilot.tencent.com/'));
});
