import test from 'node:test';
import assert from 'node:assert/strict';

import { checkSource, lintSources } from '../tools/check-upstream.mjs';

test('lintSources validates schema and rejects malformed configs', () => {
  const valid = {
    sources: {
      'test-repo': {
        name: '测试仓库',
        repo: 'owner/test-repo',
        last_synced_commit: '12345678',
      },
    },
  };
  assert.deepEqual(lintSources(valid), []);

  assert.ok(lintSources([])[0].includes('根节点必须为 JSON 对象'));
  assert.ok(lintSources({})[0].includes("缺少非空的 'sources' 字典"));

  const errs = lintSources({ sources: { bad: { name: '缺少字段' } } });
  assert.ok(errs.some((e) => e.includes("缺少必填字段 'repo'")));
  assert.ok(errs.some((e) => e.includes("缺少必填字段 'last_synced_commit'")));
});

test('checkSource skips API calls for archived upstreams', async () => {
  const calls = [];
  const res = await checkSource(
    'archived',
    {
      repo: 'owner/retired',
      branch: 'main',
      archived: true,
      last_synced_commit: '73a7560e',
      name: '已停更上游',
    },
    'fake-token',
    async (url) => {
      calls.push(url);
      return [null, 500];
    }
  );
  assert.equal(res.status, 'archived');
  assert.equal(res.has_update, false);
  assert.equal(res.latest_commit, 'N/A');
  assert.equal(res.last_commit, '73a7560e');
  assert.deepEqual(calls, []);
});

test('checkSource handles query failure, update detection, and 404 recovery', async () => {
  const failRes = await checkSource(
    'test',
    { repo: 'owner/repo', last_synced_commit: 'abcdef12', name: '测试' },
    'fake-token',
    async () => null
  );
  assert.equal(failRes.status, 'query_failed');
  assert.equal(failRes.has_update, false);
  assert.equal(failRes.latest_commit, 'N/A');

  const sampleCommits = [
    {
      sha: '9999999912345678',
      commit: {
        message: 'feat: new feature',
        committer: { date: '2026-09-17T00:00:00Z' },
      },
    },
  ];
  const updRes = await checkSource(
    'test',
    { repo: 'owner/repo', last_synced_commit: '11111111', name: '测试' },
    'fake-token',
    async () => sampleCommits
  );
  assert.equal(updRes.status, 'updated');
  assert.equal(updRes.has_update, true);
  assert.equal(updRes.latest_commit, '99999999');
  assert.ok(updRes.compare_url.includes('compare/11111111...99999999'));

  const notFoundRes = await checkSource(
    'wb2api-upstream-sliverkiss',
    { repo: 'Sliverkiss/workbuddy2api', last_synced_commit: '9a26ae7a', name: 'Sliverkiss 原版' },
    'fake-token',
    async () => [null, 404]
  );
  assert.equal(notFoundRes.status, 'not_found');
  assert.equal(notFoundRes.has_update, false);
  assert.equal(notFoundRes.last_commit, '9a26ae7a');
  assert.equal(notFoundRes.latest_commit, 'N/A');
  assert.ok(notFoundRes.commit_msg.includes('404'));

  const restoredCommits = [
    {
      sha: 'bbbbbbbb12345678',
      commit: {
        message: 'feat: repo restored with update',
        committer: { date: '2026-09-25T10:00:00Z' },
      },
    },
  ];
  const restoredRes = await checkSource(
    'wb2api-upstream-sliverkiss',
    { repo: 'Sliverkiss/workbuddy2api', last_synced_commit: '9a26ae7a', name: 'Sliverkiss 原版' },
    'fake-token',
    async () => [restoredCommits, 200]
  );
  assert.equal(restoredRes.status, 'updated');
  assert.equal(restoredRes.has_update, true);
  assert.equal(restoredRes.latest_commit, 'bbbbbbbb');
  assert.ok(restoredRes.compare_url.includes('compare/9a26ae7a...bbbbbbbb'));
});
