#!/usr/bin/env node
/**
 * Verify the freshly built Tauri executable is not a frontend-less shell.
 *
 * The NSIS installer is an LZMA archive; checking its compressed size cannot
 * prove the main binary embeds the Vite bundle. Run this BEFORE checksum/release.
 *
 * All log output is intentionally ASCII: Windows runners may still use cp1252.
 */

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);

export const DEFAULT_EXE = path.join('src-tauri', 'target', 'release', 'workbuddy2api.exe');
export const DEFAULT_ASSETS_DIR = path.join('dist', 'assets');
export const DEFAULT_MIN_SIZE = 10 * 1024 * 1024;
export const DEFAULT_NSIS_DIR = path.join('src-tauri', 'target', 'release', 'bundle', 'nsis');
export const NSIS_SCRIPT_DIR = path.join('src-tauri', 'target', 'release', 'nsis');
export const REQUIRED_PAYLOAD = ['turing_helper.cjs', 'workbuddy2api-core.exe'];

export class ArtifactError extends Error {
  constructor(message) {
    super(message);
    this.name = 'ArtifactError';
  }
}

export function currentGitSha() {
  try {
    const sha = execFileSync('git', ['rev-parse', 'HEAD'], {
      stdio: ['ignore', 'pipe', 'ignore'],
      encoding: 'utf8',
    }).trim();
    if (sha.length === 40 && /^[0-9a-f]{40}$/i.test(sha)) {
      return sha;
    }
  } catch {
    return null;
  }
  return null;
}

export function verifyArtifact(
  exe,
  assetsDir,
  { minSize = DEFAULT_MIN_SIZE, buildSha = null } = {}
) {
  if (!fs.existsSync(exe) || !fs.statSync(exe).isFile()) {
    throw new ArtifactError(`artifact not found: ${exe}`);
  }
  const size = fs.statSync(exe).size;
  if (size < minSize) {
    throw new ArtifactError(`artifact size ${size} is below min_size ${minSize}`);
  }
  const data = fs.readFileSync(exe);
  if (!fs.existsSync(assetsDir) || !fs.statSync(assetsDir).isDirectory()) {
    throw new ArtifactError(`no js assets found under ${assetsDir}`);
  }
  const assetFiles = fs
    .readdirSync(assetsDir)
    .filter((f) => f.endsWith('.js'))
    .sort();
  if (assetFiles.length === 0) {
    throw new ArtifactError('no js assets found under dist/assets');
  }
  const matched = assetFiles.filter((name) => data.includes(Buffer.from(name, 'utf8')));
  if (matched.length === 0) {
    throw new ArtifactError('no frontend asset filename embedded in exe');
  }
  if (buildSha && !data.includes(Buffer.from(buildSha, 'utf8'))) {
    throw new ArtifactError(`build sha ${buildSha} not embedded in exe`);
  }
}

export function sevenZipCandidates() {
  return [
    '7z',
    '7za',
    'C:\\Program Files\\7-Zip\\7z.exe',
    'C:\\Program Files (x86)\\7-Zip\\7z.exe',
  ];
}

export function entriesFrom7z(setup) {
  for (const exe of sevenZipCandidates()) {
    try {
      const out = execFileSync(exe, ['l', '-slt', String(setup)], {
        stdio: ['ignore', 'pipe', 'ignore'],
        encoding: 'utf8',
      });
      const entries = out
        .split(/\r?\n/)
        .filter((line) => line.startsWith('Path = '))
        .map((line) => line.slice('Path = '.length).trim());
      if (entries.length > 0) {
        return entries;
      }
    } catch {
      continue;
    }
  }
  return null;
}

function findNsiScripts(dir) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...findNsiScripts(full));
    } else if (entry.name === 'installer.nsi') {
      out.push(full);
    }
  }
  return out.sort();
}

export function entriesFromNsi(scriptDir) {
  const scripts = findNsiScripts(scriptDir);
  if (scripts.length === 0) return null;
  const text = fs.readFileSync(scripts[scripts.length - 1], 'utf8');
  const lines = text
    .split(/\r?\n/)
    .map((line) => line.trim().replace(/^"+|"+$/g, ''))
    .filter((line) => line.includes('turing_helper.cjs') || line.includes('workbuddy2api-core'));
  return lines.length > 0 ? lines : null;
}

export function assertPayloadEntries(entries) {
  const normalized = entries.map((e) => String(e).replace(/\//g, '\\').toLowerCase());
  const missing = REQUIRED_PAYLOAD.filter((rel) => {
    const needle = rel.replace(/\//g, '\\').toLowerCase();
    return !normalized.some((p) => p.includes(needle));
  });
  if (missing.length > 0) {
    throw new ArtifactError(
      `installer payload missing ${missing.join(', ')} (run: npm run build:sidecar, then rebuild)`
    );
  }
}

export function verifyInstallerPayload(
  bundleDir = DEFAULT_NSIS_DIR,
  { read7z = entriesFrom7z, readNsi = entriesFromNsi, nsisScriptDir = NSIS_SCRIPT_DIR } = {}
) {
  if (!fs.existsSync(bundleDir) || !fs.statSync(bundleDir).isDirectory()) {
    throw new ArtifactError(`installer not found under ${bundleDir}`);
  }
  const installers = fs
    .readdirSync(bundleDir)
    .filter((f) => f.endsWith('.exe'))
    .sort()
    .map((f) => path.join(bundleDir, f));
  if (installers.length === 0) {
    throw new ArtifactError(`installer not found under ${bundleDir}`);
  }
  let entries = read7z(installers[0]);
  if (entries === null) {
    entries = readNsi(nsisScriptDir);
  }
  if (entries === null) {
    throw new ArtifactError(
      `cannot inspect installer payload: 7z unavailable and ${nsisScriptDir}/**/installer.nsi not found`
    );
  }
  assertPayloadEntries(entries);
}

export function main({
  exe = DEFAULT_EXE,
  assetsDir = DEFAULT_ASSETS_DIR,
  minSize = DEFAULT_MIN_SIZE,
  nsisDir = DEFAULT_NSIS_DIR,
  nsisScriptDir = NSIS_SCRIPT_DIR,
  getSha = currentGitSha,
  read7z = entriesFrom7z,
  readNsi = entriesFromNsi,
} = {}) {
  try {
    verifyArtifact(exe, assetsDir, { minSize, buildSha: getSha() });
    verifyInstallerPayload(nsisDir, { read7z, readNsi, nsisScriptDir });
  } catch (err) {
    const msg = err instanceof ArtifactError ? err.message : String(err);
    console.error(`[FAIL] ${msg}`);
    return 1;
  }
  console.log('[OK] artifact verified: size, frontend assets, build sha, installer payload (sidecar+helper)');
  return 0;
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  process.exitCode = main();
}
