import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { buildReportMarkdown, checkSource, lintSources } from '../tools/check-upstream.mjs';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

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

test('buildReportMarkdown only shows updated repos and enforces THIRD_PARTY_NOTICES rule', () => {
  const md = buildReportMarkdown({
    nowStr: '2026-12-22 12:30',
    updates: [
      {
        name: '活跃上游',
        repo: 'owner/active-repo',
        last_commit: '11111111',
        latest_commit: '22222222',
        commit_date: '2026-12-22',
        commit_msg: 'fix: handle edge case',
        compare_url: 'https://github.com/owner/active-repo/compare/11111111...22222222',
        absorbed: '不应出现的吸收文本',
        note: '不应出现的历史评估长文',
      },
    ],
    failures: [
      { repo: 'owner/flaky-repo', last_commit: '33333333' },
    ],
    notFoundList: [
      { repo: 'owner/gone-repo', last_commit: '44444444' },
    ],
  });

  assert.ok(md.includes('owner/active-repo'));
  assert.ok(md.includes('https://github.com/owner/active-repo/compare/11111111...22222222'));
  assert.ok(md.includes('THIRD_PARTY_NOTICES.md'));
  assert.ok(md.includes('https://github.com/3304711297/workbuddy2api/blob/main/THIRD_PARTY_NOTICES.md'));
  assert.ok(md.includes('若吸收新改动，必须同步更新'));
  assert.ok(!md.includes('本地已吸收'));
  assert.ok(!md.includes('不应出现的吸收文本'));
  assert.ok(!md.includes('不应出现的历史评估长文'));
  assert.ok(!md.includes('监控关注点'));
  assert.ok(!md.includes('一致（无未评估新提交）'));
  assert.ok(md.includes('owner/flaky-repo'));
  assert.ok(md.includes('owner/gone-repo'));
  assert.ok(md.includes('待跟进项目数：1'));
  assert.ok(md.includes('查询失败数：1'));
  assert.ok(md.includes('新 404 待迁出：1'));

  const emptyMd = buildReportMarkdown({ nowStr: '2026-12-22 12:30' });
  assert.ok(emptyMd.includes('本次巡检无活跃仓库产生新提交'));
  assert.ok(emptyMd.includes('待跟进项目数：0'));
  assert.ok(!emptyMd.includes('## 概览'));
});

test('upstream-sources.json excludes archived/404 repos and absorbed fields, README omits external projects', () => {
  const sourcesData = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, 'tools', 'upstream-sources.json'), 'utf8')
  );
  const notices = fs.readFileSync(path.join(REPO_ROOT, 'THIRD_PARTY_NOTICES.md'), 'utf8');
  const readme = fs.readFileSync(path.join(REPO_ROOT, 'README.md'), 'utf8');

  const retiredRepos = [
    'linguo2625469/workbuddy2api-panel',
    'zx-yk/workbuddy2api-panel',
    'neipor/codebuddy-cli2api',
  ];
  for (const [sid, cfg] of Object.entries(sourcesData.sources)) {
    assert.ok(!cfg.archived, `${sid} 不应再保留在活跃清单中`);
    assert.ok(!('absorbed' in cfg), `${sid} 不应再包含 absorbed 字段（统一维护于 THIRD_PARTY_NOTICES.md）`);
    assert.ok(!retiredRepos.includes(cfg.repo), `${cfg.repo} 已归档或 404，应移至 THIRD_PARTY_NOTICES.md`);
  }
  for (const repo of retiredRepos) {
    assert.ok(notices.includes(repo), `THIRD_PARTY_NOTICES.md 缺少归档/404 仓库记录：${repo}`);
  }
  assert.ok(!readme.includes('致谢与生态溯源'));
  assert.ok(!readme.includes('HanHan666666/codebuddy2openai'));
  assert.ok(!readme.includes('EasyCLIProxyAPI'));
  assert.ok(!readme.includes('xiaofan6ya'));
  assert.ok(!readme.includes('DistPub'));
  assert.ok(!readme.includes('IceeAn'));
  assert.ok(!readme.includes('ardeyouxipianyi'));
  assert.ok(!readme.includes('jlcodes99'));
  assert.ok(!readme.includes('ShouZhuo0413'));
  assert.ok(!readme.includes('hawklithm'));
  assert.ok(!readme.includes('momo0410'));
  assert.ok(!readme.includes('iuuuuuuuu'));
  assert.ok(!readme.includes('linguo2625469'));
  assert.ok(!readme.includes('HanawaBanana'));
  assert.ok(!readme.includes('turbomind66'));
  assert.ok(!readme.includes('orangeboyChen'));
  assert.ok(!readme.includes('neipor'));
  assert.ok(!readme.includes('baiyea'));
  assert.ok(!readme.includes('renp666'));
  assert.ok(readme.includes('THIRD_PARTY_NOTICES.md'));
});
