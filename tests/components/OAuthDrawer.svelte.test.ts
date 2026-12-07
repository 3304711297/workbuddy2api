import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';

const mockInvoke = vi.fn();
const mockOpenExternal = vi.fn().mockResolvedValue(true);

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  isTauriEnv: () => false,
  listenTauriEvent: vi.fn().mockResolvedValue(() => {}),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
  copyToClipboard: vi.fn().mockResolvedValue(true),
  openExternal: (...args: unknown[]) => mockOpenExternal(...args),
}));

import OAuthDrawer from '../../src/components/OAuthDrawer.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';

describe('OAuthDrawer', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    mockOpenExternal.mockClear();
    app.resetForTest();
  });

  afterEach(() => {
    app.setOAuthDrawerOpen(false);
    vi.useRealTimers();
  });

  test('auth_begin 在途时点击取消，陈旧响应不得打开浏览器也不得启动轮询', async () => {
    let resolveBegin!: (val: { auth_url: string; state: string }) => void;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'auth_begin') {
        return new Promise((r) => {
          resolveBegin = r;
        });
      }
      return {};
    });

    app.setOAuthDrawerOpen(true);
    render(OAuthDrawer);

    await fireEvent.click(screen.getByRole('button', { name: '开始网页授权登录' }));
    expect(mockInvoke).toHaveBeenCalledWith('auth_begin', { platform: 'console' });

    await fireEvent.click(screen.getByRole('button', { name: '取消授权' }));
    resolveBegin({ auth_url: 'https://example.com/auth', state: 'st-1' });
    await Promise.resolve();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(5000);

    expect(mockOpenExternal).not.toHaveBeenCalled();
    expect(mockInvoke).not.toHaveBeenCalledWith('auth_poll', expect.anything());
  });

  test('上游 auth_poll 挂起时并发严格为 1；成功后停止轮询、关闭抽屉并通知刷新', async () => {
    let resolvePoll!: (val: { code: number; data: Record<string, unknown> | null; msg: string }) => void;
    let pollCalls = 0;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'auth_begin') {
        return { auth_url: 'https://example.com/auth', state: 'st-2' };
      }
      if (cmd === 'auth_poll') {
        pollCalls += 1;
        return new Promise((r) => {
          resolvePoll = r;
        });
      }
      return {};
    });

    const onAuthorized = vi.fn();
    app.setOAuthDrawerOpen(true);
    render(OAuthDrawer, { props: { onAuthorized } });

    await fireEvent.click(screen.getByRole('button', { name: '开始网页授权登录' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 2s tick #1 触发首次 poll
    await vi.advanceTimersByTimeAsync(2000);
    expect(pollCalls).toBe(1);

    // 上游挂起期间再过 4s（原本会触发两次），in-flight 守卫阻止堆积
    await vi.advanceTimersByTimeAsync(4000);
    expect(pollCalls).toBe(1);

    resolvePoll({ code: 0, msg: 'ok', data: { uid: 'u-100' } });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(app.oauthDrawerOpen).toBe(false);
    expect(onAuthorized).toHaveBeenCalledTimes(1);

    // 关闭后不再继续轮询
    await vi.advanceTimersByTimeAsync(6000);
    expect(pollCalls).toBe(1);
  });
});
