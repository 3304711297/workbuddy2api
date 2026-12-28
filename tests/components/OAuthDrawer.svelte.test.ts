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
import type { TokenPollResult } from '../../src/lib/api/types';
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
    expect(mockInvoke).toHaveBeenCalledWith('auth_begin', { platform: 'console', region: 'cn' });

    await fireEvent.click(screen.getByRole('button', { name: '取消授权' }));
    resolveBegin({ auth_url: 'https://example.com/auth', state: 'st-1' });
    await Promise.resolve();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(5000);

    expect(mockOpenExternal).not.toHaveBeenCalled();
    expect(mockInvoke).not.toHaveBeenCalledWith('auth_poll', expect.anything());
  });

  test('上游 auth_poll 挂起时并发严格为 1；成功后停止轮询、关闭抽屉并通知刷新', async () => {
    let resolvePoll!: (val: TokenPollResult) => void;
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

    resolvePoll({ code: 0, msg: 'ok', data: { uid: 'u-100' }, persisted: true, account_uid: 'u-100' });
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

  test('auth_poll 拿到 Token 但 account 接口失败（persisted=false）时不关闭抽屉、不宣告成功并支持重试保存', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'auth_begin') {
        return { auth_url: 'https://example.com/auth', state: 'st-retry' };
      }
      if (cmd === 'auth_poll') {
        return {
          code: 0,
          msg: 'ok',
          data: null,
          persisted: false,
          persist_error: '账号资料接口超时（HTTP 504），未保存账号',
        };
      }
      if (cmd === 'auth_retry_persist') {
        return {
          code: 0,
          msg: 'ok',
          data: { uid: 'u-200' },
          persisted: true,
          account_uid: 'u-200',
        };
      }
      return {};
    });

    const onAuthorized = vi.fn();
    app.setOAuthDrawerOpen(true);
    render(OAuthDrawer, { props: { onAuthorized } });

    await fireEvent.click(screen.getByRole('button', { name: '开始网页授权登录' }));
    await Promise.resolve();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(2000);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(app.oauthDrawerOpen).toBe(true);
    expect(onAuthorized).not.toHaveBeenCalled();
    expect(screen.getByText(/账号资料接口超时/)).toBeInTheDocument();

    const retryBtn = screen.getByRole('button', { name: '重试保存账号' });
    await fireEvent.click(retryBtn);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('auth_retry_persist', {
      state: 'st-retry',
      region: 'cn',
    });
    expect(app.oauthDrawerOpen).toBe(false);
    expect(onAuthorized).toHaveBeenCalledTimes(1);
  });

  test('切换至国际版 Global 会取消旧流程并使用 platform=workbuddy, region=intl', async () => {
    let resolveCn!: (val: { auth_url: string; state: string }) => void;
    mockInvoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === 'auth_begin' && args?.region === 'cn') {
        return new Promise((r) => {
          resolveCn = r;
        });
      }
      if (cmd === 'auth_begin' && args?.region === 'intl') {
        return { auth_url: 'https://www.workbuddy.ai/login?state=st-intl', state: 'st-intl' };
      }
      if (cmd === 'auth_poll') {
        return { code: 11217, msg: 'login ing...', data: null };
      }
      return {};
    });

    app.setOAuthDrawerOpen(true);
    render(OAuthDrawer);

    await fireEvent.click(screen.getByRole('button', { name: '开始网页授权登录' }));
    await fireEvent.click(screen.getByRole('button', { name: '国际版 Global' }));
    resolveCn({ auth_url: 'https://copilot.tencent.com/login?state=st-cn', state: 'st-cn' });
    await Promise.resolve();
    await Promise.resolve();
    expect(mockOpenExternal).not.toHaveBeenCalled();

    await fireEvent.click(screen.getByRole('button', { name: '开始网页授权登录' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('auth_begin', {
      platform: 'workbuddy',
      region: 'intl',
    });
    expect(mockOpenExternal).toHaveBeenCalledWith(
      'https://www.workbuddy.ai/login?state=st-intl',
      expect.anything()
    );

    await vi.advanceTimersByTimeAsync(2000);
    expect(mockInvoke).toHaveBeenCalledWith('auth_poll', {
      state: 'st-intl',
      region: 'intl',
    });
  });
});
