import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  ArtifactError,
  assertPayloadEntries,
  main,
  verifyArtifact,
} from '../scripts/verify-build-artifact.mjs';

function withTempDir(fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wb2a-verify-'));
  try {
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function makeArtifact(dir, payload, assetName = 'index-ABC123.js') {
  const exe = path.join(dir, 'workbuddy2api.exe');
  fs.writeFileSync(exe, payload);
  const assets = path.join(dir, 'assets');
  fs.mkdirSync(assets);
  fs.writeFileSync(path.join(assets, assetName), '// bundled', 'utf8');
  return { exe, assets };
}

function makeFakeBundle(dir) {
  const bundle = path.join(dir, 'bundle');
  fs.mkdirSync(bundle, { recursive: true });
  fs.writeFileSync(path.join(bundle, 'workbuddy2api_0.0.0_x64-setup.exe'), Buffer.from('MZ'));
  return bundle;
}

const isAscii = (s) => /^[\x00-\x7f]*$/.test(s);

test('assertPayloadEntries accepts sidecar and turing helper', () => {
  assertPayloadEntries(['workbuddy2api.exe', 'turing_helper.cjs', 'workbuddy2api-core.exe']);
  assertPayloadEntries(['turing_helper.cjs', 'binaries/workbuddy2api-core.exe']);
});

test('assertPayloadEntries rejects missing helper or sidecar', () => {
  assert.throws(
    () => assertPayloadEntries(['workbuddy2api.exe', 'workbuddy2api-core.exe']),
    (err) => err instanceof ArtifactError && err.message.includes('turing_helper.cjs')
  );
  assert.throws(
    () => assertPayloadEntries(['workbuddy2api.exe', 'turing_helper.cjs']),
    (err) => err instanceof ArtifactError && err.message.includes('workbuddy2api-core.exe')
  );
});

test('verifyArtifact checks size, embedded asset filename, non-empty assets dir, and sha', () => {
  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.concat([Buffer.alloc(256, 0x78), Buffer.from('index-ABC123.js')]));
    assert.doesNotThrow(() => verifyArtifact(exe, assets, { minSize: 128 }));
  });

  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.from('tinyindex-ABC123.js'));
    assert.throws(
      () => verifyArtifact(exe, assets, { minSize: 128 }),
      (err) => err instanceof ArtifactError && err.message.includes('size')
    );
  });

  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.alloc(256, 0x78));
    assert.throws(
      () => verifyArtifact(exe, assets, { minSize: 128 }),
      (err) => err instanceof ArtifactError && err.message.includes('frontend')
    );
  });

  withTempDir((dir) => {
    const exe = path.join(dir, 'workbuddy2api.exe');
    fs.writeFileSync(exe, Buffer.alloc(256, 0x78));
    const assets = path.join(dir, 'assets');
    fs.mkdirSync(assets);
    assert.throws(
      () => verifyArtifact(exe, assets, { minSize: 128 }),
      (err) => err instanceof ArtifactError && err.message.includes('assets')
    );
  });

  withTempDir((dir) => {
    const sha = '0123456789abcdef0123456789abcdef01234567';
    const { exe, assets } = makeArtifact(
      dir,
      Buffer.concat([Buffer.alloc(256, 0x78), Buffer.from('index-ABC123.js'), Buffer.from(sha)])
    );
    assert.doesNotThrow(() => verifyArtifact(exe, assets, { minSize: 128, buildSha: sha }));
    assert.throws(
      () => verifyArtifact(exe, assets, { minSize: 128, buildSha: 'f'.repeat(40) }),
      (err) => err instanceof ArtifactError && err.message.includes('sha')
    );
  });
});

test('main emits ASCII logs and exits zero/non-zero matching artifact validity', () => {
  const captureMain = (opts) => {
    const logs = [];
    const errs = [];
    const origLog = console.log;
    const origErr = console.error;
    console.log = (...a) => logs.push(a.join(' '));
    console.error = (...a) => errs.push(a.join(' '));
    try {
      const code = main(opts);
      return { code, out: logs.join('\n'), err: errs.join('\n') };
    } finally {
      console.log = origLog;
      console.error = origErr;
    }
  };

  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.concat([Buffer.alloc(256, 0x78), Buffer.from('index-ABC123.js')]));
    const bundle = makeFakeBundle(dir);
    const res = captureMain({
      exe,
      assetsDir: assets,
      minSize: 128,
      nsisDir: bundle,
      getSha: () => null,
      read7z: () => ['turing_helper.cjs', 'workbuddy2api-core.exe'],
    });
    assert.equal(res.code, 0);
    assert.ok(res.out.includes('[OK]'));
    assert.ok(isAscii(res.out), 'Windows runner 控制台可能是 cp1252，日志必须纯 ASCII');
  });

  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.from('tiny'));
    const bundle = makeFakeBundle(dir);
    const res = captureMain({
      exe,
      assetsDir: assets,
      minSize: 128,
      nsisDir: bundle,
      getSha: () => null,
      read7z: () => ['turing_helper.cjs', 'workbuddy2api-core.exe'],
    });
    assert.notEqual(res.code, 0);
    assert.ok(res.err.includes('[FAIL]'));
    assert.ok(isAscii(res.err));
  });

  withTempDir((dir) => {
    const { exe, assets } = makeArtifact(dir, Buffer.concat([Buffer.alloc(256, 0x78), Buffer.from('index-ABC123.js')]));
    const bundle = makeFakeBundle(dir);
    const res = captureMain({
      exe,
      assetsDir: assets,
      minSize: 128,
      nsisDir: bundle,
      getSha: () => null,
      read7z: () => ['workbuddy2api.exe', 'turing_helper.cjs'],
    });
    assert.notEqual(res.code, 0);
    assert.ok(res.err.includes('workbuddy2api-core.exe'));
    assert.ok(isAscii(res.err));
  });
});
