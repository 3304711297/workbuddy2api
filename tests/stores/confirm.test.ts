import { beforeEach, describe, expect, test } from 'vitest';
import { confirm } from '../../src/lib/stores/confirm.svelte.ts';

describe('confirm store', () => {
  beforeEach(() => {
    if (confirm.state.open) confirm.resolve(false);
  });

  test('resolve(true) / resolve(false) 正确结算 Promise 并关闭弹窗', async () => {
    const p1 = confirm.ask({ title: '删除', message: '确认删除？', danger: true });
    expect(confirm.state.open).toBe(true);
    expect(confirm.state.danger).toBe(true);
    confirm.resolve(true);
    expect(await p1).toBe(true);
    expect(confirm.state.open).toBe(false);

    const p2 = confirm.ask({ message: '继续？' });
    confirm.resolve(false);
    expect(await p2).toBe(false);
  });

  test('并发呼出第二次确认时，先以 false 结算前一个悬挂 Promise', async () => {
    const first = confirm.ask({ message: 'first' });
    const second = confirm.ask({ message: 'second' });

    expect(await first).toBe(false);
    expect(confirm.state.message).toBe('second');
    confirm.resolve(true);
    expect(await second).toBe(true);
  });
});
