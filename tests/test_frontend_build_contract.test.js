import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');
const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');

function luminance(hex) {
  const h = hex.replace('#', '').trim();
  const full = h.length === 3 ? h.split('').map((c) => c + c).join('') : h;
  const [r, g, b] = [0, 2, 4].map((i) => parseInt(full.slice(i, i + 2), 16) / 255);
  const lin = (c) => (c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4));
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

function contrast(fg, bg) {
  const a = luminance(fg);
  const b = luminance(bg);
  const [hi, lo] = a > b ? [a, b] : [b, a];
  return (hi + 0.05) / (lo + 0.05);
}

function themeVar(css, theme, name) {
  const header = theme === 'light' ? /\[data-theme="light"\]\s*\{/ : /:root\s*\{/;
  const m = header.exec(css);
  assert.ok(m, `未找到 ${theme} 主题变量块`);
  const start = m.index + m[0].length;
  const end = css.indexOf('}', start);
  const block = css.slice(start, end);
  const vm = new RegExp(`${name}\\s*:\\s*([^;]+);`).exec(block);
  assert.ok(vm, `${theme} 主题未定义 ${name}`);
  return vm[1].trim();
}

test('package.json 暴露 check / build / test 脚本且接入 Svelte 5 + Vite 8 + Vitest', () => {
  const pkg = JSON.parse(read('package.json'));
  assert.ok(pkg.scripts?.check?.includes('svelte-check'), '缺少 svelte-check 脚本');
  assert.ok(pkg.scripts?.build?.includes('vite build'), '缺少 vite build 脚本');
  assert.ok(
    pkg.scripts?.test?.includes('node --test') && pkg.scripts?.test?.includes('vitest run'),
    'test 脚本必须同时执行 node --test 与 vitest run'
  );
  assert.ok(pkg.devDependencies?.svelte, '缺少 svelte 依赖');
  assert.ok(pkg.devDependencies?.['@sveltejs/vite-plugin-svelte'], '缺少 vite-plugin-svelte');
  assert.ok(pkg.devDependencies?.typescript, '缺少 typescript');
  assert.ok(pkg.devDependencies?.vitest, '缺少 vitest');
});

test('index.html 仅保留挂载点与外部主题脚本，且无内联脚本与内联事件', () => {
  const html = read('index.html');
  assert.ok(html.includes('<div id="app"></div>'), 'index.html 缺少 <div id="app"></div>');
  assert.ok(html.includes('theme-preset.js'), 'index.html 缺少外部防闪烁主题脚本');
  assert.ok(html.includes('/src/main.ts'), 'index.html 未挂载 /src/main.ts');
  assert.ok(
    !/<script(?![^>]*\bsrc=)[^>]*>[\s\S]*?\S[\s\S]*?<\/script>/i.test(html),
    'index.html 不得包含内联 <script>（违反 CSP script-src self）'
  );
  assert.ok(
    !/\son(?:click|change|input|submit|load|error)\s*=/i.test(html),
    'index.html 不得包含内联事件属性'
  );
});

test('设计 Token 在双主题最坏背景下均满足 WCAG AA 且层级未压平', () => {
  const css = read('src/styles/tokens.css');

  const darkCard = themeVar(css, 'dark', '--bg-card');
  const darkElev = themeVar(css, 'dark', '--bg-elevated');
  const darkMuted = themeVar(css, 'dark', '--text-muted');
  const darkSec = themeVar(css, 'dark', '--text-secondary');
  assert.ok(contrast(darkMuted, darkCard) >= 4.5, `深色 --text-muted 在 --bg-card(${darkCard}) 上不足 4.5:1`);
  assert.ok(contrast(darkMuted, darkElev) >= 4.5, `深色 --text-muted 在 --bg-elevated(${darkElev}) 上不足 4.5:1`);
  assert.ok(luminance(darkMuted) < luminance(darkSec), '深色 --text-muted 必须弱于 --text-secondary');

  const lightSidebar = themeVar(css, 'light', '--bg-sidebar');
  const lightMuted = themeVar(css, 'light', '--text-muted');
  const lightSec = themeVar(css, 'light', '--text-secondary');
  assert.ok(contrast(lightMuted, lightSidebar) >= 4.5, `浅色 --text-muted 在 --bg-sidebar(${lightSidebar}) 上不足 4.5:1`);
  assert.ok(luminance(lightMuted) > luminance(lightSec), '浅色 --text-muted 必须弱于 --text-secondary');
});
