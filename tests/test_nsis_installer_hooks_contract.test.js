/**
 * NSIS 安装/卸载 hook 契约：
 * 升级覆盖安装时必须先结束正在运行的 GUI / Rust 内核 / 旧版 Python 后端，
 * 否则旧内核锁住 workbuddy2api-core.exe，NSIS 会报
 * 「Error opening file for writing」导致覆盖安装失败。
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');

const CONF = JSON.parse(fs.readFileSync(path.join(ROOT, 'src-tauri', 'tauri.conf.json'), 'utf-8'));
const NSIS_DIR = path.join(ROOT, 'src-tauri', 'nsis');

test('tauri.conf.json 接入 NSIS installerHooks 且文件存在', () => {
  const hooksRel = CONF.bundle?.windows?.nsis?.installerHooks;
  assert.equal(typeof hooksRel, 'string', 'bundle.windows.nsis.installerHooks 未配置');
  assert.ok(hooksRel.length > 0, 'installerHooks 路径为空');
  const hooksPath = path.resolve(NSIS_DIR, '..', hooksRel);
  assert.ok(fs.existsSync(hooksPath), `installerHooks 文件不存在: ${hooksPath}`);
});

test('安装与卸载前都会结束 GUI、内核及旧版 Python 后端', () => {
  const hooksRel = CONF.bundle?.windows?.nsis?.installerHooks;
  const hooks = fs.readFileSync(path.resolve(NSIS_DIR, '..', hooksRel), 'utf-8');

  assert.match(hooks, /!macro NSIS_HOOK_PREINSTALL[\s\S]*!macroend/);
  assert.match(hooks, /!macro NSIS_HOOK_PREUNINSTALL[\s\S]*!macroend/);

  for (const name of ['workbuddy2api-core.exe', 'workbuddy2api.exe']) {
    const kill = new RegExp(`taskkill\\s+/F\\s+/T\\s+/IM\\s+${name.replace('.', '\\.')}`);
    assert.match(hooks, kill, `hook 未结束 ${name}（旧内核会锁定安装文件）`);
  }

  // 禁止按映像名全杀 python.exe（会误伤用户其它 Python 进程）
  assert.ok(
    !/taskkill[^\n]*\/IM\s+python(\*|\.exe)/i.test(hooks),
    'hook 不得按映像名批量结束 python 进程'
  );

  // 旧版 Python 后端必须按命令行精确匹配 converter.py（-EncodedCommand 的 UTF-16LE base64）
  const encodedMatch = /-EncodedCommand\s+([A-Za-z0-9+/=]+)/.exec(hooks);
  assert.ok(encodedMatch, 'hook 缺少旧版 Python 后端清理的 EncodedCommand');
  const decoded = Buffer.from(encodedMatch[1], 'base64').toString('utf16le');
  assert.match(decoded, /converter\.py/, '旧版后端清理脚本必须匹配 converter.py');
  assert.match(decoded, /python\*\.exe/i, '旧版后端清理脚本必须限定 python 映像名');
  assert.match(decoded, /Stop-Process/, '旧版后端清理脚本必须结束匹配进程');
});
