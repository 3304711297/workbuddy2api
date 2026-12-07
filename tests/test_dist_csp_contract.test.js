import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, '..');

function collectSvelteFiles(dir) {
  const results = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectSvelteFiles(full));
    } else if (entry.name.endsWith('.svelte')) {
      results.push(full);
    }
  }
  return results;
}

function assertNoInlineScriptsOrHandlers(html, label) {
  const scriptTags = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
  for (const [, attrs, body] of scriptTags) {
    assert.ok(
      /\bsrc\s*=/.test(attrs),
      `${label} 存在无 src 的内联 <script> 标签（违反 CSP script-src 'self'）`
    );
    assert.equal(
      body.trim(),
      '',
      `${label} 的外链 <script> 标签内包含内联代码（违反 CSP script-src 'self'）`
    );
  }
  assert.equal(
    /\son[a-z]+\s*=/i.test(html),
    false,
    `${label} 包含内联事件属性（on*= 违反 CSP script-src 'self'）`
  );
}

test('index.html 与 dist/index.html 严格满足 CSP script-src self（无内联脚本与 on*=）', () => {
  const srcIndex = fs.readFileSync(path.join(rootDir, 'index.html'), 'utf-8');
  assertNoInlineScriptsOrHandlers(srcIndex, 'index.html');

  const distIndexPath = path.join(rootDir, 'dist', 'index.html');
  if (fs.existsSync(distIndexPath)) {
    const distHtml = fs.readFileSync(distIndexPath, 'utf-8');
    assertNoInlineScriptsOrHandlers(distHtml, 'dist/index.html');

    const assetsDir = path.join(rootDir, 'dist', 'assets');
    const jsFiles = fs.existsSync(assetsDir)
      ? fs.readdirSync(assetsDir).filter((f) => /^index-.*\.js$/.test(f))
      : [];
    assert.ok(jsFiles.length > 0, 'dist/assets 缺少构建产物 index-*.js');
  }
});

test('src/**/*.svelte 严禁使用 {@html（防止远端/用户输入 XSS 注入）', () => {
  const files = collectSvelteFiles(path.join(rootDir, 'src'));
  assert.ok(files.length >= 10, 'Svelte 组件数量异常偏少');
  for (const file of files) {
    const text = fs.readFileSync(file, 'utf-8');
    assert.equal(
      text.includes('{@html'),
      false,
      `${path.relative(rootDir, file)} 禁止使用 {@html`
    );
  }
});
