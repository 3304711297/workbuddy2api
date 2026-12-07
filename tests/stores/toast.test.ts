import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import { toast } from '../../src/lib/stores/toast.svelte.ts';

describe('toast store', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    toast.clear();
  });

  afterEach(() => {
    toast.clear();
    vi.useRealTimers();
  });

  test('push 新增消息并在 3000ms 进入淡出、3200ms 自动移除', () => {
    toast.push('保存成功', 'success');
    expect(toast.list).toHaveLength(1);
    expect(toast.list[0]).toMatchObject({ message: '保存成功', type: 'success', leaving: false });

    vi.advanceTimersByTime(3000);
    expect(toast.list[0].leaving).toBe(true);

    vi.advanceTimersByTime(200);
    expect(toast.list).toHaveLength(0);
  });
});
