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
import { checkin } from '../../src/lib/stores/checkin.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { toast } from '../../src/lib/stores/toast.svelte.ts';
import { updateStore } from '../../src/lib/stores/update.svelte.ts';

describe('app store 生命周期、首次启动门控与并发守卫', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    mockListen.mockClear();
    sessionStorage.clear();
    localStorage.clear();
    settings.resetForTest();
    updateStore.resetForTest();
    app.resetForTest();
    checkin.resetForTest();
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

  test('默认配置下首次启动不自动执行全账号签到', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          { uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'check_app_update') return { supported: true, update_available: false, commits: [] };
      return {};
    });

    await app.boot();
    await Promise.resolve();
    await Promise.resolve();

    expect(settings.DEFAULT_CONFIG.auto_checkin_on_start).toBe(false);
    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_checkin_claim_all', expect.anything());
  });

  test('显式开启 auto_checkin_on_start 且反代已在线时，自动执行一次全账号一键签到（不重复触发）', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') {
        return { ...settings.DEFAULT_CONFIG, auto_checkin_on_start: true };
      }
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          { uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'proxy_checkin_claim_all') {
        return { ok: true, total: 1, claimed: 1, already_claimed: 0, event_ended: 0, failed: 0, results: [] };
      }
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'check_app_update') return { supported: true, update_available: false, commits: [] };
      return {};
    });

    await app.boot();
    for (let i = 0; i < 8; i += 1) {
      await Promise.resolve();
    }

    expect(mockInvoke).toHaveBeenCalledWith('proxy_checkin_claim_all', { port: 8787 });

    await app.checkHealth();
    await Promise.resolve();
    expect(
      mockInvoke.mock.calls.filter(([cmd]) => cmd === 'proxy_checkin_claim_all').length
    ).toBe(1);
    expect(localStorage.getItem('workbuddy2api.auto_checkin_date')).toMatch(/^\d{4}-\d{2}-\d{2}$/);
  });

  test('0 账号时启动自动签到静默跳过：不发 claim_all 请求、不弹错误 Toast', async () => {
    toast.clear();
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') {
        return { ...settings.DEFAULT_CONFIG, auto_checkin_on_start: true };
      }
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'check_app_update') return { supported: true, update_available: false, commits: [] };
      return {};
    });

    await app.boot();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_checkin_claim_all', expect.anything());
    expect(toast.list.some((t) => t.message.includes('自动签到'))).toBe(false);
  });

  test('同一天再次启动客户端时不重复自动签到', async () => {
    const now = new Date();
    const p = (n: number) => String(n).padStart(2, '0');
    const today = `${now.getFullYear()}-${p(now.getMonth() + 1)}-${p(now.getDate())}`;
    localStorage.setItem('workbuddy2api.auto_checkin_date', today);
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'app_update_resume') return null;
      return {};
    });

    await app.boot();
    await Promise.resolve();
    await Promise.resolve();

    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_checkin_claim_all', expect.anything());
  });

  test('关闭 auto_checkin_on_start 时启动不自动签到', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return true;
      if (cmd === 'get_app_settings') {
        return { ...settings.DEFAULT_CONFIG, auto_checkin_on_start: false };
      }
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'app_update_resume') return null;
      return {};
    });

    await app.boot();
    await Promise.resolve();
    await Promise.resolve();

    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_checkin_claim_all', expect.anything());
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

  test('checkHealth 必须向 Rust proxy_health 传入当前端口参数（缺 port 会被 serde 拒绝导致永远显示未运行）', async () => {
    settings.cfg.port = 9123;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      return {};
    });

    const ok = await app.checkHealth();
    expect(ok).toBe(true);
    expect(app.running).toBe(true);
    expect(mockInvoke).toHaveBeenCalledWith('proxy_health', { port: 9123 });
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
    expect(mockInvoke).toHaveBeenCalledWith('proxy_health', { port: 8787 });
    resolveHealth({ status: 'ok' });
    for (let i = 0; i < 12; i += 1) {
      await Promise.resolve();
    }
    expect(app.running).toBe(true);
    expect(app.canStart).toBe(false);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
  });

  test('内核冷启动超过 600ms 时自动重试健康探测直到就绪；且忽略早发出的 proxy-status-changed 抢跑', async () => {
    const statusListener: { cb?: (payload: { running?: boolean }) => void } = {};
    mockListen.mockImplementation(async (_name: string, cb: (payload: { running?: boolean }) => void) => {
      statusListener.cb = cb;
      return () => {};
    });

    let healthAttempt = 0;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return false;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_start') {
        // 模拟 Rust proxy_start 在子进程刚 spawn 时立即发出事件
        statusListener.cb?.({ running: true });
        return 'started(port 8787)';
      }
      if (cmd === 'proxy_health') {
        healthAttempt += 1;
        // boot 时 1 次离线；startProxy 后 600ms 第 1 次仍未绑端口，1100ms 第 2 次才就绪
        if (healthAttempt <= 2) throw new Error('connection refused');
        return { status: 'ok', runtime_mode: 'Direct Proxy' };
      }
      return {};
    });

    await app.boot();
    expect(app.running).toBe(false);
    healthAttempt = 1; // 仅保留 startProxy 后的首次拒绝

    await app.startProxy();
    // 600ms 首次探测仍拒绝：保持 awaitingPostActionHealth，不回亮启动按钮
    await vi.advanceTimersByTimeAsync(600);
    expect(app.running).toBe(false);
    expect(app.canStart).toBe(false);

    // 500ms 后重试探测成功：状态翻为运行中
    await vi.advanceTimersByTimeAsync(500);
    expect(app.running).toBe(true);
    expect(app.canStop).toBe(true);
  });

  test('系统托盘触发启动内核发出 proxy-status-changed 时同样执行冷启动重试探测', async () => {
    const statusListener: { cb?: (payload: { running?: boolean }) => void } = {};
    mockListen.mockImplementation(async (_name: string, cb: (payload: { running?: boolean }) => void) => {
      statusListener.cb = cb;
      return () => {};
    });

    let ready = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'claim_initial_startup') return false;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_health') {
        if (!ready) throw new Error('connection refused');
        return { status: 'ok', runtime_mode: 'Direct Proxy' };
      }
      return {};
    });

    await app.boot();
    expect(app.running).toBe(false);

    statusListener.cb?.({ running: true });
    await vi.advanceTimersByTimeAsync(600);
    expect(app.running).toBe(false);

    ready = true;
    await vi.advanceTimersByTimeAsync(500);
    expect(app.running).toBe(true);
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

  test('stopProxy 后迟到的 accounts_list 响应不得将 activeAccountName 回写成旧活跃账号', async () => {
    let resolveAccounts!: (v: Array<{ uid: string; nickname?: string; is_active?: boolean }>) => void;
    let accountsPromise: Promise<unknown> | null = null;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        accountsPromise = new Promise((r) => {
          resolveAccounts = r;
        });
        return accountsPromise;
      }
      if (cmd === 'proxy_stop') return 'stopped';
      return {};
    });

    await app.checkHealth();
    expect(app.running).toBe(true);
    expect(accountsPromise).not.toBeNull();

    await app.stopProxy();
    expect(app.running).toBe(false);
    expect(app.activeAccountName).toBe('');

    resolveAccounts([{ uid: 'u1', nickname: 'Alice', is_active: true }]);
    await accountsPromise;
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    expect(app.running).toBe(false);
    expect(app.activeAccountName).toBe('');
  });

  test('工作区切换写入 sessionStorage 并在构造/恢复时映射旧版 tab 名称', () => {
    app.setWorkspace('observability', 'logs');
    expect(sessionStorage.getItem('workbuddy2api.tab')).toBe('logs');

    sessionStorage.setItem('workbuddy2api.tab', 'oauth');
    app.restoreWorkspaceFromStorage();
    expect(app.workspace).toBe('accounts');
    expect(app.oauthDrawerOpen).toBe(true);
  });

  test('运行中修改端口保存配置后，健康探测回落到已激活端口并保持停止/重启按钮可用（防控制锁死）', async () => {
    settings.cfg.port = 8787;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_start') return 'started(port 8787)';
      if (cmd === 'proxy_health') {
        // 仅旧端口 8787 在监听，新配置端口 9123 尚未重启生效
        if (args?.port === 8787) return { status: 'ok', runtime_mode: 'Direct Proxy' };
        throw new Error('connection refused');
      }
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_stop') return 'stopped';
      return {};
    });

    const ok = await app.checkHealth();
    expect(ok).toBe(true);
    expect(app.running).toBe(true);

    // 用户在设置页将端口改为 9123（尚未重启内核）
    settings.cfg.port = 9123;
    const stillAlive = await app.checkHealth();
    expect(stillAlive).toBe(true);
    expect(app.running).toBe(true);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
    expect(app.canStart).toBe(false);
    expect(app.portPendingRestart).toBe(true);
    expect(app.activePort).toBe(8787);

    // 手动停止后解除 activePort 并在重探测离线后恢复启动
    await app.stopProxy();
    expect(app.running).toBe(false);
    expect(app.activePort).toBeNull();
    expect(app.canStart).toBe(true);
  });

  test('startProxy 遇到旧端口 already-running（Rust 返回请求端口）时不得覆盖已知 activePort，且 WebView 重建可恢复旧端口', async () => {
    settings.cfg.port = 8787;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      // 模拟真实 Rust proxy_start：即使旧进程仍在 8787 运行，也会按传入参数返回 already-running(port <请求端口>)
      if (cmd === 'proxy_start') return `already-running(port ${args?.port ?? 8787})`;
      if (cmd === 'proxy_restart') return `already-running(port ${args?.port ?? 8787})`;
      if (cmd === 'proxy_health') {
        if (args?.port === 8787) return { status: 'ok', runtime_mode: 'Direct Proxy' };
        throw new Error('connection refused');
      }
      if (cmd === 'accounts_list') return [];
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG, port: 9123 };
      if (cmd === 'claim_initial_startup') return false;
      if (cmd === 'app_update_resume') return null;
      return {};
    });

    // 先在 8787 确认在线（并记住 activePort=8787）
    await app.checkHealth();
    expect(app.activePort).toBe(8787);

    // 改配置端口为 9123，restartProxy 若因 stop 失败返回 already-running(port 9123)，绝不能用请求端口 9123 覆盖 8787
    settings.cfg.port = 9123;
    await app.restartProxy();
    expect(app.activePort).toBe(8787);
    expect(await app.checkHealth()).toBe(true);
    expect(app.running).toBe(true);

    // 若 HideToTray 销毁并重建 WebView：内存状态丢失但 localStorage 留存 8787，boot 后仍能从 9123 回落找回 8787
    app.resetForTest();
    settings.cfg.port = 9123;
    localStorage.setItem('workbuddy2api.active_port', '8787');
    await app.boot();
    expect(app.running).toBe(true);
    expect(app.activePort).toBe(8787);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
  });

  test('startProxy 在冷态遇到 already-running(port 9123) 且无内存 activePort 时，依据持久化端口仍能恢复', async () => {
    localStorage.setItem('workbuddy2api.active_port', '8787');
    settings.cfg.port = 9123;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_start') return `already-running(port ${args?.port ?? 9123})`;
      if (cmd === 'proxy_health') {
        if (args?.port === 8787) return { status: 'ok', runtime_mode: 'Direct Proxy' };
        throw new Error('connection refused');
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    await app.startProxy();
    await vi.advanceTimersByTimeAsync(600);
    await Promise.resolve();
    await Promise.resolve();

    expect(app.running).toBe(true);
    expect(app.activePort).toBe(8787);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
  });

  test('运行在旧端口期间普通健康探测短暂失败时不得抹除持久化监听端口，后续探测恢复仍可找回', async () => {
    settings.cfg.port = 8787;
    let transientOutage = false;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_health') {
        if (!transientOutage && args?.port === 8787) {
          return { status: 'ok', runtime_mode: 'Direct Proxy' };
        }
        throw new Error('timeout');
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    await app.checkHealth();
    expect(app.running).toBe(true);
    expect(app.activePort).toBe(8787);

    // 改配置端口至 9123，同时 8787 遭遇一次短暂超时
    settings.cfg.port = 9123;
    transientOutage = true;
    expect(await app.checkHealth()).toBe(false);
    expect(app.running).toBe(false);

    // 短暂故障恢复后，下一次普通 checkHealth 仍应凭借持久化候选端口重新找回 8787
    transientOutage = false;
    expect(await app.checkHealth()).toBe(true);
    expect(app.running).toBe(true);
    expect(app.activePort).toBe(8787);
    expect(app.canStop).toBe(true);
    expect(app.canRestart).toBe(true);
  });

  test('即使 localStorage 为空，Rust proxy_start 返回权威旧端口 already-running(port 8787) 也能恢复并传递给 stopProxy/restartProxy', async () => {
    settings.cfg.port = 9123;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_start') return 'already-running(port 8787)';
      if (cmd === 'proxy_health') {
        if (args?.port === 8787) return { status: 'ok', runtime_mode: 'Direct Proxy' };
        throw new Error('connection refused');
      }
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_restart') return 'started(port 9123)';
      if (cmd === 'proxy_stop') return 'stopped';
      return {};
    });

    // 无任何 active_port 持久化缓存
    expect(localStorage.getItem('workbuddy2api.active_port')).toBeNull();
    await app.startProxy();
    await vi.advanceTimersByTimeAsync(600);
    await Promise.resolve();
    await Promise.resolve();

    expect(app.running).toBe(true);
    expect(app.activePort).toBe(8787);

    // 1) 未重启前先测手动停止：把活跃端口 8787 传给 proxy_stop 用于孤儿清理
    mockInvoke.mockClear();
    await app.stopProxy();
    expect(mockInvoke).toHaveBeenCalledWith('proxy_stop', { port: 8787 });

    // 2) 重新以冷态权威端口 8787 恢复后再测 restartProxy：把 8787 传作 stopPort
    await app.startProxy();
    await vi.advanceTimersByTimeAsync(600);
    await Promise.resolve();
    await Promise.resolve();
    expect(app.activePort).toBe(8787);

    mockInvoke.mockClear();
    await app.restartProxy();
    expect(mockInvoke).toHaveBeenCalledWith('proxy_restart', {
      port: 9123,
      desensitize: true,
      stopPort: 8787,
    });
  });

  test('P2-1: 配置端口返回非反代 JSON（如 FastAPI 404 {detail} 缺 status==="ok"）时不得误判在线或覆盖 activePort', async () => {
    settings.cfg.port = 8787;
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_health') {
        if (args?.port === 9123) {
          // 模拟其他 HTTP 服务在 9123 返回的 JSON，没有 status: "ok"
          return { detail: 'Not Found' };
        }
        if (args?.port === 8787) {
          return { status: 'ok', runtime_mode: 'Direct Proxy' };
        }
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    await app.checkHealth();
    expect(app.activePort).toBe(8787);

    // 改配 9123，9123 恰好被第三方 FastAPI 占着返回 {"detail":"Not Found"}
    settings.cfg.port = 9123;
    expect(await app.checkHealth()).toBe(true);
    expect(app.activePort).toBe(8787);
    expect(app.portPendingRestart).toBe(true);
  });

  test('restartProxy 收到 already-running 时绝不误报「正在重启反代服务...」，应立即收口并报错', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_restart') return 'already-running(port 8787)';
      return {};
    });

    await app.checkHealth();
    expect(app.running).toBe(true);
    mockInvoke.mockClear();

    await app.restartProxy();
    // stop 失败导致进程未重启时不得停留在 awaitingPostActionHealth 门控态，也不得触发「正在重启反代服务...」误报
    expect(app.canRestart).toBe(true);
    expect(app.canStop).toBe(true);
    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_health', expect.anything());
    expect(toast.list.some((t) => t.type === 'error' && t.message.includes('重启未生效'))).toBe(true);
  });

  test('检测到缺少 kernel 字段的陈旧后端时自动清理并拉起当前内核，成功后提示已切换', async () => {
    toast.clear();
    const identity = { kernel: 'workbuddy2api-core', version: '0.5.2', build_sha: 'a'.repeat(40) };
    let switched = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_kernel_identity') return identity;
      if (cmd === 'proxy_health') {
        return switched
          ? { status: 'ok', runtime_mode: 'Direct Proxy', ...identity }
          : { status: 'ok', authenticated: true };
      }
      if (cmd === 'proxy_start') {
        switched = true;
        return 'started(port 8787)';
      }
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_stop') return 'stopped';
      return {};
    });

    const ok = await app.checkHealth();
    expect(ok).toBe(false);
    expect(app.running).toBe(false);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(mockInvoke).toHaveBeenCalledWith('proxy_start', { port: 8787, desensitize: true });

    await vi.advanceTimersByTimeAsync(600);
    expect(app.running).toBe(true);
    expect(
      toast.list.some(
        (t) => t.type === 'success' && t.message.includes('检测到旧版内核，已切换到当前版本')
      )
    ).toBe(true);
  });

  test('版本或 build_sha 不匹配的陈旧内核同样判定为陈旧，且每个会话只自动切换一次', async () => {
    const identity = { kernel: 'workbuddy2api-core', version: '0.5.2', build_sha: 'a'.repeat(40) };
    const stale = {
      status: 'ok',
      authenticated: true,
      kernel: 'workbuddy2api-core',
      version: '0.5.1',
      build_sha: 'b'.repeat(40),
    };
    let startCalls = 0;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_kernel_identity') return identity;
      if (cmd === 'proxy_health') return stale;
      if (cmd === 'proxy_start') {
        startCalls += 1;
        return 'started(port 8787)';
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    await app.checkHealth();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(startCalls).toBe(1);

    const again = await app.checkHealth();
    expect(again).toBe(false);
    expect(app.running).toBe(false);
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
    expect(startCalls).toBe(1);
    expect(app.canStart).toBe(true);
    expect(
      toast.list.some((t) => t.type === 'error' && t.message.includes('版本仍不一致'))
    ).toBe(true);
  });

  test('跨端口切换陈旧内核时收到 proxy-status-changed(running:false) 不得锁死 lifecyclePending', async () => {
    const identity = { kernel: 'workbuddy2api-core', version: '0.5.2', build_sha: 'a'.repeat(40) };
    const stale = {
      status: 'ok',
      authenticated: true,
      kernel: 'workbuddy2api-core',
      version: '0.5.1',
      build_sha: 'b'.repeat(40),
    };
    const fresh = {
      status: 'ok',
      authenticated: true,
      kernel: 'workbuddy2api-core',
      version: '0.5.2',
      build_sha: 'a'.repeat(40),
    };
    let onStatus: ((payload: { running?: boolean }) => void) | null = null;
    let startedFresh = false;
    let startCalls = 0;
    mockListen.mockImplementation(async (event: string, cb: (payload: { running?: boolean }) => void) => {
      if (event === 'proxy-status-changed') onStatus = cb;
      return () => {};
    });
    settings.cfg.port = 9123;
    localStorage.setItem('workbuddy2api.active_port', '8787');
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'claim_initial_startup') return false;
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG, port: 9123 };
      if (cmd === 'app_update_resume') return null;
      if (cmd === 'proxy_kernel_identity') return identity;
      if (cmd === 'proxy_health') {
        if (args?.port === 8787) return stale;
        if (args?.port === 9123 && startedFresh) return fresh;
        throw new Error('connection refused');
      }
      if (cmd === 'proxy_stop') {
        // 模拟 Rust proxy_stop 清理旧端口后异步发出的 running:false 事件
        onStatus?.({ running: false });
        return 'stopped';
      }
      if (cmd === 'proxy_start') {
        startCalls += 1;
        startedFresh = true;
        return 'started(port 9123)';
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    await app.boot();
    for (let i = 0; i < 8; i += 1) {
      await Promise.resolve();
    }
    expect(startCalls).toBe(1);
    expect(app.lifecyclePending).toBe(false);

    await vi.advanceTimersByTimeAsync(700);
    for (let i = 0; i < 8; i += 1) {
      await Promise.resolve();
    }
    expect(app.running).toBe(true);
    expect(app.activePort).toBe(9123);
    expect(app.lifecyclePending).toBe(false);
    expect(app.canStop).toBe(true);
  });
});

