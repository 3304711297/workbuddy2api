import type { UsageBucket } from '../api/types';

export type UsageRange = '4h' | '24h' | 'today' | '7d' | '30d' | 'all';

export const USAGE_RANGE_HOURS: Record<UsageRange, number | null> = {
  '4h': 4,
  '24h': 24,
  today: null,
  '7d': 24 * 7,
  '30d': 24 * 30,
  all: null,
};

export const USAGE_RANGE_LABEL: Record<UsageRange, string> = {
  '4h': '近 4 小时',
  '24h': '近 24 小时',
  today: '今日',
  '7d': '近 7 天',
  '30d': '近 30 天',
  all: '全部',
};

export function normalizeUsageRange(val: string | null | undefined): UsageRange {
  if (val && Object.prototype.hasOwnProperty.call(USAGE_RANGE_HOURS, val)) {
    return val as UsageRange;
  }
  return '24h';
}

export function rangeToSinceMs(range: UsageRange, now: number = Date.now()): number | null {
  if (range === 'all') return null;
  if (range === 'today') {
    const d = new Date(now);
    d.setHours(0, 0, 0, 0);
    return d.getTime();
  }
  const hours = USAGE_RANGE_HOURS[range];
  if (!hours) return null;
  return now - hours * 3_600_000;
}

export function clipHourlyByRange(
  hourly: readonly UsageBucket[],
  range: UsageRange,
  now: number = Date.now()
): UsageBucket[] {
  if (!Array.isArray(hourly) || hourly.length === 0) return [];
  const since = rangeToSinceMs(range, now);
  if (since === null) return [...hourly];
  return hourly.filter((h) => Number(h.ts) >= since);
}

export interface ClippedSummary {
  requests: number;
  ok: number;
  failed: number;
  input_tokens: number;
  output_tokens: number;
}

/** 消费 Rust aggregate_usage 产出的 hourly 桶字段：requests / ok / failed / input_tokens / output_tokens。 */
export function summarizeClipped(clipped: readonly UsageBucket[]): ClippedSummary {
  const acc: ClippedSummary = {
    requests: 0,
    ok: 0,
    failed: 0,
    input_tokens: 0,
    output_tokens: 0,
  };
  for (const h of clipped) {
    acc.requests += Number(h.requests) || 0;
    acc.ok += Number(h.ok) || 0;
    acc.failed += Number(h.failed) || 0;
    acc.input_tokens += Number(h.input_tokens) || 0;
    acc.output_tokens += Number(h.output_tokens) || 0;
  }
  return acc;
}

export function fmtUsageTokens(n: number | null | undefined): string {
  const v = Number(n) || 0;
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(1)}k`;
  return String(v);
}

export function fmtUsageHour(ts: number): string {
  const d = new Date(Number(ts));
  const p = (x: number) => String(x).padStart(2, '0');
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:00`;
}

export function fmtEventTime(ts: number): string {
  const d = new Date(Number(ts));
  const p = (x: number) => String(x).padStart(2, '0');
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

export function fmtEventDuration(ms: number | null | undefined): string {
  const v = Number(ms) || 0;
  return v >= 1000 ? `${(v / 1000).toFixed(1)}s` : `${v}ms`;
}
