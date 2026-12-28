<script lang="ts">
  import { onDestroy } from 'svelte';
  import { copyToClipboard, invokeTauri, openExternal } from '../lib/api/tauri';
  import type { LoginState, TokenPollResult } from '../lib/api/types';
  import { app } from '../lib/stores/app.svelte.ts';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  interface Props {
    onAuthorized?: () => void;
  }

  let { onAuthorized }: Props = $props();

  type LoginRegion = 'cn' | 'intl';

  let region = $state<LoginRegion>('cn');
  let busy = $state(false);
  let activeAuthUrl = $state('');
  let pendingRetryState = $state<string | null>(null);
  let statusText = $state('点击「开始网页授权登录」拉起浏览器完成腾讯 CodeBuddy / WorkBuddy 授权。');

  let pollGen = 0;
  let pollInFlight = false;
  let pollTimer: ReturnType<typeof setInterval> | null = null;

  function clearPollingTimer() {
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function finishAuthorized() {
    ++pollGen;
    clearPollingTimer();
    busy = false;
    activeAuthUrl = '';
    pendingRetryState = null;
    statusText = '登录成功！';
    toast.push('登录成功！已自动保存凭据并更新活跃账号', 'success');
    app.setOAuthDrawerOpen(false);
    onAuthorized?.();
  }

  function selectRegion(next: LoginRegion) {
    if (region === next) return;
    cancelOAuth();
    region = next;
    statusText =
      next === 'intl'
        ? '国际版（www.workbuddy.ai）：点击「开始网页授权登录」完成授权。'
        : '国内版（copilot.tencent.com）：点击「开始网页授权登录」完成授权。';
  }

  function startPolling(oauthState: string, targetRegion: LoginRegion, gen: number) {
    clearPollingTimer();
    let attempts = 0;

    pollTimer = setInterval(async () => {
      if (gen !== pollGen) {
        clearPollingTimer();
        return;
      }
      if (pollInFlight) return;

      attempts += 1;
      if (attempts > 120) {
        ++pollGen;
        clearPollingTimer();
        busy = false;
        statusText = '授权轮询超时（约 4 分钟），请重新发起授权。';
        toast.push('授权等待超时，请重试', 'warning');
        return;
      }

      pollInFlight = true;
      try {
        const res = await invokeTauri<TokenPollResult>('auth_poll', {
          state: oauthState,
          region: targetRegion,
        });
        if (gen !== pollGen) return;

        if (res?.code === 0) {
          if (res.persisted === true) {
            finishAuthorized();
          } else {
            ++pollGen;
            clearPollingTimer();
            busy = false;
            pendingRetryState = oauthState;
            statusText = res.persist_error || '已获取授权令牌，但保存账号资料失败，请重试保存。';
            toast.push(statusText, 'error');
          }
        }
      } catch (err) {
        if (gen !== pollGen) return;
        statusText = `轮询等待中（最近响应异常: ${String(err)}）`;
      } finally {
        pollInFlight = false;
      }
    }, 2000);
  }

  async function retryPersist() {
    if (!pendingRetryState || busy) return;
    const retryState = pendingRetryState;
    const targetRegion = region;
    const gen = ++pollGen;
    busy = true;
    statusText = '正在重试拉取账号资料并保存凭据...';
    try {
      const res = await invokeTauri<TokenPollResult>('auth_retry_persist', {
        state: retryState,
        region: targetRegion,
      });
      if (gen !== pollGen) return;
      if (res?.code === 0 && res.persisted === true) {
        finishAuthorized();
      } else {
        busy = false;
        statusText = res?.persist_error || '重试保存账号资料仍失败，请稍后再试或重新授权。';
        toast.push(statusText, 'error');
      }
    } catch (err) {
      if (gen !== pollGen) return;
      busy = false;
      statusText = `重试保存失败: ${String(err)}`;
      toast.push(statusText, 'error');
    }
  }

  async function startOAuth() {
    const gen = ++pollGen;
    const targetRegion = region;
    const platform = targetRegion === 'intl' ? 'workbuddy' : 'console';
    clearPollingTimer();
    busy = true;
    activeAuthUrl = '';
    pendingRetryState = null;
    statusText =
      targetRegion === 'intl'
        ? '正在向国际版 WorkBuddy AI 请求授权链接...'
        : '正在向控制台请求授权链接...';

    try {
      const res = await invokeTauri<LoginState>('auth_begin', {
        platform,
        region: targetRegion,
      });
      if (gen !== pollGen) return;

      activeAuthUrl = res.auth_url;
      statusText = '已在浏览器中打开授权页面，等待授权完成...';

      await openExternal(res.auth_url, {
        onBlocked: (msg) => toast.push(msg, 'warning'),
      });
      if (gen !== pollGen) return;

      startPolling(res.state, targetRegion, gen);
    } catch (err) {
      if (gen !== pollGen) return;
      busy = false;
      statusText = `启动授权失败: ${String(err)}`;
      toast.push(statusText, 'error');
    }
  }

  function cancelOAuth() {
    ++pollGen;
    clearPollingTimer();
    busy = false;
    activeAuthUrl = '';
    pendingRetryState = null;
    statusText = '已取消本次授权流程。';
  }

  function closeDrawer() {
    cancelOAuth();
    app.setOAuthDrawerOpen(false);
  }

  async function reopenBrowser() {
    if (!activeAuthUrl) return;
    await openExternal(activeAuthUrl, {
      onBlocked: (msg) => toast.push(msg, 'warning'),
    });
  }

  async function copyAuthLink() {
    if (!activeAuthUrl) return;
    const ok = await copyToClipboard(activeAuthUrl);
    if (ok) toast.push('已复制授权链接', 'info');
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && app.oauthDrawerOpen && !confirm.state.open) {
      e.preventDefault();
      closeDrawer();
    }
  }

  onDestroy(() => {
    ++pollGen;
    clearPollingTimer();
  });
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if app.oauthDrawerOpen}
  <div
    class="drawer-backdrop"
    role="presentation"
    onclick={(e) => {
      if (e.target === e.currentTarget) closeDrawer();
    }}
  >
    <div class="drawer-panel" role="dialog" aria-modal="true" aria-labelledby="oauth-drawer-title">
      <div class="card-header">
        <h2 id="oauth-drawer-title" class="card-title">网页授权登录</h2>
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          aria-label="关闭授权抽屉"
          onclick={closeDrawer}
        >
          ✕
        </button>
      </div>

      <p id="oauth-status-text" class="text-secondary">{statusText}</p>

      <div class="toolbar-group" role="group" aria-label="登录区域">
        <button
          id="btn-oauth-region-cn"
          type="button"
          class={region === 'cn' ? 'btn btn-primary btn-sm' : 'btn btn-secondary btn-sm'}
          aria-pressed={region === 'cn'}
          onclick={() => selectRegion('cn')}
        >
          国内版 CN
        </button>
        <button
          id="btn-oauth-region-intl"
          type="button"
          class={region === 'intl' ? 'btn btn-primary btn-sm' : 'btn btn-secondary btn-sm'}
          aria-pressed={region === 'intl'}
          onclick={() => selectRegion('intl')}
        >
          国际版 Global
        </button>
      </div>

      <div class="toolbar-group">
        <button
          id="btn-oauth-start"
          type="button"
          class="btn btn-primary"
          disabled={busy}
          onclick={() => void startOAuth()}
        >
          开始网页授权登录
        </button>
        {#if pendingRetryState}
          <button
            id="btn-oauth-retry-persist"
            type="button"
            class="btn btn-secondary"
            disabled={busy}
            onclick={() => void retryPersist()}
          >
            重试保存账号
          </button>
        {/if}
        <button
          id="btn-oauth-cancel"
          type="button"
          class="btn btn-secondary"
          onclick={cancelOAuth}
        >
          取消授权
        </button>
      </div>

      {#if activeAuthUrl}
        <div class="card" style="padding: 12px;">
          <div class="card-title" style="font-size: 12px;">手动授权链接</div>
          <p class="card-desc">若浏览器未自动弹出，可点击下方按钮打开或复制链接手动访问。</p>
          <input
            id="oauth-link-input"
            type="text"
            class="input mono"
            readonly
            value={activeAuthUrl}
            aria-label="授权链接"
          />
          <div class="toolbar-group">
            <button
              id="btn-open-browser"
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => void reopenBrowser()}
            >
              在浏览器中打开
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              onclick={() => void copyAuthLink()}
            >
              复制链接
            </button>
          </div>
        </div>
      {/if}
    </div>
  </div>
{/if}
