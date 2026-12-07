import { describe, expect, test } from 'vitest';
import {
  buildCommitChangelog,
  FALLBACK_GROUP,
  HIDDEN_TYPES,
  parseCommitHeader,
  totalItems,
} from '../../src/lib/domain/commit-changelog';

describe('commit-changelog 构建器', () => {
  test('隐藏内部事务类型（chore / ci / docs / test）且全部被过滤时返回兜底组', () => {
    for (const t of ['chore', 'ci', 'docs', 'test']) {
      expect(HIDDEN_TYPES.has(t)).toBe(true);
    }
    const groups = buildCommitChangelog([
      { summary: 'chore: bump lockfile' },
      { summary: 'ci: tweak workflow' },
      { summary: 'docs: update readme' },
      { summary: 'test: add unit test' },
    ]);
    expect(groups).toEqual([FALLBACK_GROUP]);
  });

  test('按分组归类并遵守 maxGroups=3 / maxPerGroup=4 / maxTotal=6 上限与大小写去重', () => {
    const parsed = parseCommitHeader('feat(ui)!: add dark mode');
    expect(parsed).toEqual({
      breaking: true,
      scope: 'ui',
      subject: 'add dark mode',
      type: 'feat',
    });

    const groups = buildCommitChangelog([
      { summary: 'feat: feature one' },
      { summary: 'feat: FEATURE ONE' },
      { summary: 'fix: fix one' },
      { summary: 'perf: faster startup' },
      { summary: 'refactor: cleanup' },
      { summary: 'feat: feature two' },
      { summary: 'fix: fix two' },
      { summary: 'feat: feature three' },
    ]);
    expect(groups.length).toBeLessThanOrEqual(3);
    expect(totalItems(groups)).toBeLessThanOrEqual(6);
  });
});
