import type { FallbackModelItem, ModelBadge } from '../api/types';

export const FALLBACK_MODELS: FallbackModelItem[] = [
  { id: 'glm-5.3-flash', target: 'glm-5.3-flash', ctx: '1,048,576 (1M)', tags: ['双端'] },
  { id: 'glm-5.3', target: 'glm-5.3', ctx: '1,048,576 (1M)', tags: ['双端'] },
  { id: 'glm-5.2', target: 'glm-5.2', ctx: '1,048,576 (1M)', tags: ['双端'] },
  { id: 'glm-5v-turbo', target: 'glm-5v-turbo', ctx: '1,048,576 (1M)', tags: ['双端'] },
  { id: 'kimi-k3', target: 'kimi-k3', ctx: '200,000 (200K)', tags: ['双端'] },
  { id: 'kimi-k2.7', target: 'kimi-k2.7', ctx: '200,000 (200K)', tags: ['双端'] },
  { id: 'deepseek-v4-pro', target: 'deepseek-v4-pro', ctx: '200,000 (200K)', tags: ['双端'] },
  { id: 'deepseek-v4-flash', target: 'deepseek-v4-flash', ctx: '200,000 (200K)', tags: ['双端'] },
  { id: 'hy4-preview', target: 'hy4-preview', ctx: '200,000 (200K)', tags: ['双端'] },
  { id: 'auto', target: 'auto', ctx: '1,048,576 (1M)', tags: ['双端'] },
];

export interface ModelMultiplierInput {
  id?: string;
  name?: string;
  credits?: unknown;
  credits_cn?: string | null;
  credits_intl?: string | null;
  tags?: readonly string[];
  tags_cn?: readonly string[] | null;
  tags_intl?: readonly string[] | null;
  badges?: readonly ModelBadge[];
  availability?: string;
}

export interface RegionalMultiplierEntry {
  region: 'cn' | 'intl';
  label: '国内' | '国际';
  display: MultiplierDisplay;
}

export interface RegionalMultiplierSummary {
  isSplit: boolean;
  entries: RegionalMultiplierEntry[];
}

export interface MultiplierInfo {
  base: number | null;
  effective: number | null;
  isNightFree: boolean;
  isNightDiscount: boolean;
  effectiveRateStatus: 'normal' | 'night_free' | 'night_discount' | 'unknown';
}

export interface MultiplierDisplay {
  kind: 'unknown' | 'unparsed' | 'free' | 'night_free_now' | 'night_free_day' | 'night_discount_now' | 'night_discount_day' | 'normal';
  primaryText: string;
  secondaryText: string | null;
  rawText: string;
  title?: string;
}

/** 仅剔除内部技术标签 craft，保留全部来源端与动态业务标签。 */
export function filterModelTags(tags: readonly string[] | null | undefined): string[] {
  return (tags ?? []).filter((t) => Boolean(t) && t.trim().toLowerCase() !== 'craft');
}

/** 判断是否处于夜间限免/折扣窗口（Asia/Shanghai 23:00–08:00）。 */
export function isNightWindowNow(date: Date = new Date()): boolean {
  const d = date instanceof Date && !Number.isNaN(date.getTime()) ? date : new Date();
  const cstHours = (d.getUTCHours() + 8) % 24;
  return cstHours >= 23 || cstHours < 8;
}

/** 距离下一个 23:00 / 08:00 (UTC+8) 边界的毫秒延迟（含 1000ms 越界缓冲）。 */
export function getNextWindowBoundaryDelayMs(now: Date = new Date()): number {
  const utcMs = now.getTime();
  const cur = new Date(utcMs);
  const y = cur.getUTCFullYear();
  const m = cur.getUTCMonth();
  const d = cur.getUTCDate();

  const targets: number[] = [];
  for (let offset = -1; offset <= 2; offset++) {
    targets.push(Date.UTC(y, m, d + offset, 0, 0, 0, 0));
    targets.push(Date.UTC(y, m, d + offset, 15, 0, 0, 0));
  }

  const future = targets.filter((t) => t > utcMs).sort((a, b) => a - b);
  const nextTarget = future[0] ?? utcMs + 3600 * 1000;
  return Math.max(1000, nextTarget - utcMs + 1000);
}

export function getModelMultiplierInfo(
  model: ModelMultiplierInput | null | undefined,
  now: Date = new Date()
): MultiplierInfo {
  if (!model || !model.credits || model.credits === '—') {
    return {
      base: null,
      effective: null,
      isNightFree: false,
      isNightDiscount: false,
      effectiveRateStatus: 'unknown',
    };
  }

  const tags = model.tags ?? [];
  const isNight = isNightWindowNow(now);
  const hasNightFree = tags.includes('夜间免费');
  const hasNightDiscount = tags.includes('夜间折扣');
  const match = String(model.credits).match(/(\d+(?:\.\d+)?)/);
  const base = match ? parseFloat(match[1]) : null;

  if (base === null) {
    return {
      base: null,
      effective: null,
      isNightFree: hasNightFree,
      isNightDiscount: hasNightDiscount,
      effectiveRateStatus: 'unknown',
    };
  }

  if (hasNightFree && isNight) {
    return {
      base,
      effective: 0,
      isNightFree: true,
      isNightDiscount: false,
      effectiveRateStatus: 'night_free',
    };
  }

  if (hasNightDiscount && isNight) {
    return {
      base,
      effective: base,
      isNightFree: false,
      isNightDiscount: true,
      effectiveRateStatus: 'night_discount',
    };
  }

  return {
    base,
    effective: base,
    isNightFree: hasNightFree,
    isNightDiscount: hasNightDiscount,
    effectiveRateStatus: 'normal',
  };
}

/** 三态数值倍率：正数=真实倍率，0=免费，null=未知（排序时始终置底，绝不返回 -1）。 */
export function getMultiplierNum(
  modelOrRaw: ModelMultiplierInput | string | number | null | undefined,
  now: Date = new Date()
): number | null {
  const model: ModelMultiplierInput | null =
    modelOrRaw && typeof modelOrRaw === 'object'
      ? modelOrRaw
      : modelOrRaw != null
        ? { credits: modelOrRaw }
        : null;
  if (!model || !model.credits || model.credits === '—') return null;
  const match = String(model.credits).match(/(\d+(?:\.\d+)?)/);
  const fallback = match ? parseFloat(match[1]) : null;
  const info = getModelMultiplierInfo(model, now);
  return info.effective !== null ? info.effective : fallback;
}

export function describeMultiplier(
  model: ModelMultiplierInput,
  now: Date = new Date()
): MultiplierDisplay {
  const raw = model.credits;
  if (!raw || raw === '—') {
    return { kind: 'unknown', primaryText: '—', secondaryText: null, rawText: '—' };
  }
  const match = String(raw).match(/(\d+(?:\.\d+)?)/);
  if (!match) {
    return { kind: 'unparsed', primaryText: String(raw), secondaryText: null, rawText: String(raw) };
  }
  const num = parseFloat(match[1]);
  const tags = model.tags ?? [];
  const isNight = isNightWindowNow(now);

  if (num === 0) {
    return { kind: 'free', primaryText: '免费 (0.00x)', secondaryText: null, rawText: match[1] };
  }
  if (tags.includes('夜间免费')) {
    return isNight
      ? {
          kind: 'night_free_now',
          primaryText: '免费 (0.00x)',
          secondaryText: `(🌙 限免中, 原 ${match[1]}x)`,
          rawText: match[1],
          title: '夜间限免时段 (23:00–08:00) 调用不扣积分',
        }
      : {
          kind: 'night_free_day',
          primaryText: `${match[1]}x`,
          secondaryText: '(🌙 夜间 0.00x)',
          rawText: match[1],
          title: '夜间 23:00–08:00 期间免积分',
        };
  }
  if (tags.includes('夜间折扣')) {
    return isNight
      ? {
          kind: 'night_discount_now',
          primaryText: `${match[1]}x`,
          secondaryText: '🌙 折扣生效中',
          rawText: match[1],
          title: '当前处于夜间时段，该模型享受专属折扣',
        }
      : {
          kind: 'night_discount_day',
          primaryText: `${match[1]}x`,
          secondaryText: '(🌙 夜间享折扣)',
          rawText: match[1],
          title: '夜间 23:00–08:00 享受夜间折扣',
        };
  }
  return { kind: 'normal', primaryText: `${match[1]}x`, secondaryText: null, rawText: match[1] };
}

function creditsCompareKey(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === '—') return 'unknown';
  const match = trimmed.match(/(\d+(?:\.\d+)?)/);
  return match ? `num:${parseFloat(match[1])}` : `raw:${trimmed}`;
}

/**
 * 解析模型的单端或双端计费倍率展示：
 * 双端都返回倍率且数值或夜间优惠不同时，同时输出「国内」「国际」两项，
 * 并严格按各自区域的 tags_cn / tags_intl 计算夜间优惠，防止串区误标。
 */
export function describeRegionalMultipliers(
  model: ModelMultiplierInput,
  now: Date = new Date()
): RegionalMultiplierSummary {
  const cnRaw = typeof model.credits_cn === 'string' ? model.credits_cn.trim() : '';
  const intlRaw = typeof model.credits_intl === 'string' ? model.credits_intl.trim() : '';
  const hasCn = cnRaw.length > 0;
  const hasIntl = intlRaw.length > 0;

  if (hasCn && hasIntl) {
    const cnDisplay = describeMultiplier(
      { ...model, credits: cnRaw, tags: model.tags_cn ?? [] },
      now
    );
    const intlDisplay = describeMultiplier(
      { ...model, credits: intlRaw, tags: model.tags_intl ?? [] },
      now
    );
    const sameRate = creditsCompareKey(cnRaw) === creditsCompareKey(intlRaw);
    const samePromo =
      cnDisplay.kind === intlDisplay.kind && cnDisplay.secondaryText === intlDisplay.secondaryText;

    if (sameRate && samePromo) {
      const merged = describeMultiplier(model, now);
      const parityHint = `国内版 ${cnDisplay.primaryText} / 国际版 ${intlDisplay.primaryText}（双端一致）`;
      return {
        isSplit: false,
        entries: [
          {
            region: 'cn',
            label: '国内',
            display: {
              ...merged,
              title: merged.title ? `${merged.title}（${parityHint}）` : parityHint,
            },
          },
        ],
      };
    }

    return {
      isSplit: true,
      entries: [
        { region: 'cn', label: '国内', display: cnDisplay },
        { region: 'intl', label: '国际', display: intlDisplay },
      ],
    };
  }

  return {
    isSplit: false,
    entries: [
      {
        region: hasIntl ? 'intl' : 'cn',
        label: hasIntl ? '国际' : '国内',
        display: describeMultiplier(model, now),
      },
    ],
  };
}

export function sortModels<T extends ModelMultiplierInput>(
  list: readonly T[],
  sortField: 'id' | 'credits' | null,
  sortOrder: 'asc' | 'desc' | null,
  now: Date = new Date()
): T[] {
  const out = [...list];
  if (sortField === 'id' && sortOrder) {
    out.sort((a, b) => {
      const cmp = (a.id ?? '').localeCompare(b.id ?? '');
      return sortOrder === 'asc' ? cmp : -cmp;
    });
  } else if (sortField === 'credits' && sortOrder) {
    out.sort((a, b) => {
      const va = getMultiplierNum(a, now);
      const vb = getMultiplierNum(b, now);
      if (va === null && vb === null) return (a.id ?? '').localeCompare(b.id ?? '');
      if (va === null) return 1;
      if (vb === null) return -1;
      const diff = vb - va;
      if (diff !== 0) return sortOrder === 'desc' ? diff : -diff;
      return (a.id ?? '').localeCompare(b.id ?? '');
    });
  }
  return out;
}

export function filterModels<T extends ModelMultiplierInput>(
  list: readonly T[],
  { query = '', tag = 'ALL' }: { query?: string; tag?: string }
): T[] {
  const q = query.trim().toLowerCase();
  return list.filter((m) => {
    if (tag !== 'ALL') {
      if (tag === '需授权') {
        if (m.availability !== 'unavailable') return false;
      } else if (!(m.tags ?? []).includes(tag)) {
        return false;
      }
    }
    if (q) {
      const idMatch = (m.id ?? '').toLowerCase().includes(q);
      const nameMatch = (m.name ?? '').toLowerCase().includes(q);
      if (!idMatch && !nameMatch) return false;
    }
    return true;
  });
}

export interface TagCountItem {
  tag: string;
  count: number;
}

export function computeTagCounts(list: readonly ModelMultiplierInput[]): TagCountItem[] {
  const counts: Record<string, number> = {};
  const unauthCount = list.filter((m) => m.availability === 'unavailable').length;
  if (unauthCount > 0) counts['需授权'] = unauthCount;
  for (const m of list) {
    for (const t of m.tags ?? []) {
      if (t) counts[t] = (counts[t] ?? 0) + 1;
    }
  }
  const priority: Record<string, number> = {
    需授权: 0,
    双端: 1,
    国内版: 2,
    国际版: 3,
    WorkBuddy: 4,
    CodeBuddy: 5,
  };
  return Object.keys(counts)
    .sort((a, b) => {
      const pa = priority[a] ?? 99;
      const pb = priority[b] ?? 99;
      if (pa !== pb) return pa - pb;
      return a.localeCompare(b);
    })
    .map((tag) => ({ tag, count: counts[tag] }));
}

export interface BadgeAppearance {
  text: string;
  title: string;
  variant: 'night_free' | 'night_discount' | 'limited_free' | 'exclusive' | 'intl' | 'cn' | 'dual' | 'default';
  customHexColor: string | null;
  active: boolean;
}

export function resolveBadgeAppearance(
  tag: string,
  model: ModelMultiplierInput | null | undefined,
  isNight: boolean
): BadgeAppearance {
  const badgeObj = (model?.badges ?? []).find((b) => b.text === tag);
  const color = badgeObj?.color ?? null;
  const customHexColor = color && /^#[0-9a-fA-F]{3,8}$/.test(color) ? color : null;

  if (tag === '夜间免费' || badgeObj?.kind === 'night_free') {
    return {
      text: isNight ? '🌙 夜间免费中' : '🌙 夜间免费',
      title: isNight ? '当前夜间时段 (23:00–08:00) 免积分调用' : '夜间 23:00–08:00 免积分调用',
      variant: 'night_free',
      customHexColor,
      active: isNight,
    };
  }

  if (tag === '夜间折扣' || badgeObj?.kind === 'night_discount') {
    return {
      text: isNight ? '🌙 夜间折扣中' : '🌙 夜间折扣',
      title: isNight ? '当前夜间时段享受折扣倍率（实际以扣费为准）' : '夜间 23:00–08:00 享受夜间折扣',
      variant: 'night_discount',
      customHexColor,
      active: isNight,
    };
  }

  if (tag === '限时免费' || badgeObj?.kind === 'limited_free') {
    return {
      text: `🔥 ${tag}`,
      title: '全天限时免积分调用',
      variant: 'limited_free',
      customHexColor,
      active: true,
    };
  }

  if (tag === '独家优惠' || badgeObj?.kind === 'exclusive') {
    return {
      text: `✨ ${tag}`,
      title: '专属特惠超低倍率',
      variant: 'exclusive',
      customHexColor,
      active: true,
    };
  }

  if (tag === '国际版') {
    return {
      text: tag,
      title: '国际版账号可用（www.workbuddy.ai）',
      variant: 'intl',
      customHexColor,
      active: true,
    };
  }

  if (tag === '国内版') {
    return {
      text: tag,
      title: '国内版账号可用（copilot.tencent.com）',
      variant: 'cn',
      customHexColor,
      active: false,
    };
  }

  if (tag === '双端') {
    return {
      text: tag,
      title: '国内版与国际版账号均可用',
      variant: 'dual',
      customHexColor,
      active: true,
    };
  }

  return {
    text: tag,
    title: `点击仅筛选 ${tag} 标签模型`,
    variant: 'default',
    customHexColor,
    active: false,
  };
}
