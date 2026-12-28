import { beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';

const mockInvoke = vi.fn();

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  isTauriEnv: () => false,
  listenTauriEvent: vi.fn().mockResolvedValue(() => {}),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
  copyToClipboard: vi.fn().mockResolvedValue(true),
  openExternal: vi.fn().mockResolvedValue(true),
}));

import AccountsView from '../../src/views/AccountsView.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { checkin } from '../../src/lib/stores/checkin.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';

describe('AccountsView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    settings.resetForTest();
    app.resetForTest();
    checkin.resetForTest();
  });

  test('① 离线时签到按钮禁用且 title 含反代/启动；② accounts_list 失败显示错误卡而非未登录', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'accounts_list') throw new Error('accounts file corrupted');
      if (cmd === 'usage_query') return { total: 0, remain: 0, used: 0, packages: [] };
      if (cmd === 'proxy_rate_limit') return null;
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const checkinBtn = document.getElementById('btn-daily-checkin') as HTMLButtonElement;
    expect(checkinBtn).toBeDisabled();
    expect(checkinBtn.title).toMatch(/反代|启动/);
    await fireEvent.click(checkinBtn);
    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_checkin_claim', expect.anything());

    expect(screen.getByText(/读取失败|本地凭据读取异常/)).toBeInTheDocument();
    expect(screen.queryByText(/尚未登录任何账号/)).not.toBeInTheDocument();
  });

  test('③ 轮换策略 change 纯 UI 不触发盘读取；④ 保存回读校验 config_source；⑤ 展示临期/降级/server 能力', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'accounts_list') {
        return [
          { uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
          { uid: 'u2', nickname: 'Bob', is_active: false, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'usage_query') {
        return { uid: 'u1', nickname: 'Alice', total: 1000, remain: 800, used: 200, is_paid_user: true, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') {
        return {
          nightFree: true,
          rotation: {
            soonest_expire_day: '2026-12-10',
            active_uid: 'u1',
            mode: 'roundrobin',
            config_source: 'live',
          },
          fallbacks: {
            'glm-5.3': { actual: 'glm-5.3-flash', reason: '429_fallback', count: 2, lastLocal: '12:00:00' },
          },
          server: {
            protocols: ['OpenAI Chat', 'Anthropic Messages'],
            maxBodyMb: 32,
          },
          accountCooldowns: [{ uid: 'u2', model: 'glm-5.3', remainingSec: 45 }],
        };
      }
      if (cmd === 'get_app_settings') {
        return { ...settings.DEFAULT_CONFIG, rotate_mode: 'roundrobin', rotate_count: 3 };
      }
      if (cmd === 'save_app_settings') {
        return 'ok';
      }
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 展示临期、降级与 server 元数据
    expect(screen.getByText(/2026-12-10/)).toBeInTheDocument();
    expect(screen.getByText(/glm-5\.3-flash/)).toBeInTheDocument();
    expect(screen.getByText(/32\s*MB/)).toBeInTheDocument();

    mockInvoke.mockClear();

    const modeSelect = document.getElementById('select-rotate-mode') as HTMLSelectElement;
    await fireEvent.change(modeSelect, { target: { value: 'roundrobin' } });
    expect(mockInvoke).not.toHaveBeenCalledWith('get_app_settings', expect.anything());
    expect(mockInvoke).not.toHaveBeenCalledWith('save_app_settings', expect.anything());

    await fireEvent.click(screen.getByRole('button', { name: '保存调度策略' }));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('save_app_settings', expect.anything());
    expect(mockInvoke).toHaveBeenCalledWith('get_app_settings', {});
    expect(mockInvoke).toHaveBeenCalledWith('proxy_rate_limit', expect.anything());
    expect(screen.getByText(/即时生效/)).toBeInTheDocument();
  });

  test('反代上线后签到按钮自动解锁并在签到完成后锁定为今日已签到', async () => {
    let online = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') {
        if (!online) throw new Error('offline');
        return { status: 'ok', runtime_mode: 'Direct Proxy' };
      }
      if (cmd === 'accounts_list') {
        return [{ uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 }];
      }
      if (cmd === 'usage_query') {
        return { uid: 'u1', nickname: 'Alice', total: 100, remain: 80, used: 20, is_paid_user: true, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') return { ok: true, data: { today_checked_in: false, active: true } };
      if (cmd === 'proxy_checkin_claim') return { ok: true, credit: 20, streak_days: 3 };
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const btn = document.getElementById('btn-daily-checkin') as HTMLButtonElement;
    expect(btn).toBeDisabled();

    online = true;
    await app.checkHealth();
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(btn).toBeEnabled();

    await fireEvent.click(btn);
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(btn).toBeDisabled();
    expect(btn.textContent).toContain('今日已签到');
  });

  test('一键签到：调用 proxy_checkin_claim_all 并展示每个账号的签到结果', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          { uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
          { uid: 'u2', nickname: 'Bob', is_active: false, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'usage_query') {
        return { uid: 'u1', nickname: 'Alice', total: 100, remain: 80, used: 20, is_paid_user: true, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') return { ok: true, data: { today_checked_in: false, active: true } };
      if (cmd === 'proxy_checkin_claim_all') {
        return {
          ok: true,
          total: 2,
          claimed: 1,
          already_claimed: 1,
          event_ended: 0,
          failed: 0,
          results: [
            { uid: 'u1', nickname: 'Alice', ok: true, status: 'claimed', credit: 15, streak_days: 4 },
            { uid: 'u2', nickname: 'Bob', ok: false, status: 'already_claimed', credit: 20, streak_days: 7 },
          ],
        };
      }
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await app.checkHealth();
    await tick();

    const btn = document.getElementById('btn-checkin-all') as HTMLButtonElement;
    expect(btn).toBeEnabled();
    mockInvoke.mockClear();
    await fireEvent.click(btn);
    await vi.waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith('proxy_checkin_claim_all', { port: 8787 });
      expect(document.getElementById('checkin-result-card')).not.toBeNull();
    });
    await tick();

    expect(
      mockInvoke.mock.calls.filter(([cmd]) => cmd === 'proxy_checkin_status').length
    ).toBe(1);
    const resultCard = document.getElementById('checkin-result-card') as HTMLElement;
    expect(resultCard).not.toBeNull();
    expect(resultCard.textContent).toContain('签到结果');
    expect(resultCard.textContent).toContain('Alice');
    expect(resultCard.textContent).toContain('Bob');
    expect(resultCard.textContent).toContain('今日已签到');
    expect(resultCard.textContent).toContain('+15 积分');
    expect(resultCard.textContent).toContain('+20 积分');
    expect(resultCard.textContent).toContain('连续 7 天');
  });

  test('服务停止或保存策略后，在途 proxy_rate_limit / proxy_checkin_status 迟到响应不得回写状态', async () => {
    let resolveStaleRl!: (v: unknown) => void;
    let resolveStaleCheckin!: (v: unknown) => void;
    let rlMode: 'resolve_init' | 'hang' | 'fresh' = 'resolve_init';

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'proxy_stop') return 'stopped';
      if (cmd === 'accounts_list') {
        return [{ uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 }];
      }
      if (cmd === 'usage_query') {
        return { uid: 'u1', nickname: 'Alice', total: 100, remain: 80, used: 20, is_paid_user: true, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') {
        if (rlMode === 'resolve_init') return null;
        if (rlMode === 'hang') {
          return new Promise((r) => {
            resolveStaleRl = r;
          });
        }
        return {
          rotation: { config_source: 'fresh-saved', mode: 'failover', count: 2 },
        };
      }
      if (cmd === 'proxy_checkin_status') {
        return new Promise((r) => {
          resolveStaleCheckin = r;
        });
      }
      if (cmd === 'save_app_settings') return 'ok';
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG, rotate_mode: 'failover', rotate_count: 2 };
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    rlMode = 'hang';
    await app.checkHealth();
    await vi.waitFor(() => {
      expect(typeof resolveStaleCheckin).toBe('function');
      expect(typeof resolveStaleRl).toBe('function');
    });

    // 此时 onServiceStatusChange(true) 触发的 loadAll（含单次 refreshCheckinStatus）均在途
    await app.stopProxy();
    await tick();

    resolveStaleCheckin({ ok: true, data: { today_checked_in: true, active: true } });
    resolveStaleRl({ rotation: { config_source: 'stale-before-stop' }, server: { protocols: ['StaleProto'] } });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(document.getElementById('btn-daily-checkin')?.textContent).not.toContain('今日已签到');
    expect(screen.queryByText(/StaleProto/)).not.toBeInTheDocument();

    // 新一轮运行中：挂起 loadAll 的 proxy_rate_limit，同时执行 saveRotationPolicy
    rlMode = 'hang';
    await app.checkHealth();
    await Promise.resolve();
    await Promise.resolve();

    rlMode = 'fresh';
    await fireEvent.change(document.getElementById('select-rotate-mode')!, { target: { value: 'failover' } });
    await fireEvent.click(screen.getByRole('button', { name: '保存调度策略' }));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(screen.getByText(/fresh-saved/)).toBeInTheDocument();

    resolveStaleRl({ rotation: { config_source: 'stale-overwrite' }, server: { protocols: ['StaleOverwriteProto'] } });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(screen.queryByText(/StaleOverwriteProto/)).not.toBeInTheDocument();
  });

  test('P1-5: 切换账号或跨天后刷新签到状态，today_checked_in=false / active=true 必须复位已签到/已结束锁存', async () => {
    let checkedIn = true;
    let active = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [{ uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 }];
      }
      if (cmd === 'usage_query') return { total: 100, remain: 80, used: 20, packages: [] };
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') {
        return { ok: true, data: { today_checked_in: checkedIn, active } };
      }
      return {};
    });

    await app.checkHealth();
    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const btn = document.getElementById('btn-daily-checkin') as HTMLButtonElement;
    expect(btn).toBeDisabled();
    expect(btn.textContent).toContain('今日已签到');

    // 模拟切换活跃账号或跨天后刷新：新账号未签到且活动有效
    checkedIn = false;
    active = true;
    await fireEvent.click(screen.getByRole('button', { name: '刷新全部' }));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(btn).toBeEnabled();
    expect(btn.textContent).toContain('每日签到');
  });

  test('P1-6: 服务在线时 proxy_rate_limit 失败必须展示显式错误态，而非静默吞错显示空白', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [{ uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 }];
      }
      if (cmd === 'usage_query') return { total: 100, remain: 80, used: 20, packages: [] };
      if (cmd === 'proxy_rate_limit') throw new Error('HTTP 401 Unauthorized');
      if (cmd === 'proxy_checkin_status') return { ok: true, data: { today_checked_in: false, active: true } };
      return {};
    });

    await app.checkHealth();
    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getByText(/流控信息读取失败/)).toBeInTheDocument();
    expect(screen.getByText(/401 Unauthorized/)).toBeInTheDocument();
  });

  test('P2-2 & P2-1: claimDailyCheckin 在途期间切换账号，迟到响应不得污染新账号且运行时 RPC 走 effectivePort', async () => {
    let activeUid = 'u1';
    let resolveClaim!: (v: unknown) => void;
    mockInvoke.mockImplementation(async (cmd: string, args?: { uid?: string; port?: number }) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          { uid: 'u1', nickname: 'Alice', is_active: activeUid === 'u1', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
          { uid: 'u2', nickname: 'Bob', is_active: activeUid === 'u2', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'accounts_switch') {
        activeUid = args?.uid ?? 'u2';
        return 'ok';
      }
      if (cmd === 'usage_query') return { total: 100, remain: 80, used: 20, packages: [] };
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') {
        return { ok: true, data: { today_checked_in: false, active: true } };
      }
      if (cmd === 'proxy_checkin_claim') {
        return new Promise((r) => {
          resolveClaim = r;
        });
      }
      return {};
    });

    settings.cfg.port = 8787;
    await app.checkHealth();
    // 改配置端口至 9123，未重启前实际仍在 8787 运行
    settings.cfg.port = 9123;

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // proxy_rate_limit 与 proxy_checkin_status 必须继续发往有效监听端口 8787
    expect(mockInvoke).toHaveBeenCalledWith('proxy_rate_limit', { port: 8787 });
    expect(mockInvoke).toHaveBeenCalledWith('proxy_checkin_status', { port: 8787 });

    // u1 发起签到并在途挂起
    const checkinBtn = document.getElementById('btn-daily-checkin') as HTMLButtonElement;
    await fireEvent.click(checkinBtn);
    await Promise.resolve();

    // 切换活跃账号到 u2
    const switchBtn = screen.getByRole('button', { name: '设为活跃' });
    await fireEvent.click(switchBtn);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 旧 u1 的签到请求迟到成功返回：绝不可把 u2 的按钮标成「今日已签到」
    resolveClaim({ ok: true, credit: 20, streak_days: 1 });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(checkinBtn).toBeEnabled();
    expect(checkinBtn.textContent).toContain('每日签到');
    expect(checkinBtn.textContent).not.toContain('今日已签到');
  });

  test('token_invalid_reason 存在时不再误报绿色「凭据有效」，并展示重新登录入口与刷新吊销联动', async () => {
    let invalidReason: string | null = null;
    const toastSpy = vi.spyOn(app, 'setOAuthDrawerOpen');
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          {
            uid: 'u1',
            nickname: '晚街',
            is_active: true,
            token_expired: false,
            token_expires_at: Math.floor(Date.now() / 1000) + 86400 * 20,
            token_invalid_reason: invalidReason,
            last_updated: 1,
          },
        ];
      }
      if (cmd === 'usage_query') {
        throw new Error('积分查询鉴权失效（HTTP 401），请刷新 Token 或重新网页授权登录');
      }
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') return { ok: true, data: { today_checked_in: false, active: true } };
      if (cmd === 'accounts_refresh_token') {
        invalidReason = 'HTTP 401，code=12153，kind=revoked：invalid_grant: refresh token revoked';
        throw new Error('刷新失败（HTTP 401，code=12153，kind=revoked）：invalid_grant: refresh token revoked');
      }
      return {};
    });

    await app.checkHealth();
    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // usage_query 401 报错应清晰展示在活跃账号卡内
    expect(screen.getByText(/积分查询鉴权失效/)).toBeInTheDocument();

    // 点击刷新 Token 遇到 12153/revoked → 立即刷新 accounts_list 并切换为「需重登」红标
    await fireEvent.click(screen.getByRole('button', { name: '刷新 Token' }));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.queryByText(/凭据有效/)).not.toBeInTheDocument();
    expect(screen.getAllByText(/需重登/).length).toBeGreaterThan(0);

    const reloginBtns = screen.getAllByRole('button', { name: /重新.*登录/ });
    expect(reloginBtns.length).toBeGreaterThan(0);
    await fireEvent.click(reloginBtns[0]);
    expect(toastSpy).toHaveBeenCalledWith(true);
    toastSpy.mockRestore();
  });

  test('签到遭遇真实内核错误信息时透传原因并在认证失败后同步刷新账号列表', async () => {
    let invalidReason: string | null = null;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') {
        return [
          {
            uid: 'u1',
            nickname: '晚街',
            is_active: true,
            token_expired: false,
            token_expires_at: Math.floor(Date.now() / 1000) + 86400 * 20,
            token_invalid_reason: invalidReason,
            last_updated: 1,
          },
        ];
      }
      if (cmd === 'usage_query') return { uid: 'u1', nickname: '晚街', total: 100, remain: 80, used: 20, is_paid_user: true, packages: [] };
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'proxy_checkin_status') return { ok: true, data: { today_checked_in: false, active: true } };
      if (cmd === 'proxy_checkin_claim') {
        invalidReason = 'HTTP 401，code=12153，kind=revoked：invalid_grant: refresh token revoked';
        throw new Error('账号登录态已失效，自动刷新失败（kind=revoked），请重新网页授权登录');
      }
      return {};
    });

    await app.checkHealth();
    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    await fireEvent.click(document.getElementById('btn-daily-checkin') as HTMLButtonElement);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getAllByText(/需重登/).length).toBeGreaterThan(0);
    expect(screen.queryByText(/凭据有效/)).not.toBeInTheDocument();
  });

  test('reloadAccountsListQuietly 共享 loadSeq 校验，迟到旧响应不得覆盖切换后的账号列表', async () => {
    let activeUid = 'u1';
    let listCall = 0;
    let resolveQuietStale!: (items: unknown[]) => void;

    mockInvoke.mockImplementation(async (cmd: string, args?: { uid?: string }) => {
      if (cmd === 'accounts_list') {
        listCall += 1;
        if (listCall === 2) {
          // 第 2 次为 refreshToken 失败后触发的 reloadAccountsListQuietly，故意挂起并带旧 active_uid=u1
          return new Promise((resolve) => {
            resolveQuietStale = resolve;
          });
        }
        return [
          { uid: 'u1', nickname: 'Alice', is_active: activeUid === 'u1', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
          { uid: 'u2', nickname: 'Bob', is_active: activeUid === 'u2', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'usage_query') {
        return { uid: activeUid, nickname: activeUid === 'u1' ? 'Alice' : 'Bob', total: 100, remain: 80, used: 20, is_paid_user: true, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') return null;
      if (cmd === 'accounts_refresh_token') throw new Error('refresh timeout');
      if (cmd === 'accounts_switch') {
        activeUid = args?.uid ?? 'u2';
        return 'ok';
      }
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 触发刷新失败 -> 进入 reloadAccountsListQuietly() 并挂起第 2 次 accounts_list
    const refreshBtns = screen.getAllByRole('button', { name: '刷新 Token' });
    await fireEvent.click(refreshBtns[0]);
    await Promise.resolve();

    // 在静默刷新完成前切换为 u2 -> switchAccount -> loadAll() 完成并切到 Bob (u2)
    await fireEvent.click(screen.getByRole('button', { name: '设为活跃' }));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 确认当前 u2（Bob）已是活跃账号
    const activeCardBefore = document.querySelector('.account-card.active');
    expect(activeCardBefore?.textContent).toContain('Bob');

    // 此时迟到的旧静默刷新返回 u1 仍为活跃的陈旧快照 -> 必须被 loadSeq 丢弃
    resolveQuietStale([
      { uid: 'u1', nickname: 'Alice', is_active: true, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
      { uid: 'u2', nickname: 'Bob', is_active: false, token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
    ]);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 若被旧响应回写，.account-card.active 会退回 Alice
    const activeCardAfter = document.querySelector('.account-card.active');
    expect(activeCardAfter?.textContent).toContain('Bob');
    expect(activeCardAfter?.textContent).not.toContain('Alice');
  });

  test('展示国内 CN / 国际 Global 区域徽标并支持一键导入桌面端账号', async () => {
    let imported = false;
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'accounts_list') {
        return imported
          ? [
              { uid: 'u1', nickname: 'Alice', is_active: true, is_intl: false, domain: 'www.codebuddy.cn', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
              { uid: 'u-intl', nickname: 'GlobalUser', is_active: false, is_intl: true, domain: 'www.workbuddy.ai', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
            ]
          : [
              { uid: 'u1', nickname: 'Alice', is_active: true, is_intl: false, domain: 'www.codebuddy.cn', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
            ];
      }
      if (cmd === 'accounts_import_desktop') {
        imported = true;
        return [
          { uid: 'u-intl', nickname: 'GlobalUser', is_active: false, is_intl: true, domain: 'www.workbuddy.ai', token_expired: false, token_expires_at: 9999999999, last_updated: 1 },
        ];
      }
      if (cmd === 'usage_query') {
        return { uid: 'u1', nickname: 'Alice', total: 100, remain: 80, used: 20, is_paid_user: false, packages: [] };
      }
      if (cmd === 'proxy_rate_limit') return null;
      return {};
    });

    render(AccountsView);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getAllByText('国内 CN').length).toBeGreaterThanOrEqual(2);
    const importBtn = document.getElementById('btn-import-desktop-accounts') as HTMLButtonElement;
    expect(importBtn).not.toBeNull();
    await fireEvent.click(importBtn);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('accounts_import_desktop', {});
    expect(screen.getAllByText('国际 Global').length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText('GlobalUser')).toBeInTheDocument();
  });
});


