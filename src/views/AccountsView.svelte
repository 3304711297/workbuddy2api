<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { invokeTauri } from '../lib/api/tauri';
  import type {
    AccountItem,
    AccountUsageSummary,
    AppConfig,
    CheckinAllAccountResult,
    CheckinClaimResult,
    CheckinStatusResult,
    RateLimitPayload,
    RotateMode,
  } from '../lib/api/types';
  import { createSeq } from '../lib/domain/guards';
  import { deriveRotationSummary } from '../lib/domain/rotation';
  import { app } from '../lib/stores/app.svelte.ts';
  import { checkin } from '../lib/stores/checkin.svelte.ts';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  interface Props {
    refreshTick?: number;
  }

  let { refreshTick = 0 }: Props = $props();

  let accounts = $state<AccountItem[]>([]);
  let accountsError = $state<string | null>(null);
  let loading = $state(false);
  let usageSummary = $state<AccountUsageSummary | null>(null);
  let usageError = $state<string | null>(null);
  let rateLimit = $state<RateLimitPayload | null>(null);
  let rateLimitError = $state<string | null>(null);

  let checkinPending = $state(false);
  let activeClaimSeq: number | null = null;
  let checkedInToday = $state(false);
  let checkinEventEnded = $state(false);

  let refreshingTokenUid = $state<string | null>(null);
  let switchingUid = $state<string | null>(null);
  let importingDesktop = $state(false);

  let draftRotateMode = $state<RotateMode>('off');
  let draftRotateCount = $state(1);
  let rotationSaving = $state(false);
  let rotationSavedHint = $state('');

  const loadSeq = createSeq();
  const rlSeq = createSeq();
  const checkinSeq = createSeq();
  const checkinClaimSeq = createSeq();
  let activeLoadCount = 0;
  let unsubStatus: (() => void) | null = null;
  let initialized = false;

  const activeAccount = $derived(accounts.find((a) => a.is_active) ?? accounts[0] ?? null);
  const rotationSummary = $derived(deriveRotationSummary(draftRotateMode, accounts.length));
  const showSingleRoundRobinWarn = $derived(
    draftRotateMode === 'roundrobin' && (accounts.length < 2 || Number(draftRotateCount) <= 1)
  );

  const checkinDisabled = $derived(
    !app.running || checkinPending || checkin.pending || checkedInToday || checkinEventEnded
  );
  const checkinAllDisabled = $derived(
    !app.running || checkin.pending || checkinPending || accounts.length === 0
  );
  const checkinAllTitle = $derived.by(() => {
    if (!app.running) return '请先启动反代服务后再进行一键签到';
    if (accounts.length === 0) return '没有可签到的账号';
    if (checkin.pending) return '正在为全部账号签到...';
    if (checkinPending) return '当前账号正在签到中，请稍候';
    return '为全部账号依次查询并领取今日签到积分';
  });

  function checkinResultLabel(r: CheckinAllAccountResult): string {
    if (r.ok) return '签到成功';
    switch (r.status) {
      case 'claimed':
        return '签到成功';
      case 'already_claimed':
        return '今日已签到';
      case 'event_ended':
        return '活动已结束';
      case 'not_eligible':
        return '无签到资格';
      default:
        return '签到失败';
    }
  }

  function checkinResultDetail(r: CheckinAllAccountResult): string {
    if (r.status === 'claimed' || r.ok) {
      const streak = r.streak_days ? `（连续 ${r.streak_days} 天）` : '';
      return `+${r.credit ?? 0} 积分${streak}`;
    }
    if (r.status === 'already_claimed') {
      const parts: string[] = [];
      if (r.credit) parts.push(`+${r.credit} 积分`);
      if (r.streak_days) parts.push(`连续 ${r.streak_days} 天`);
      const base = r.msg || '今天已签到，请明天再来';
      return parts.length > 0 ? `${base}（${parts.join('，')}）` : base;
    }
    if (r.status === 'event_ended') return r.msg || '签到活动已结束';
    if (r.status === 'not_eligible') return r.msg || '当前账号不满足签到条件';
    return r.error || r.msg || '未知错误';
  }

  function formatRunTime(ts: number | null): string {
    if (!ts) return '';
    const d = new Date(ts);
    if (Number.isNaN(d.getTime())) return '';
    const p = (n: number) => String(n).padStart(2, '0');
    return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
  }

  const checkinLabel = $derived.by(() => {
    if (checkinPending) return '签到中...';
    if (checkedInToday) return '今日已签到';
    if (checkinEventEnded) return '活动已结束';
    return '每日签到';
  });

  const checkinTitle = $derived.by(() => {
    if (!app.running) return '请先启动反代服务后再进行每日签到';
    if (checkedInToday) return '今日签到积分已领取';
    if (checkinEventEnded) return '签到活动已结束';
    return '领取今日签到积分';
  });

  const usagePercent = $derived.by(() => {
    if (!usageSummary || !usageSummary.total) return 0;
    const pct = Math.round((usageSummary.used / usageSummary.total) * 100);
    return Math.max(0, Math.min(100, pct));
  });

  function formatExpire(ts: number): string {
    if (!ts) return '—';
    const d = new Date(ts * 1000);
    if (Number.isNaN(d.getTime())) return '—';
    const p = (n: number) => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
  }

    function isAccountPinned(acc: AccountItem): boolean {
      const realm = acc.is_intl ? 'global' : 'cn';
      return settings.cfg.pinned_accounts?.[realm] === acc.uid;
    }

    async function togglePinAccount(acc: AccountItem) {
      const realm = acc.is_intl ? 'global' : 'cn';
      const next = { ...(settings.cfg.pinned_accounts ?? {}) };
      if (next[realm] === acc.uid) {
        delete next[realm];
        const ok = await settings.persist({ pinned_accounts: next });
        if (ok) toast.push(`已解除 ${realm === 'global' ? '国际' : '国内'} 账号锁定`, 'success');
      } else {
        next[realm] = acc.uid;
        const ok = await settings.persist({ pinned_accounts: next });
        if (ok) {
          toast.push(
            `已严格锁定 ${acc.nickname || acc.uid}（${realm === 'global' ? '国际' : '国内'}，不自动换号）`,
            'success'
          );
        }
      }
    }

    function isCredentialUnusable(acc: AccountItem): boolean {
    return Boolean(acc.token_expired || acc.token_invalid_reason);
  }

  function isRevokedOrAuthErrorMsg(msg: string): boolean {
    if (/kind=gateway_html/.test(msg)) return false;
    return /kind=(revoked|expired|invalid_grant)|code=12153|授权已失效|被吊销|重新网页授权登录/.test(msg);
  }

  async function reloadAccountsListQuietly() {
    const seq = loadSeq.next();
    try {
      const latest = await invokeTauri<AccountItem[]>('accounts_list', {});
      if (!loadSeq.isCurrent(seq)) return;
      if (Array.isArray(latest)) {
        accounts = latest;
        accountsError = null;
      }
    } catch {
      // 保留已有列表，避免覆盖主错误提示
    }
  }

  async function refreshCheckinStatus() {
    if (!app.running) return;
    const seq = checkinSeq.next();
    try {
      const res = await invokeTauri<CheckinStatusResult>('proxy_checkin_status', {
        port: app.effectivePort,
      });
      if (!checkinSeq.isCurrent(seq) || !app.running) return;
      if (res?.ok && res.data) {
        checkedInToday = Boolean(res.data.today_checked_in);
        checkinEventEnded = res.data.active === false;
      }
    } catch {
      // 忽略老版本内核无签到状态端点的情形
    }
  }

  async function loadAll(refreshCheckin = true) {
    const seq = loadSeq.next();
    const rlToken = rlSeq.next();
    activeLoadCount += 1;
    loading = true;
    const port = app.effectivePort;

    if (refreshCheckin && app.running) {
      void refreshCheckinStatus();
    }

    try {
      const [accRes, usageRes, rlRes] = await Promise.allSettled([
        invokeTauri<AccountItem[]>('accounts_list', {}),
        invokeTauri<AccountUsageSummary>('usage_query', {}),
        invokeTauri<RateLimitPayload | null>('proxy_rate_limit', { port }),
      ]);

      if (loadSeq.isCurrent(seq)) {
        if (accRes.status === 'fulfilled') {
          accounts = Array.isArray(accRes.value) ? accRes.value : [];
          accountsError = null;
        } else {
          accountsError = String(accRes.reason);
        }

        if (usageRes.status === 'fulfilled') {
          usageSummary = usageRes.value ?? null;
          usageError = null;
        } else {
          usageSummary = null;
          usageError = String(usageRes.reason);
        }
      }

      if (rlRes.status === 'fulfilled' && rlSeq.isCurrent(rlToken)) {
        rateLimit = rlRes.value ?? null;
        rateLimitError = null;
      } else if (rlRes.status === 'rejected' && rlSeq.isCurrent(rlToken)) {
        rateLimit = null;
        rateLimitError = app.running ? String(rlRes.reason) : null;
      }
    } finally {
      activeLoadCount = Math.max(0, activeLoadCount - 1);
      loading = activeLoadCount > 0;
    }
  }

  async function claimDailyCheckin() {
    if (checkinDisabled) return;
    const claimSeq = checkinClaimSeq.next();
    const targetUid = activeAccount?.uid ?? null;
    activeClaimSeq = claimSeq;
    checkinPending = true;
    checkinSeq.invalidate();
    try {
      const res = await invokeTauri<CheckinClaimResult>('proxy_checkin_claim', {
        port: app.effectivePort,
      });
      if (!checkinClaimSeq.isCurrent(claimSeq) || !app.running || (activeAccount?.uid ?? null) !== targetUid) {
        return;
      }
      if (res?.ok) {
        checkinSeq.invalidate();
        checkedInToday = true;
        const streak = res.streak_days ? `（连续 ${res.streak_days} 天）` : '';
        toast.push(`签到成功：+${res.credit ?? 0} 积分${streak}`, 'success');
        void loadAll(false);
      } else if (res?.status === 'already_claimed') {
        checkinSeq.invalidate();
        checkedInToday = true;
        toast.push('今日已完成签到', 'info');
      } else if (res?.status === 'event_ended') {
        checkinSeq.invalidate();
        checkinEventEnded = true;
        toast.push('签到活动已结束', 'warning');
      } else {
        toast.push(`签到失败: ${res?.error || res?.msg || '未知错误'}`, 'error');
      }
    } catch (err) {
      if (checkinClaimSeq.isCurrent(claimSeq) && app.running) {
        const msg = String(err);
        toast.push(`签到请求失败: ${msg}`, 'error');
        if (/401|授权|吊销|revoked|12153|登录/.test(msg)) {
          void reloadAccountsListQuietly();
        }
      }
    } finally {
      checkinPending = false;
      if (activeClaimSeq === claimSeq) {
        activeClaimSeq = null;
      } else if (activeClaimSeq !== null) {
        checkinPending = true;
      }
    }
  }

  async function claimAllCheckins() {
    if (checkinAllDisabled) return;
    const res = await checkin.claimAll(app.effectivePort);
    if (res && app.running) {
      await loadAll(true);
    }
  }

  async function refreshToken(uid?: string) {
    if (refreshingTokenUid !== null) return;
    const targetUid = uid ?? activeAccount?.uid ?? null;
    refreshingTokenUid = targetUid ?? '__active__';
    try {
      await invokeTauri('accounts_refresh_token', targetUid ? { uid: targetUid } : {});
      toast.push('Token 刷新成功', 'success');
      await loadAll();
    } catch (err) {
      const msg = String(err);
      if (isRevokedOrAuthErrorMsg(msg)) {
        toast.push(`刷新 Token 失败（请重新网页授权登录）: ${msg}`, 'error');
      } else {
        toast.push(`刷新 Token 失败: ${msg}`, 'error');
      }
      await reloadAccountsListQuietly();
    } finally {
      refreshingTokenUid = null;
    }
  }

  async function switchAccount(uid: string) {
    if (switchingUid !== null) return;
    switchingUid = uid;
    try {
      await invokeTauri('accounts_switch', { uid });
      checkinSeq.invalidate();
      checkinClaimSeq.invalidate();
      activeClaimSeq = null;
      checkinPending = false;
      checkedInToday = false;
      checkinEventEnded = false;
      toast.push('已切换活跃账号', 'success');
      await loadAll();
    } catch (err) {
      toast.push(`切换账号失败: ${String(err)}`, 'error');
    } finally {
      switchingUid = null;
    }
  }

  async function importDesktopAccounts() {
    if (importingDesktop) return;
    importingDesktop = true;
    try {
      const items = await invokeTauri<AccountItem[]>('accounts_import_desktop', {});
      const list = Array.isArray(items) ? items : [];
      if (list.length > 0) {
        const labels = list.map((a) => `${a.nickname || a.uid}(${a.is_intl ? '国际' : '国内'})`).join('、');
        toast.push(`已导入 ${list.length} 个桌面端账号：${labels}`, 'success');
      } else {
        toast.push('未发现更新的桌面端账号', 'info');
      }
    } catch (err) {
      toast.push(`导入桌面端账号失败: ${String(err)}`, 'error');
    } finally {
      await loadAll();
      importingDesktop = false;
    }
  }

  async function deleteAccount(acc: AccountItem) {
    const ok = await confirm.ask({
      title: '删除账号凭据',
      message: `确定要删除账号「${acc.nickname || acc.uid}」的本地凭据吗？`,
      confirmText: '确认删除',
      danger: true,
    });
    if (!ok) return;

    try {
      await invokeTauri('accounts_delete', { uid: acc.uid });
      if (checkin.lastResult?.results?.some((r) => r.uid === acc.uid)) {
        checkin.clear();
      }
      toast.push('已删除本地凭据', 'info');
      await loadAll();
    } catch (err) {
      toast.push(`删除账号失败: ${String(err)}`, 'error');
    }
  }

  async function saveRotationPolicy() {
    if (rotationSaving) return;
    const countNum = Number(draftRotateCount);
    if (!Number.isInteger(countNum) || countNum < 1 || countNum > 100) {
      toast.push('轮换请求阈值必须为 1–100 的整数', 'warning');
      return;
    }

    rotationSaving = true;
    rotationSavedHint = '';
    const seq = rlSeq.next();
    try {
      const ok = await settings.persist({
        rotate_mode: draftRotateMode,
        rotate_count: countNum,
      });
      if (!ok) return;

      const verified = await invokeTauri<Partial<AppConfig>>('get_app_settings', {});
      if (verified.rotate_mode) {
        draftRotateMode = verified.rotate_mode;
      }
      if (verified.rotate_count) {
        draftRotateCount = verified.rotate_count;
      }

      const rl = await invokeTauri<RateLimitPayload | null>('proxy_rate_limit', {
        port: app.effectivePort,
      }).catch(() => null);
      if (rlSeq.isCurrent(seq) && rl) {
        rateLimit = rl;
        rateLimitError = null;
      }

      const source = rl?.rotation?.config_source;
      rotationSavedHint = source ? `策略已落盘并校验 · 即时生效 (${source})` : '策略已保存并完成回读校验';
      toast.push('多账号轮换策略已保存', 'success');
    } catch (err) {
      toast.push(`保存调度策略失败: ${String(err)}`, 'error');
    } finally {
      rotationSaving = false;
    }
  }

  function handleRotateModeChange(e: Event) {
    const target = e.currentTarget as HTMLSelectElement;
    draftRotateMode = target.value as RotateMode;
    rotationSavedHint = '';
  }

  function handleRotateCountInput() {
    rotationSavedHint = '';
  }

  $effect(() => {
    if (refreshTick > 0) {
      void loadAll();
    }
  });

  onMount(() => {
    if (!initialized) {
      initialized = true;
      draftRotateMode = settings.cfg.rotate_mode;
      draftRotateCount = settings.cfg.rotate_count || 1;
    }
    void loadAll();
    unsubStatus = app.onServiceStatusChange((isRunning) => {
      if (isRunning) {
        void loadAll();
      } else {
        rlSeq.invalidate();
        checkinSeq.invalidate();
        checkinClaimSeq.invalidate();
        activeClaimSeq = null;
        checkinPending = false;
        checkedInToday = false;
        checkinEventEnded = false;
        rateLimit = null;
        rateLimitError = null;
      }
    });
  });

  onDestroy(() => {
    loadSeq.invalidate();
    rlSeq.invalidate();
    checkinSeq.invalidate();
    checkinClaimSeq.invalidate();
    unsubStatus?.();
  });
</script>

<div class="workspace-stack">
  <div class="toolbar">
    <div class="toolbar-group">
      <button
        type="button"
        class="btn btn-primary"
        onclick={() => app.setOAuthDrawerOpen(true)}
      >
        + 网页授权登录
      </button>
      <button
        id="btn-import-desktop-accounts"
        type="button"
        class="btn btn-secondary"
        disabled={importingDesktop}
        title="从本机 WorkBuddy / WorkBuddy AI 桌面端导入已登录账号（不覆盖当前活跃账号）"
        onclick={() => void importDesktopAccounts()}
      >
        {importingDesktop ? '导入中...' : '导入桌面账号'}
      </button>
      <button
        id="btn-daily-checkin"
        type="button"
        class="btn btn-secondary"
        disabled={checkinDisabled}
        title={checkinTitle}
        onclick={() => void claimDailyCheckin()}
      >
        {checkinLabel}
      </button>
      <button
        id="btn-checkin-all"
        type="button"
        class="btn btn-secondary"
        disabled={checkinAllDisabled}
        title={checkinAllTitle}
        onclick={() => void claimAllCheckins()}
      >
        {checkin.pending ? '一键签到中...' : '一键签到'}
      </button>
    </div>
    <button
      id="btn-refresh-account-quota"
      type="button"
      class="btn btn-secondary"
      disabled={loading}
      onclick={() => void loadAll()}
    >
      {loading ? '同步中...' : '刷新全部'}
    </button>
  </div>

  {#if checkin.lastResult && checkin.lastResult.results && checkin.lastResult.results.length > 0}
    {@const result = checkin.lastResult}
    <section id="checkin-result-card" class="card" aria-labelledby="checkin-result-title">
      <div class="card-header">
        <h2 id="checkin-result-title" class="card-title">
          签到结果
          <span class="muted" style="font-size: 12px; font-weight: normal;">
            {checkin.lastAuto ? '启动自动签到' : '一键签到'} · {formatRunTime(checkin.lastRunAt)}
          </span>
        </h2>
        <div class="toolbar-group">
          <span class="badge badge-ok">成功 {result.claimed ?? 0}</span>
          <span class="badge badge-accent">已签 {result.already_claimed ?? 0}</span>
          {#if (result.event_ended ?? 0) > 0}
            <span class="badge badge-warn">活动结束 {result.event_ended}</span>
          {/if}
          {#if (result.failed ?? 0) > 0}
            <span class="badge badge-danger">失败 {result.failed}</span>
          {/if}
        </div>
      </div>
      <div style="display: flex; flex-direction: column; gap: 8px;">
        {#each result.results as r (r.uid)}
          <div>
            <div class="metric-row">
              <span>
                <strong>{r.nickname || r.uid}</strong>
                <span class="mono muted" style="font-size: 11px;"> · {r.uid}</span>
              </span>
              <span
                class="badge"
                class:badge-ok={r.status === 'claimed' || r.ok}
                class:badge-accent={r.status === 'already_claimed'}
                class:badge-warn={r.status === 'event_ended' || r.status === 'not_eligible'}
                class:badge-danger={r.status !== 'claimed' && r.status !== 'already_claimed' && r.status !== 'event_ended' && r.status !== 'not_eligible' && !r.ok}
              >
                {checkinResultLabel(r)}
              </span>
            </div>
            <div class="card-desc" style="font-size: 11.5px; margin-top: 2px;">
              {checkinResultDetail(r)}
            </div>
          </div>
        {/each}
      </div>
    </section>
  {/if}

  {#if accountsError}
    <section class="card" style="border-color: var(--danger);">
      <div class="card-header">
        <h2 class="card-title text-danger">本地凭据读取异常（读取失败）</h2>
        <button type="button" class="btn btn-primary btn-sm" onclick={() => void loadAll()}>
          重试读取
        </button>
      </div>
      <p class="card-desc">请先重试或检查凭据文件是否损坏（不会误判为未登录）。错误详情：{accountsError}</p>
    </section>
  {:else if accounts.length === 0 && !loading}
    <section class="card">
      <div class="card-header">
        <h2 class="card-title">尚未登录任何账号</h2>
        <button
          type="button"
          class="btn btn-primary btn-sm"
          onclick={() => app.setOAuthDrawerOpen(true)}
        >
          立即网页授权登录
        </button>
      </div>
      <p class="card-desc">授权完成后凭据将自动保存到本地，并激活该账号用于反代转发。</p>
    </section>
  {/if}

  <div class="bento-grid">
    <section class="card" aria-labelledby="active-account-title">
      <div class="card-header">
        <h2 id="active-account-title" class="card-title">当前活跃账号与积分包</h2>
        {#if activeAccount}
          <div class="toolbar-group">
            {#if activeAccount.token_invalid_reason}
              <button
                type="button"
                class="btn btn-primary btn-sm"
                onclick={() => app.setOAuthDrawerOpen(true)}
              >
                重新登录
              </button>
            {/if}
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={refreshingTokenUid !== null}
              onclick={() => void refreshToken(activeAccount.uid)}
            >
              {refreshingTokenUid === activeAccount.uid ? '刷新中...' : '刷新 Token'}
            </button>
          </div>
        {/if}
      </div>

      {#if activeAccount}
        <div class="metric-row">
          <span class="muted">昵称 / UID</span>
          <span>
            <strong>{activeAccount.nickname || activeAccount.phone_number || '未命名'}</strong>
            <span class={activeAccount.is_intl ? 'badge badge-accent' : 'badge'} style="margin-left: 6px; font-size: 10.5px;">
              {activeAccount.is_intl ? '国际 Global' : '国内 CN'}
            </span>
            <span class="mono muted"> · {activeAccount.uid}</span>
          </span>
        </div>
        <div class="metric-row">
          <span class="muted">凭据状态</span>
          <span
            class="badge"
            class:badge-danger={isCredentialUnusable(activeAccount)}
            class:badge-ok={!isCredentialUnusable(activeAccount)}
          >
            {activeAccount.token_invalid_reason
              ? '授权已吊销/失效（需重登）'
              : activeAccount.token_expired
                ? '已过期'
                : '有效'} · {formatExpire(activeAccount.token_expires_at)}
          </span>
        </div>
        {#if activeAccount.token_invalid_reason}
          <div class="badge badge-danger" style="white-space: normal; font-size: 11.5px;">
            账号授权已失效（{activeAccount.token_invalid_reason}），请点击「重新登录」恢复
          </div>
        {/if}
      {/if}

      {#if usageSummary}
        <div>
          <div class="toolbar" style="margin-bottom: 6px;">
            <span class="card-desc">
              总积分：已用 <strong class="mono">{usageSummary.used}</strong> / {usageSummary.total}
            </span>
            <span class="badge badge-accent mono">剩余 {usageSummary.remain}</span>
          </div>
          <div class="progress-track">
            <div class="progress-fill" style={`width: ${usagePercent}%;`}></div>
          </div>
        </div>

        {#if usageSummary.expiry_buckets}
          {@const eb = usageSummary.expiry_buckets}
          <div class="toolbar-group" style="margin-top: 6px; font-size: 11px;">
            <span class="badge badge-danger mono">≤3天 {eb.within_3d}</span>
            <span class="badge badge-warn mono">≤7天 {eb.within_7d}</span>
            <span class="badge badge-accent mono">≤30天 {eb.within_30d}</span>
            <span class="badge mono">&gt;30天 {eb.beyond_30d}</span>
            {#if eb.no_expiry > 0}
              <span class="badge mono">无到期 {eb.no_expiry}</span>
            {/if}
          </div>
        {/if}

        {#if usageSummary.packages && usageSummary.packages.length > 0}
          <div style="display: flex; flex-direction: column; gap: 4px; margin-top: 6px;">
            {#each usageSummary.packages as pkg}
              <div class="metric-row">
                <span class="mono" style="font-size: 12px;">
                  {pkg.code}
                  {#if pkg.expire_day}
                    <span class="muted" style="font-size: 10.5px;"> · 到期 {pkg.expire_day}</span>
                  {/if}
                </span>
                <span class="mono muted">剩余 {pkg.remain} / {pkg.total} {pkg.unit}</span>
              </div>
            {/each}
          </div>
        {/if}
      {:else if activeAccount && usageError}
        <p class="card-desc text-danger" style="font-size: 12px;">{usageError}</p>
      {/if}
    </section>

    <div style="display: flex; flex-direction: column; gap: 14px;">
      <section class="card" aria-labelledby="rate-limit-title">
        <div class="card-header">
          <h2 id="rate-limit-title" class="card-title">流控观测与网关能力</h2>
          {#if rateLimit?.nightFree}
            <span class="badge badge-ok">夜间免费生效中（指定模型）</span>
          {/if}
        </div>

        {#if app.running && rateLimitError}
          <div class="badge badge-danger" style="white-space: normal;">
            流控信息读取失败：{rateLimitError}
          </div>
        {/if}

        {#if rateLimit?.rotation}
          <div class="toolbar-group">
            {#if rateLimit.rotation.soonest_expire_day}
              <span class="badge badge-warn">临期优先：{rateLimit.rotation.soonest_expire_day}</span>
            {/if}
            {#if rateLimit.rotation.active_uid}
              <span class="badge mono">调度 UID：{rateLimit.rotation.active_uid}</span>
            {/if}
          </div>
        {/if}

        {#if rateLimit?.models && Object.keys(rateLimit.models).length > 0}
          <div style="display: flex; flex-direction: column; gap: 4px;">
            {#each Object.entries(rateLimit.models) as [modelId, entry]}
              <div class="metric-row">
                <span class="mono" style="font-size: 11.5px;">{modelId}</span>
                <div class="toolbar-group">
                  <span
                    class="badge"
                    class:badge-danger={entry.isActiveAccountLimited}
                    class:badge-warn={!entry.isActiveAccountLimited && entry.state === 'limited'}
                    class:badge-ok={entry.state === 'normal' || entry.state === 'expired'}
                  >
                    {entry.isActiveAccountLimited
                      ? '当前账号受限'
                      : entry.state === 'limited'
                        ? '备用账号避让'
                        : '已恢复'}
                  </span>
                  {#if entry.lastSeenLocal}
                    <span class="mono muted" style="font-size: 11px;">{entry.lastSeenLocal}</span>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        {/if}

        {#if rateLimit?.fallbacks && Object.keys(rateLimit.fallbacks).length > 0}
          <div>
            <div class="card-desc" style="margin-bottom: 4px;">静默降级记录</div>
            {#each Object.entries(rateLimit.fallbacks) as [reqModel, fb]}
              <div class="metric-row">
                <span class="mono" style="font-size: 11.5px;">
                  {reqModel} → {fb.actual || '—'}
                </span>
                <span class="badge badge-warn">
                  {fb.reason || 'fallback'} ×{fb.count ?? 1}
                </span>
              </div>
            {/each}
          </div>
        {/if}

        {#if rateLimit?.rollingUsage && Object.keys(rateLimit.rollingUsage).length > 0}
          <div>
            <div class="card-desc" style="margin-bottom: 4px;">滑动窗口请求量（今日 / 5h）</div>
            {#each Object.entries(rateLimit.rollingUsage) as [modelId, ru]}
              <div class="metric-row">
                <span class="mono" style="font-size: 11.5px;">{modelId}</span>
                <span class="mono muted" style="font-size: 11px;">
                  今日 {ru.reqsToday ?? 0} · 5h {ru.reqs5h ?? 0}
                  {#if (ru.err429_today ?? 0) > 0}
                    <span class="text-danger"> · 429×{ru.err429_today}</span>
                  {/if}
                </span>
              </div>
            {/each}
          </div>
        {/if}

        {#if rateLimit?.server}
          <div class="toolbar-group">
            {#each rateLimit.server.protocols ?? [] as proto}
              <span class="badge badge-accent">{proto}</span>
            {/each}
            {#if rateLimit.server.maxBodyMb}
              <span class="badge">请求上限 {rateLimit.server.maxBodyMb} MB</span>
            {/if}
          </div>
        {/if}
      </section>

      <section class="card" aria-labelledby="rotation-policy-title">
        <div class="card-header">
          <h2 id="rotation-policy-title" class="card-title">多账号调度策略</h2>
          <span
            class="badge"
            class:badge-ok={rotationSummary.badgeVariant === 'success'}
            class:badge-accent={rotationSummary.badgeVariant === 'info'}
          >
            {rotationSummary.badgeText}
          </span>
        </div>

        <div class="form-row">
          <label for="select-rotate-mode" class="form-info">
            <div class="form-label">调度模式</div>
          </label>
          <select
            id="select-rotate-mode"
            class="select"
            value={draftRotateMode}
            onchange={handleRotateModeChange}
          >
            <option value="off">关闭调度（固定活跃账号）</option>
            <option value="failover">限流自动故障转移 (failover)</option>
            <option value="roundrobin">按次数均衡轮换 (roundrobin)</option>
          </select>
        </div>

        {#if rotationSummary.showCountInput}
          <div class="form-row">
            <label for="input-rotate-count" class="form-info">
              <div class="form-label">每次轮换请求阈值 (1–100)</div>
            </label>
            <input
              id="input-rotate-count"
              type="number"
              min="1"
              max="100"
              class="input mono"
              style="width: 90px;"
              bind:value={draftRotateCount}
              oninput={handleRotateCountInput}
            />
          </div>
        {/if}

        <p class="card-desc">{rotationSummary.hintText}</p>
        {#if showSingleRoundRobinWarn}
          <p class="text-warning" style="font-size: 12px;">
            轮换调度无效（N=1 等价原地不动），建议至少登录两个账号并调高切换计数。
          </p>
        {/if}

        <div class="toolbar">
          <span id="rotation-active-uid" class="card-desc mono">
            {rotationSavedHint || `活跃 UID：${rateLimit?.rotation?.active_uid || activeAccount?.uid || '—'}`}
          </span>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            disabled={rotationSaving}
            onclick={() => void saveRotationPolicy()}
          >
            {rotationSaving ? '保存中...' : '保存调度策略'}
          </button>
        </div>
      </section>
    </div>
  </div>

  {#if accounts.length > 0}
    <section class="card" aria-labelledby="accounts-pool-title">
      <div class="card-header">
        <h2 id="accounts-pool-title" class="card-title">多账号池 ({accounts.length})</h2>
      </div>
      <div class="accounts-grid">
        {#each accounts as acc (acc.uid)}
          {@const cooldowns = (rateLimit?.accountCooldowns ?? []).filter((c) => c.uid === acc.uid)}
          <div class="account-card" class:active={acc.is_active}>
            <div class="card-header">
              <span>
                <strong>{acc.nickname || acc.phone_number || acc.uid}</strong>
                <span class={acc.is_intl ? 'badge badge-accent' : 'badge'} style="margin-left: 6px; font-size: 10.5px;">
                  {acc.is_intl ? '国际 Global' : '国内 CN'}
                </span>
              </span>
              <span class="badge" class:badge-ok={acc.is_active}>
                {acc.is_active ? '● 活跃中' : '○ 待机就绪'}
              </span>
            </div>
            <div class="mono muted" style="font-size: 11px;">UID: {acc.uid}</div>
            <div style="font-size: 11.5px;">
              <span class={isCredentialUnusable(acc) ? 'text-danger' : 'text-success'}>
                {acc.token_invalid_reason ? '凭据已失效（需重登）' : acc.token_expired ? '凭据已过期' : '凭据有效'}
              </span>
              <span class="muted"> · {formatExpire(acc.token_expires_at)}</span>
            </div>
            {#if acc.token_invalid_reason}
              <div class="text-danger" style="font-size: 11px;" title={acc.token_invalid_reason}>
                {acc.token_invalid_reason}
              </div>
            {/if}

            {#if cooldowns.length > 0}
              <div class="toolbar-group">
                {#each cooldowns as cd}
                  <span class="badge badge-warn mono">
                    冷却 {cd.model} ({cd.remainingSec ?? '?'}s)
                  </span>
                {/each}
              </div>
            {/if}

            <div class="toolbar-group" style="margin-top: auto;">
              {#if acc.token_invalid_reason}
                <button
                  type="button"
                  class="btn btn-primary btn-sm"
                  onclick={() => app.setOAuthDrawerOpen(true)}
                >
                  重新登录
                </button>
              {/if}
              {#if !acc.is_active}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  disabled={switchingUid !== null}
                  onclick={() => void switchAccount(acc.uid)}
                >
                  设为活跃
                </button>
              {/if}
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onclick={() => void togglePinAccount(acc)}
                title="按区域严格锁定该账号（启用后绝不自动换号）"
              >
                {isAccountPinned(acc) ? '🔒 已锁定' : '锁定'}
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                disabled={refreshingTokenUid !== null}
                onclick={() => void refreshToken(acc.uid)}
              >
                刷新
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-sm text-danger"
                onclick={() => void deleteAccount(acc)}
              >
                删除
              </button>
            </div>
          </div>
        {/each}
      </div>
    </section>
  {/if}
</div>
