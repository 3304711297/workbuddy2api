#!/usr/bin/env node
/**
 * Build the Rust reverse-proxy sidecar (`wb2a-sidecar` -> `workbuddy2api-core`)
 * and stage it under `src-tauri/binaries/workbuddy2api-core-<target-triple>[.exe]`
 * as expected by Tauri's `bundle.externalBin`.
 */
import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, statSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const ROOT = join(dirname(__filename), '..');
const BIN_DIR = join(ROOT, 'src-tauri', 'binaries');

export function parseArgs(argv) {
  let release = false;
  let locked = true;
  let target = '';
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--release') release = true;
    else if (a === '--dev' || a === '--debug') release = false;
    else if (a === '--no-locked') locked = false;
    else if (a.startsWith('--target=')) {
      target = a.slice('--target='.length).trim();
    } else if (a === '--target' && argv[i + 1]) {
      target = argv[i + 1].trim();
      i += 1;
    }
  }
  return { release, locked, target };
}

export function detectHostTriple() {
  const out = execFileSync('rustc', ['-vV'], { cwd: ROOT, encoding: 'utf8' });
  const match = out.match(/^host:\s*(.+)$/m);
  if (!match) {
    throw new Error(`Unable to determine Rust host target triple from:\n${out}`);
  }
  return match[1].trim();
}

export function resolveBuildPlan({
  release = false,
  locked = true,
  target = '',
  env = process.env,
  hostTriple = '',
} = {}) {
  const explicitTarget = (target || env.CARGO_BUILD_TARGET || '').trim();
  const triple = explicitTarget || hostTriple || detectHostTriple();
  const isWin = triple.includes('windows');
  const exeSuffix = isWin ? '.exe' : '';
  const profileDir = release ? 'release' : 'debug';
  const targetRoot = (env.CARGO_TARGET_DIR || '').trim() || join(ROOT, 'src-tauri', 'target');

  const cargoArgs = ['build', '-p', 'wb2a-sidecar'];
  if (release) cargoArgs.push('--release');
  if (locked) cargoArgs.push('--locked');
  if (explicitTarget) cargoArgs.push('--target', explicitTarget);

  const binName = `workbuddy2api-core${exeSuffix}`;
  const candidates = explicitTarget
    ? [join(targetRoot, explicitTarget, profileDir, binName)]
    : [join(targetRoot, profileDir, binName)];

  const destName = `workbuddy2api-core-${triple}${exeSuffix}`;
  return { explicitTarget, triple, profileDir, cargoArgs, candidates, destName };
}

function main() {
  const parsed = parseArgs(process.argv.slice(2));
  const { triple, profileDir, cargoArgs, candidates, destName } = resolveBuildPlan(parsed);

  execFileSync('cargo', cargoArgs, { cwd: ROOT, stdio: 'inherit' });

  const built = candidates.find((p) => existsSync(p));
  if (!built) {
    throw new Error(`Sidecar binary missing after build; checked:\n  ${candidates.join('\n  ')}`);
  }

  mkdirSync(BIN_DIR, { recursive: true });
  const dest = join(BIN_DIR, destName);
  copyFileSync(built, dest);
  const bytes = statSync(dest).size;
  console.log(
    `[build-sidecar] staged ${dest} (${bytes} bytes, target=${triple}, profile=${profileDir})`
  );
}

const isMain = process.argv[1] && resolve(process.argv[1]) === __filename;
if (isMain) {
  main();
}
