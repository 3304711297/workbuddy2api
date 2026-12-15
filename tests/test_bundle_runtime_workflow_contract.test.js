// 安装包、Rust sidecar 打包与 CI 无 Python 化契约
//
// 本文件锁五件事：
//   ① release.yml 必须在 `npm run tauri build` 前执行 `npm run build:sidecar`，仅限 Windows 且禁止 continue-on-error；
//   ② tauri.conf.json 仅打包 `binaries/workbuddy2api-core` 与 `{"../turing_helper.cjs": "turing_helper.cjs"}`；
//   ③ ci.yml 保持轻量且无 Python / 无 Linux runner，只跑 Windows 检查 + dev sidecar + Node/Rust 测试；
//   ④ 已退役的 Python 内核模块、src-tauri/runtime/、prepare_bundle_runtime.py 不得回流仓库；
//   ⑤ `.gitignore` 忽略 `src-tauri/binaries/*` 产物但保留 `!src-tauri/binaries/README.md`。

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = (rel) => fs.readFileSync(join(root, rel), 'utf8');

const stripYamlComments = (src) =>
  src
    .split(/\r?\n/)
    .filter((line) => !/^\s*#/.test(line))
    .join('\n');

const releaseCode = stripYamlComments(read('.github/workflows/release.yml'));
const ciCode = stripYamlComments(read('.github/workflows/ci.yml'));

const releaseSteps = releaseCode
  .split(/\r?\n(?=\s{6}-\s)/)
  .filter((block) => /^\s{6}-\s/.test(block));

const stepContaining = (needle) => {
  const step = releaseSteps.find((block) => block.includes(needle));
  assert.ok(step, `release.yml 缺少包含 ${needle} 的步骤`);
  return step;
};

const LEGACY_PYTHON_FILES = [
  'converter.py',
  'anthropic_compat.py',
  'anthropic_stream.py',
  'deepseek_thinking.py',
  'desensitize.py',
  'request_pacer.py',
  'responses_compat.py',
  'responses_projection.py',
  'token_refresher.py',
  'wb_atrest.py',
  'requirements.txt',
  'requirements-dev.txt',
  'scripts/prepare_bundle_runtime.py',
  'scripts/check_premarked_sync.py',
  'scripts/verify_build_artifact.py',
  'tools/check-upstream.py',
];

test('已退役的 Python 内核、运行时与脚本不得存在于仓库', () => {
  assert.ok(!fs.existsSync(join(root, 'src-tauri', 'runtime')), 'src-tauri/runtime 应已删除');
  for (const rel of LEGACY_PYTHON_FILES) {
    assert.ok(!fs.existsSync(join(root, rel)), `已退役文件不应存在: ${rel}`);
  }
});

test('tauri.conf.json 与 build.rs 仅打包 Rust sidecar 与 turing_helper.cjs', () => {
  const conf = JSON.parse(read('src-tauri/tauri.conf.json'));
  const bundle = conf.bundle ?? {};
  assert.deepEqual(bundle.externalBin, ['binaries/workbuddy2api-core']);
  assert.deepEqual(bundle.resources, { '../turing_helper.cjs': 'turing_helper.cjs' });
  assert.ok(fs.existsSync(join(root, 'turing_helper.cjs')), 'turing_helper.cjs 源文件缺失');

  const buildRs = read('src-tauri/build.rs');
  assert.ok(buildRs.includes('tauri_build::build()'));
  assert.ok(!buildRs.includes('../runtime'), 'src-tauri/build.rs 不应再监视已删除的 ../runtime');

  const readme = read('src-tauri/binaries/README.md');
  assert.ok(readme.includes('workbuddy2api-core') && readme.includes('build-sidecar.mjs'));

  const buildScript = read('scripts/build-sidecar.mjs');
  for (const needle of ['wb2a-sidecar', 'workbuddy2api-core', '--locked', 'CARGO_BUILD_TARGET']) {
    assert.ok(buildScript.includes(needle), `scripts/build-sidecar.mjs 缺少 ${needle}`);
  }
});

test('release.yml 在打包前构建 Rust 边车，且不包含任何 Python 步骤', () => {
  assert.ok(!releaseCode.includes('prepare_bundle_runtime'), 'release.yml 不应调用 prepare_bundle_runtime');
  assert.ok(!/setup-python|python\b|pytest/i.test(releaseCode), 'release.yml 不应再依赖 Python');
  const sidecarAt = releaseCode.indexOf('npm run build:sidecar');
  const buildAt = releaseCode.indexOf('npm run tauri build');
  assert.ok(sidecarAt !== -1 && buildAt !== -1 && sidecarAt < buildAt);

  const step = stepContaining('npm run build:sidecar');
  assert.match(step, /if:\s*runner\.os\s*==\s*'Windows'/);
  assert.ok(!/continue-on-error:\s*true/.test(step));
});

test('ci.yml 仅跑 Windows 检查，使用 Node + Rust，且无 Python / Linux / tauri build', () => {
  assert.ok(!/ubuntu-latest|checks-linux/i.test(ciCode), 'ci.yml 不应再保留 Linux job');
  assert.ok(!/setup-python|pip\s+install|pytest|\.py\b/i.test(ciCode), 'ci.yml 不应再依赖 Python / pytest');
  assert.ok(!/tauri\s+build/.test(ciCode), 'ci.yml 仍不得出现 tauri build');
  assert.ok(ciCode.includes('build-sidecar.mjs --dev'), 'ci.yml 应预编译 dev sidecar');
  assert.ok(ciCode.includes('node scripts/check-premarked-sync.mjs'), 'ci.yml 应运行 Node 版三真源同步校验');
});

test('边车二进制产物目录被 .gitignore 排除（仅保留占位 README.md）', () => {
  const gitignore = read('.gitignore');
  assert.match(gitignore, /^src-tauri\/binaries\/\*/m);
  assert.match(gitignore, /^!src-tauri\/binaries\/README\.md/m);
  const lines = gitignore
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith('#'));
  assert.ok(lines.every((l) => !l.includes('src-tauri/runtime')), '.gitignore 不应保留 src-tauri/runtime 规则');
});
