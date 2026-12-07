export interface CommitGroup {
  id: string;
  label: string;
  items: string[];
}

export interface ParsedCommitHeader {
  breaking: boolean;
  scope: string | null;
  subject: string;
  type: string | null;
}

const GROUP_META: Record<string, { label: string; order: number }> = {
  new: { label: '新增', order: 0 },
  fixed: { label: '修复', order: 1 },
  faster: { label: '性能', order: 2 },
  improved: { label: '改进', order: 3 },
  other: { label: '其它改动', order: 4 },
};

const TYPE_TO_GROUP: Record<string, string> = {
  feat: 'new',
  feature: 'new',
  fix: 'fixed',
  bugfix: 'fixed',
  hotfix: 'fixed',
  revert: 'fixed',
  perf: 'faster',
  performance: 'faster',
  refactor: 'improved',
  a11y: 'improved',
  ui: 'improved',
  ux: 'improved',
};

export const HIDDEN_TYPES = new Set([
  'build',
  'chore',
  'ci',
  'dep',
  'deps',
  'doc',
  'docs',
  'lint',
  'release',
  'style',
  'test',
  'tests',
  'wip',
]);

export const FALLBACK_GROUP: CommitGroup = {
  id: 'other',
  items: ['本次更新包含若干改进与修复'],
  label: '本次更新',
};

const CONVENTIONAL_HEADER = /^([a-zA-Z][a-zA-Z0-9_-]*)(?:\(([^)]+)\))?(!)?:\s+(.+)$/;

export function parseCommitHeader(raw: string): ParsedCommitHeader {
  const header = String(raw ?? '').split(/\r?\n/, 1)[0].trim();
  if (!header) return { breaking: false, scope: null, subject: '', type: null };

  const match = CONVENTIONAL_HEADER.exec(header);
  if (!match) return { breaking: false, scope: null, subject: header, type: null };

  return {
    breaking: Boolean(match[3]),
    scope: match[2] ?? null,
    subject: match[4].trim(),
    type: match[1].toLowerCase(),
  };
}

function tidySubject(subject: string): string {
  return String(subject ?? '').replace(/\s+/g, ' ').replace(/[.;,\s]+$/, '').trim();
}

export function buildCommitChangelog(
  commits: ReadonlyArray<{ summary?: string }> | null | undefined,
  options: { maxGroups?: number; maxPerGroup?: number; maxTotal?: number } = {}
): CommitGroup[] {
  const { maxGroups = 3, maxPerGroup = 4, maxTotal = 6 } = options;
  const groups = new Map<string, string[]>();
  const seen = new Set<string>();
  let total = 0;

  for (const commit of commits ?? []) {
    if (total >= maxTotal) break;

    const parsed = parseCommitHeader(commit?.summary ?? '');
    if (parsed.type && HIDDEN_TYPES.has(parsed.type)) continue;

    const groupId = parsed.type ? (TYPE_TO_GROUP[parsed.type] ?? 'other') : 'other';
    const subject = tidySubject(parsed.subject);
    if (!subject) continue;

    const dedupeKey = subject.toLowerCase();
    if (seen.has(dedupeKey)) continue;

    const bucket = groups.get(groupId) ?? [];
    if (bucket.length >= maxPerGroup) continue;

    bucket.push(subject);
    groups.set(groupId, bucket);
    seen.add(dedupeKey);
    total += 1;
  }

  const result = Array.from(groups.entries())
    .map(([id, items]) => ({ id, items, label: GROUP_META[id].label, order: GROUP_META[id].order }))
    .sort((a, b) => a.order - b.order)
    .slice(0, maxGroups)
    .map(({ id, items, label }) => ({ id, items, label }));

  return result.length === 0 ? [{ ...FALLBACK_GROUP, items: [...FALLBACK_GROUP.items] }] : result;
}

export function totalItems(groups: readonly CommitGroup[] | null | undefined): number {
  return (groups ?? []).reduce((sum, g) => sum + g.items.length, 0);
}
