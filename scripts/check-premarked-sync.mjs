#!/usr/bin/env node
/**
 * 三真源同步校验：models.rs (GPT_FALLBACK_MAP / GPT_PREMARKED) ↔ billing.rs GPT_PREMARKED。
 *
 * AGENTS.md「模型可用性三真源同步铁律」的自动执行器：
 *   ① crates/wb2a-types/src/models.rs 的 GPT_FALLBACK_MAP 键与 GPT_PREMARKED
 *   ② src-tauri/src/commands/billing.rs 的 GPT_PREMARKED（控制台模型表）
 * 两侧键集必须完全一致（集合等价，不比顺序）。
 *
 * 用法：
 *   node scripts/check-premarked-sync.mjs   # CLI：退出码 0=同步 1=漂移
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const ROOT = path.resolve(__dirname, '..');
export const MODELS_RS = path.join(ROOT, 'crates', 'wb2a-types', 'src', 'models.rs');
export const BILLING_RS = path.join(ROOT, 'src-tauri', 'src', 'commands', 'billing.rs');

const MODELS_FALLBACK_BLOCK_RE =
  /pub\s+const\s+GPT_FALLBACK_MAP\s*:\s*&\[\(&str,\s*&str\)\]\s*=\s*&\[([\s\S]*?)\];/;
const MODELS_FALLBACK_KEY_RE = /\(\s*"([^"]+)"\s*,/g;

const RS_BLOCK_RE = /const\s+GPT_PREMARKED\s*:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\];/;
const RS_KEY_RE = /"([^"]+)"/g;

function extractMatches(blockRe, keyRe, text, what) {
  const m = blockRe.exec(text);
  if (!m) {
    throw new Error(`未找到 ${what} 定义（锚点丢失或被改名？）`);
  }
  const out = [];
  const re = new RegExp(keyRe.source, 'g');
  let km;
  while ((km = re.exec(m[1])) !== null) {
    out.push(km[1]);
  }
  return out;
}

export function extractModelsFallbackKeys(text) {
  return extractMatches(MODELS_FALLBACK_BLOCK_RE, MODELS_FALLBACK_KEY_RE, text, 'models.rs GPT_FALLBACK_MAP');
}

export function extractModelsPremarkedKeys(text) {
  return extractMatches(RS_BLOCK_RE, RS_KEY_RE, text, 'models.rs GPT_PREMARKED');
}

export function extractRsPremarkedKeys(text) {
  return extractMatches(RS_BLOCK_RE, RS_KEY_RE, text, 'billing.rs GPT_PREMARKED');
}

export function collectProblems(modelsText, billingText) {
  let fbKeys;
  let modelPmKeys;
  let rsKeys;
  try {
    fbKeys = new Set(extractModelsFallbackKeys(modelsText));
    modelPmKeys = new Set(extractModelsPremarkedKeys(modelsText));
    rsKeys = new Set(extractRsPremarkedKeys(billingText));
  } catch (err) {
    return [err instanceof Error ? err.message : String(err)];
  }

  const problems = [];
  for (const k of [...fbKeys].filter((x) => !modelPmKeys.has(x)).sort()) {
    problems.push(`models.rs GPT_PREMARKED 缺少 ${JSON.stringify(k)}（GPT_FALLBACK_MAP 已有）`);
  }
  for (const k of [...modelPmKeys].filter((x) => !fbKeys.has(x)).sort()) {
    problems.push(`models.rs GPT_FALLBACK_MAP 缺少 ${JSON.stringify(k)}（GPT_PREMARKED 已有）`);
  }
  for (const k of [...fbKeys].filter((x) => !rsKeys.has(x)).sort()) {
    problems.push(`billing.rs GPT_PREMARKED 缺少 ${JSON.stringify(k)}（models.rs GPT_FALLBACK_MAP 已有）`);
  }
  for (const k of [...rsKeys].filter((x) => !fbKeys.has(x)).sort()) {
    problems.push(`models.rs GPT_FALLBACK_MAP 缺少 ${JSON.stringify(k)}（billing.rs GPT_PREMARKED 已有）`);
  }
  return problems;
}

export function main() {
  const problems = collectProblems(
    fs.readFileSync(MODELS_RS, 'utf8'),
    fs.readFileSync(BILLING_RS, 'utf8')
  );
  if (problems.length > 0) {
    console.log('x 三真源不同步（models.rs GPT_FALLBACK_MAP/GPT_PREMARKED <-> billing.rs GPT_PREMARKED）：');
    for (const p of problems) {
      console.log(`  - ${p}`);
    }
    console.log('修复：新增/删除需授权模型时多处一起改（见 AGENTS.md「模型可用性感知」）。');
    return 1;
  }
  console.log('OK: GPT_FALLBACK_MAP 与 GPT_PREMARKED 键集一致');
  return 0;
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  process.exitCode = main();
}
