import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';

const mockInvoke = vi.fn();
const mockListen = vi.fn().mockResolvedValue(() => {});

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  isTauriEnv: () => true,
  listenTauriEvent: (...args: unknown[]) => mockListen(...args),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
}));

import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { updateStore } from '../../src/lib/stores/update.svelte.ts';

describe('app store 生命周期、首次启动门控与并发守卫', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    mockListen.mockClear();
    sessionStorage.clear();
    settings.resetForTest();
    updateStore.resetForTest();
    app.resetForTest();
  });

  afterEach(() => {
    app.stopPolling();
    vi.useRealTimers();
  });

  test('claim_initial_startup 返回 true 且开启 auto_start_proxy 时，800ms 后自动拉起反代', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG, auto_start_proxy: true };
      if (cmd === 'proxy_health') throw new Error('offline');
      if (cmd === 'proxy_start') return 'started(port 8787)';
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'check_app_update') return { supported: true, update_available: false, commits: [] };
      return {};
    });

    await app.boot();
    await vi.advanceTimersByTimeAsync(900);

    expect(mockInvoke).toHaveBeenCalledWith('claim_initial_startup', {});
    expect(mockInvoke).toHaveBeenCalledWith('proxy_start', { port: 8787, desensitize: true });
  });

  test('托盘重建窗口时 claim_initial_startup 返回 false：绝不自动拉起已被停止的内核，也不重复静默查更新', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return false;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG, auto_start_proxy: true };
      if (cmd === 'proxy_health') throw new Error('offline');
      if (cmd === 'app_update_resume') return null;
      return {};
    });

    await app.boot();
    await vi.advanceTimersByTimeAsync(2000);

    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_start', expect.anything());
    expect(mockInvoke).not.toHaveBeenCalledWith('check_app_update', expect.anything());
  });

  test('startProxy 期间三按钮互斥禁用，且 proxy_start 返回后直到 checkHealth 收口前 btn-start 仍保持禁用', async () => {
    let resolveStart!: (v: string) => void;
    let resolveHealth!: (v: unknown) => void;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_start') {
        return new Promise<string>((r) => {
          resolveStart = r;
        });
      }
      if (cmd === 'proxy_health') {
        return new Promise((r) => {
          resolveHealth = r;
        });
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    expect(app.canStart).toBe(true);
    expect(app.canStop).toBe(false);
    expect(app.canRestart).toBe(false);

    const startPromise = app.startProxy();
    expect(app.canStart).toBe(false);
    expect(app.canStop).toBe(false);
    expect(app.canRestart).toBe(false);

    resolveStart('started');
    await startPromise;
    // proxy_start 已返回，但 600ms 后的 checkHealth 尚未完成
    expect(app.canStart).toBe(false);

    await vi.advanceTimersByTimeAsync(600);
    resolveHealth({ status: 'ok' });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(app.running).toBe(true);
    expect(app.canStart).toBe(false);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
  });

  test('stopProxy 作废在途的陈旧 checkHealth 响应，防止状态回跳运行中', async () => {
    let resolveStaleHealth!: (v: unknown) => void;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') {
        return new Promise((r) => {
          resolveStaleHealth = r;
        });
      }
      if (cmd === 'proxy_stop') return 'stopped';
      return {};
    });

    const healthPromise = app.checkHealth();
    await app.stopProxy();
    expect(app.running).toBe(false);

    resolveStaleHealth({ status: 'ok' });
    await healthPromise;
    expect(app.running).toBe(false);
    expect(app.canRestart).toBe(false);
  });

  test('工作区切换写入 sessionStorage 并在构造/恢复时映射旧版 tab 名称', () => {
    app.setWorkspace('observability', 'logs');
    expect(sessionStorage.getItem('workbuddy2api.tab')).toBe('logs');

    sessionStorage.setItem('workbuddy2api.tab', 'oauth');
    app.restoreWorkspaceFromStorage();
    expect(app.workspace).toBe('accounts');
    expect(app.oauthDrawerOpen).toBe(true);
  });
});
