// 发版工作流必须先构建并放置 Rust 反代边车（workbuddy2api-core）再打包
//
// 本文件锁四件事：
//   ① release.yml 必须在 `npm run tauri build` 前执行 `npm run build:sidecar`，且禁止 continue-on-error；
//   ② 边车构建步骤仅限 Windows runner；
//   ③ ci.yml 保持轻量（只通过 `node scripts/build-sidecar.mjs --dev` 备妥测试/check 所需边车，绝不执行 `tauri build`）；
//   ④ `.gitignore` 忽略 `src-tauri/binaries/*` 产物但保留 `README.md`，避免几十 MB 二进制误入库。

import test from 'node:test';
import assert from 'node:assert';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const releaseYml = readFileSync(join(root, '.github', 'workflows', 'release.yml'), 'utf8');
const ciYml = readFileSync(join(root, '.github', 'workflows', 'ci.yml'), 'utf8');

const stripYamlComments = (src) =>
  src
    .split(/\r?\n/)
    .filter((line) => !/^\s*#/.test(line))
    .join('\n');

const releaseCode = stripYamlComments(releaseYml);
const ciCode = stripYamlComments(ciYml);

/** 按 `      - ` 切出 release.yml 的 step 块，便于断言「某个 step 自己」的属性。 */
const releaseSteps = releaseCode
  .split(/\r?\n(?=\s{6}-\s)/)
  .filter((block) => /^\s{6}-\s/.test(block));

const stepContaining = (needle) => {
  const step = releaseSteps.find((block) => block.includes(needle));
  assert.ok(step, `release.yml 缺少包含 ${needle} 的步骤`);
  return step;
};

test('release.yml 在打包前构建 Rust 边车，且已清理旧 Python 运行时准备脚本', () => {
  assert.ok(
    !releaseCode.includes('prepare_bundle_runtime'),
    'release.yml 不应再调用已下线的 scripts/prepare_bundle_runtime.py'
  );
  const sidecarAt = releaseCode.indexOf('npm run build:sidecar');
  const buildAt = releaseCode.indexOf('npm run tauri build');
  assert.ok(sidecarAt !== -1, 'release.yml 未调用 npm run build:sidecar：安装包会缺少边车内核');
  assert.ok(buildAt !== -1, 'release.yml 缺少 npm run tauri build');
  assert.ok(
    sidecarAt < buildAt,
    '构建边车必须在 npm run tauri build 之前：tauri 只在打包那一刻取 externalBin'
  );
});

test('构建边车的步骤仅限 Windows runner', () => {
  const step = stepContaining('npm run build:sidecar');
  assert.match(
    step,
    /if:\s*runner\.os\s*==\s*'Windows'/,
    "边车打包步骤必须带 if: runner.os == 'Windows'"
  );
});

test('构建边车失败必须中止发版（禁止 continue-on-error）', () => {
  const step = stepContaining('npm run build:sidecar');
  assert.ok(
    !/continue-on-error:\s*true/.test(step),
    '边车构建步骤不得 continue-on-error：失败时发版会悄悄产出缺内核的安装包'
  );
});

test('ci.yml 使用 dev 边车并保持不打包', () => {
  assert.ok(
    !/prepare_bundle_runtime/.test(ciCode),
    'ci.yml 不应包含已下线的 prepare_bundle_runtime'
  );
  assert.ok(
    ciCode.includes('build-sidecar.mjs --dev'),
    'ci.yml 应在 checks 前用 node scripts/build-sidecar.mjs --dev 准备 sidecar'
  );
  assert.ok(
    !/tauri\s+build/.test(ciCode),
    'ci.yml 仍不得出现 tauri build（既有反向断言：日常 CI 只检查、不打包）'
  );
});

test('边车二进制产物目录被 .gitignore 排除（仅保留占位 README.md）', () => {
  const gitignore = readFileSync(join(root, '.gitignore'), 'utf8');
  assert.match(
    gitignore,
    /^src-tauri\/binaries\/\*/m,
    '缺少 src-tauri/binaries/* 的忽略规则：误提交构建出的二进制会膨胀仓库'
  );
  assert.match(
    gitignore,
    /^!src-tauri\/binaries\/README\.md/m,
    '必须反选 !src-tauri/binaries/README.md，确保干净 clone 上 externalBin 目录占位存在'
  );
});
