import { describe, expect, test } from 'vitest';
import { createSeq, createSingleFlight } from '../../src/lib/domain/guards';

describe('createSeq', () => {
  test('每次 next() 单调递增且仅最新序号通过 isCurrent', () => {
    const seq = createSeq();
    const s1 = seq.next();
    expect(seq.isCurrent(s1)).toBe(true);
    const s2 = seq.next();
    expect(s2).toBeGreaterThan(s1);
    expect(seq.isCurrent(s1)).toBe(false);
    expect(seq.isCurrent(s2)).toBe(true);
    seq.invalidate();
    expect(seq.isCurrent(s2)).toBe(false);
  });
});

describe('createSingleFlight', () => {
  test('并发请求共享同一在途 Promise，结束后复位 busy()', async () => {
    const sf = createSingleFlight();
    expect(sf.busy()).toBe(false);

    let calls = 0;
    let resolveFn!: (v: string) => void;
    const fn = () => {
      calls += 1;
      return new Promise<string>((r) => {
        resolveFn = r;
      });
    };

    const p1 = sf.run(fn);
    const p2 = sf.run(fn);
    const p3 = sf.run(fn);
    expect(sf.busy()).toBe(true);
    expect(calls).toBe(1);

    resolveFn('ok');
    expect(await Promise.all([p1, p2, p3])).toEqual(['ok', 'ok', 'ok']);
    expect(sf.busy()).toBe(false);
  });

  test('底层抛错后必须复位 busy() 防止永久锁死', async () => {
    const sf = createSingleFlight();
    await expect(
      sf.run(async () => {
        throw new Error('boom');
      })
    ).rejects.toThrow('boom');
    expect(sf.busy()).toBe(false);
    expect(await sf.run(async () => 42)).toBe(42);
  });
});
