// 安装包、Rust sidecar 打包与 CI 无 Python 化契约
//
// 本文件锁五件事：
//   ① release.yml 必须在 `npm run tauri build` 前执行 `npm run build:sidecar`，仅限 Windows 且禁止 continue-on-error；
//   ② tauri.conf.json 仅打包 `binaries/workbuddy2api-core` 与 `{"../turing_helper.cjs": "turing_helper.cjs"}`；
//   ③ ci.yml 通过 workflow_call 兼任发版前测试门禁，含 Windows 全量检查与轻量 ubuntu-latest 核心检查（无 Python / 无 tauri build）；
//   ④ 已退役的 Python 内核模块、src-tauri/runtime/、prepare_bundle_runtime.py 不得回流仓库；
//   ⑤ `.gitignore` 忽略 `src-tauri/binaries/*` 产物但保留 `!src-tauri/binaries/README.md`。

import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, resolveBuildPlan } from '../scripts/build-sidecar.mjs';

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

test('ci.yml 覆盖 Windows 全量与轻量 ubuntu-latest 核心检查，使用 Node + Rust，无 Python / tauri build', () => {
  assert.match(ciCode, /workflow_call:/, 'ci.yml 应开放 workflow_call 供 release.yml 复用');
  assert.match(ciCode, /runs-on:\s*windows-latest/, 'ci.yml 必须保留 windows-latest 检查');
  assert.match(ciCode, /runs-on:\s*ubuntu-latest/, 'ci.yml 应保留轻量 ubuntu-latest 核心检查');
  assert.match(
    ciCode,
    /cargo clippy --workspace --exclude workbuddy2api --all-targets --locked -- -D warnings/,
    'Linux job 应对除 Tauri GUI 宿主外的所有 crate 执行严格 clippy'
  );
  assert.match(
    ciCode,
    /cargo test --workspace --exclude workbuddy2api --locked/,
    'Linux job 应对除 Tauri GUI 宿主外的所有 crate 执行 cargo test'
  );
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

test('build-sidecar.mjs 将 CARGO_BUILD_TARGET 与 --target 一致作用于 cargo 参数与产物查找路径', () => {
  const fromEnv = resolveBuildPlan({
    release: true,
    locked: true,
    target: '',
    env: { CARGO_BUILD_TARGET: 'x86_64-unknown-linux-musl' },
    hostTriple: 'x86_64-pc-windows-msvc',
  });
  assert.equal(fromEnv.triple, 'x86_64-unknown-linux-musl');
  assert.deepEqual(fromEnv.cargoArgs, [
    'build',
    '-p',
    'wb2a-sidecar',
    '--release',
    '--locked',
    '--target',
    'x86_64-unknown-linux-musl',
  ]);
  assert.equal(fromEnv.candidates.length, 1);
  assert.match(
    fromEnv.candidates[0].replaceAll('\\', '/'),
    /src-tauri\/target\/x86_64-unknown-linux-musl\/release\/workbuddy2api-core$/
  );
  assert.equal(fromEnv.destName, 'workbuddy2api-core-x86_64-unknown-linux-musl');

  const cliOverridesEnv = resolveBuildPlan({
    release: false,
    locked: true,
    target: 'aarch64-pc-windows-msvc',
    env: { CARGO_BUILD_TARGET: 'x86_64-pc-windows-msvc' },
    hostTriple: 'x86_64-pc-windows-msvc',
  });
  assert.equal(cliOverridesEnv.triple, 'aarch64-pc-windows-msvc');
  assert.ok(cliOverridesEnv.cargoArgs.includes('aarch64-pc-windows-msvc'));
  assert.match(
    cliOverridesEnv.candidates[0].replaceAll('\\', '/'),
    /aarch64-pc-windows-msvc\/debug\/workbuddy2api-core\.exe$/
  );

  const defaultHost = resolveBuildPlan({
    release: false,
    locked: true,
    target: '',
    env: {},
    hostTriple: 'x86_64-pc-windows-msvc',
  });
  assert.equal(defaultHost.triple, 'x86_64-pc-windows-msvc');
  assert.ok(!defaultHost.cargoArgs.includes('--target'));
  assert.deepEqual(parseArgs(['--release', '--target', 'aarch64-unknown-linux-gnu']), {
    release: true,
    locked: true,
    target: 'aarch64-unknown-linux-gnu',
  });
});
