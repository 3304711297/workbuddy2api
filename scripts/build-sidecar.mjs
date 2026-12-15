#!/usr/bin/env node
/**
 * Build the Rust reverse-proxy sidecar (`wb2a-sidecar` -> `workbuddy2api-core`)
 * and stage it under `src-tauri/binaries/workbuddy2api-core-<target-triple>[.exe]`
 * as expected by Tauri's `bundle.externalBin`.
 */
import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, statSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const BIN_DIR = join(ROOT, 'src-tauri', 'binaries');

function parseArgs(argv) {
  let release = false;
  let locked = true;
  let target = '';
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--release') release = true;
    else if (a === '--dev' || a === '--debug') release = false;
    else if (a === '--no-locked') locked = false;
    else if (a === '--target' && argv[i + 1]) {
      target = argv[i + 1];
      i += 1;
    }
  }
  return { release, locked, target };
}

function detectHostTriple() {
  const out = execFileSync('rustc', ['-vV'], { cwd: ROOT, encoding: 'utf8' });
  const match = out.match(/^host:\s*(.+)$/m);
  if (!match) {
    throw new Error(`Unable to determine Rust host target triple from:\n${out}`);
  }
  return match[1].trim();
}

function main() {
  const { release, locked, target } = parseArgs(process.argv.slice(2));
  const triple = target || process.env.CARGO_BUILD_TARGET || detectHostTriple();
  const isWin = triple.includes('windows');
  const exeSuffix = isWin ? '.exe' : '';
  const profileDir = release ? 'release' : 'debug';

  const cargoArgs = ['build', '-p', 'wb2a-sidecar'];
  if (release) cargoArgs.push('--release');
  if (locked) cargoArgs.push('--locked');
  if (target) cargoArgs.push('--target', target);

  execFileSync('cargo', cargoArgs, { cwd: ROOT, stdio: 'inherit' });

  const candidates = target
    ? [
        join(ROOT, 'src-tauri', 'target', target, profileDir, `workbuddy2api-core${exeSuffix}`),
        join(ROOT, 'src-tauri', 'target', profileDir, `workbuddy2api-core${exeSuffix}`),
      ]
    : [join(ROOT, 'src-tauri', 'target', profileDir, `workbuddy2api-core${exeSuffix}`)];

  const built = candidates.find((p) => existsSync(p));
  if (!built) {
    throw new Error(`Sidecar binary missing after build; checked:\n  ${candidates.join('\n  ')}`);
  }

  mkdirSync(BIN_DIR, { recursive: true });
  const dest = join(BIN_DIR, `workbuddy2api-core-${triple}${exeSuffix}`);
  copyFileSync(built, dest);
  const bytes = statSync(dest).size;
  console.log(`[build-sidecar] staged ${dest} (${bytes} bytes, profile=${profileDir})`);
}

main();
