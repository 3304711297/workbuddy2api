import { describe, expect, test } from 'vitest';
import { clipHourlyByRange, rangeToSinceMs, summarizeClipped } from '../../src/lib/domain/usage';

describe('usage 时间范围与桶裁剪', () => {
  test('rangeToSinceMs 按各档位返回正确 epoch 毫秒', () => {
    const now = new Date('2026-12-06T12:30:00').getTime();
    expect(rangeToSinceMs('all', now)).toBeNull();
    expect(rangeToSinceMs('4h', now)).toBe(now - 4 * 3_600_000);
    expect(rangeToSinceMs('24h', now)).toBe(now - 24 * 3_600_000);
    expect(rangeToSinceMs('7d', now)).toBe(now - 7 * 24 * 3_600_000);
    expect(rangeToSinceMs('30d', now)).toBe(now - 30 * 24 * 3_600_000);

    const todayZero = new Date(now);
    todayZero.setHours(0, 0, 0, 0);
    expect(rangeToSinceMs('today', now)).toBe(todayZero.getTime());
  });

  test('summarizeClipped 累加裁剪后桶的 requests / ok / failed / input_tokens / output_tokens', () => {
    const now = 1_700_000_000_000;
    const hourly = [
      { ts: now - 10 * 3_600_000, requests: 99, ok: 90, failed: 9, input_tokens: 1000, output_tokens: 500 },
      { ts: now - 2 * 3_600_000, requests: 5, ok: 4, failed: 1, input_tokens: 200, output_tokens: 80 },
      { ts: now - 1 * 3_600_000, requests: 3, ok: 3, failed: 0, input_tokens: 100, output_tokens: 40 },
    ];
    const clipped = clipHourlyByRange(hourly, '4h', now);
    expect(clipped).toHaveLength(2);
    expect(summarizeClipped(clipped)).toEqual({
      requests: 8,
      ok: 7,
      failed: 1,
      input_tokens: 300,
      output_tokens: 120,
    });
  });
});
