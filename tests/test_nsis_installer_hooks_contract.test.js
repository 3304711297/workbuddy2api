/**
 * NSIS 安装/卸载 hook 契约：
 * 1) 升级覆盖安装/卸载前结束正在运行的 GUI / Rust 内核 / 旧版项目 Python 后端；
 * 2) 卸载前移除 HKCU Run 开机自启注册表项，避免残留死链；
 * 3) 严禁使用 -EncodedCommand / -ExecutionPolicy Bypass / 宽泛 python 全杀或任意 converter.py 误杀。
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

test('安装与卸载前都会调用清理宏，卸载还会清理开机自启项', () => {
  const hooksRel = CONF.bundle?.windows?.nsis?.installerHooks;
  const hooks = fs.readFileSync(path.resolve(NSIS_DIR, '..', hooksRel), 'utf-8');

  const preinstall = /!macro NSIS_HOOK_PREINSTALL\r?\n([\s\S]*?)!macroend/.exec(hooks);
  const preuninstall = /!macro NSIS_HOOK_PREUNINSTALL\r?\n([\s\S]*?)!macroend/.exec(hooks);
  assert.ok(preinstall, '缺少 NSIS_HOOK_PREINSTALL');
  assert.ok(preuninstall, '缺少 NSIS_HOOK_PREUNINSTALL');
  assert.match(preinstall[1], /!insertmacro\s+wb2a_stop_running_processes/);
  assert.match(preuninstall[1], /!insertmacro\s+wb2a_stop_running_processes/);

  // 卸载清理 HKCU Run 自启项（使用绝对路径 $SYSDIR\reg.exe）
  assert.match(
    preuninstall[1],
    /\$SYSDIR\\reg\.exe"\s+delete\s+"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run"\s+\/v\s+"WorkBuddy2API"\s+\/f/i
  );

  // taskkill 必须走 $SYSDIR 绝对路径
  for (const name of ['workbuddy2api-core.exe', 'workbuddy2api.exe']) {
    const kill = new RegExp(`\\$SYSDIR\\\\taskkill\\.exe"\\s+/F\\s+/T\\s+/IM\\s+${name.replace('.', '\\.')}`, 'i');
    assert.match(hooks, kill, `hook 未通过绝对路径 taskkill 结束 ${name}`);
  }

  // 安全防误报 / 防误杀：剥离 NSIS ; 注释行后，禁止 EncodedCommand、Bypass 与按映像名全杀 python
  const codeLines = hooks
    .split(/\r?\n/)
    .filter((line) => !line.trimStart().startsWith(';'))
    .join('\n');
  assert.ok(!/-EncodedCommand/i.test(codeLines), 'hook 不得使用 -EncodedCommand（高 AV 误报）');
  assert.ok(!/-ExecutionPolicy\s+Bypass/i.test(codeLines), 'hook 不得使用 -ExecutionPolicy Bypass');
  assert.ok(!/taskkill[^\n]*\/IM\s+python(\*|\.exe)/i.test(codeLines), 'hook 不得按映像名批量结束 python');

  // 旧版 Python 后端必须限定本项目路径特征
  assert.match(hooks, /workbuddy2api\*converter\.py/i);
  assert.match(hooks, /codebuddy2openai\*converter\.py/i);
  assert.match(hooks, /pythonw\*\.exe/i);
});
