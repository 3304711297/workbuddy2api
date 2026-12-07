import { describe, expect, test } from 'vitest';
import { deriveRotationSummary } from '../../src/lib/domain/rotation';

describe('deriveRotationSummary', () => {
  test('单账号（N=1）返回无效警告并标明 N=1 等价原地不动', () => {
    const summary = deriveRotationSummary('roundrobin', 1);
    expect(summary.badgeText).toBe('单账号模式');
    expect(summary.hintText).toContain('轮换调度无效（N=1 等价原地不动）');
    expect(summary.showCountInput).toBe(true);
  });

  test('多账号 failover 与 roundrobin 返回对应活跃文案', () => {
    const failover = deriveRotationSummary('failover', 3);
    expect(failover.badgeText).toBe('多账号 · 限流避让 (3 账号)');
    expect(failover.badgeVariant).toBe('success');
    expect(failover.showCountInput).toBe(false);

    const rr = deriveRotationSummary('roundrobin', 3);
    expect(rr.badgeText).toBe('多账号 · 负载均衡 (3 账号)');
    expect(rr.showCountInput).toBe(true);
  });
});
