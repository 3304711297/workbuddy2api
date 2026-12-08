<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { copyToClipboard, invokeTauri } from '../lib/api/tauri';
  import type { RateLimitPayload, TestChatResult, TestProtocol } from '../lib/api/types';
  import { createSeq } from '../lib/domain/guards';
  import { effectiveApiKey } from '../lib/domain/agents-snippets';
  import { app } from '../lib/stores/app.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  let rateLimit = $state<RateLimitPayload | null>(null);
  let rateLimitError = $state<string | null>(null);
  let testProtocol = $state<TestProtocol>('chat');
  let testModel = $state('glm-5.3-flash');
  let testRunning = $state(false);
  let testResult = $state<TestChatResult | null>(null);
  let testError = $state<string | null>(null);

  const rlSeq = createSeq();
  const testSeq = createSeq();
  let unsubStatus: (() => void) | null = null;

  const port = $derived(app.effectivePort);
  const baseUrl = $derived(`http://127.0.0.1:${port}/v1`);
  const maskedKey = $derived(effectiveApiKey(settings.cfg.api_key));
  const serverProtocols = $derived(rateLimit?.server?.protocols ?? []);

  const protocolCards = $derived([
    {
      name: 'OpenAI Chat',
      path: '/v1/chat/completions',
      url: `http://127.0.0.1:${port}/v1/chat/completions`,
    },
    {
      name: 'Anthropic',
      path: '/v1/messages',
      url: `http://127.0.0.1:${port}/v1/messages`,
    },
    {
      name: 'Responses',
      path: '/v1/responses',
      url: `http://127.0.0.1:${port}/v1/responses`,
    },
  ]);

  async function loadRateLimit() {
    const seq = rlSeq.next();
    rateLimitError = null;
    try {
      const res = await invokeTauri<RateLimitPayload | null>('proxy_rate_limit', { port });
      if (rlSeq.isCurrent(seq)) {
        rateLimit = res ?? null;
        rateLimitError = null;
      }
    } catch (err) {
      if (rlSeq.isCurrent(seq)) {
        rateLimit = null;
        rateLimitError = app.running ? String(err) : null;
      }
    }
  }

  function formatTestResultOutput(res: TestChatResult): string {
    if (res.error) return res.error;
    if (res.response) return res.response;
    return res.success
      ? '（接口返回空文本内容）'
      : '探测失败：上游未返回文本内容，也未提供详细错误信息（可能返回了空流或被鉴权/风控拦截）';
  }

  async function copyText(text: string, label: string) {
    const ok = await copyToClipboard(text);
    if (ok) toast.push(`已复制 ${label}`, 'info');
  }

  async function runConnectivityTest() {
    if (!app.running || testRunning) return;
    const seq = testSeq.next();
    testRunning = true;
    testError = null;
    try {
      const res = await invokeTauri<TestChatResult>('proxy_test_chat', {
        port,
        model: testModel.trim() || 'glm-5.3-flash',
        protocol: testProtocol,
      });
      if (!testSeq.isCurrent(seq) || !app.running) return;
      testResult = res;
    } catch (err) {
      if (!testSeq.isCurrent(seq) || !app.running) return;
      testResult = null;
      testError = String(err);
      toast.push(`连通性测试失败: ${testError}`, 'error');
    } finally {
      if (testSeq.isCurrent(seq)) {
        testRunning = false;
      }
    }
  }

  onMount(() => {
    void loadRateLimit();
    unsubStatus = app.onServiceStatusChange((isRunning) => {
      if (isRunning) {
        void loadRateLimit();
      } else {
        rlSeq.invalidate();
        testSeq.invalidate();
        testRunning = false;
        rateLimit = null;
        rateLimitError = null;
      }
    });
  });

  onDestroy(() => {
    rlSeq.invalidate();
    testSeq.invalidate();
    unsubStatus?.();
  });
</script>

<div class="workspace-stack">
  <div class="bento-grid">
    <section class="card" aria-labelledby="gateway-status-title">
      <div class="card-header">
        <h2 id="gateway-status-title" class="card-title">网关运行状态</h2>
        <span class="badge" class:badge-ok={app.running} class:badge-danger={!app.running}>
          {app.running ? '在线监听' : '已停止'}
        </span>
      </div>

      <div class="metric-row">
        <span class="muted">监听地址</span>
        <span class="mono">{settings.cfg.listen_host}:{port}</span>
      </div>
      <div class="metric-row">
        <span class="muted">运行架构</span>
        <span class="badge">{app.runtimeModeLabel}</span>
      </div>
      <div class="metric-row">
        <span class="muted">内容脱敏</span>
        <span class="badge">{settings.cfg.desensitize ? '已开启' : '已关闭'}</span>
      </div>
      <div class="metric-row">
        <span class="muted">活跃账号</span>
        <span>{app.activeAccountName || '未指定'}</span>
      </div>
      <div class="metric-row">
        <span class="muted">支持协议</span>
        <div id="dash-protocol-badge" class="toolbar-group" style="justify-content: flex-end;">
          {#if serverProtocols.length > 0}
            {#each serverProtocols as proto}
              <span class="badge badge-accent">{proto}</span>
            {/each}
          {:else if app.running && rateLimitError}
            <span class="badge badge-danger" title={rateLimitError}>协议同步失败：{rateLimitError}</span>
          {:else}
            <span class="card-desc">{app.running ? '正在同步协议列表...' : '启动服务后获取'}</span>
          {/if}
        </div>
      </div>
      <div class="metric-row">
        <span class="muted">最近健康探测</span>
        <span class="mono">{app.lastHealthTime || '—'}</span>
      </div>
    </section>

    <section class="card" aria-labelledby="endpoints-overview-title">
      <div class="card-header">
        <h2 id="endpoints-overview-title" class="card-title">接入端点速览</h2>
        {#if rateLimit?.server?.maxBodyMb}
          <span class="badge">上限 {rateLimit.server.maxBodyMb} MB</span>
        {/if}
      </div>

      <div>
        <div class="card-desc" style="margin-bottom: 4px;">
          Base URL
          {#if app.portPendingRestart}
            <span class="badge badge-warn" style="margin-left: 6px;">重启后生效 :{settings.cfg.port}</span>
          {/if}
        </div>
        <div class="copy-row">
          <div class="copy-value">{baseUrl}</div>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(baseUrl, 'Base URL')}
          >
            复制
          </button>
        </div>
      </div>

      <div>
        <div class="card-desc" style="margin-bottom: 4px;">API Key（客户端鉴权）</div>
        <div class="copy-row">
          <div class="copy-value">{maskedKey}</div>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(maskedKey, 'API Key')}
          >
            复制
          </button>
        </div>
      </div>

      <div class="protocol-grid">
        {#each protocolCards as p}
          <div class="proto-card">
            <div style="display: flex; align-items: center; justify-content: space-between; gap: 4px;">
              <strong style="font-size: 11.5px;">{p.name}</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                style="padding: 1px 6px; font-size: 11px;"
                onclick={() => void copyText(p.url, `${p.name} 端点`)}
              >
                复制
              </button>
            </div>
            <div class="mono muted truncate" style="font-size: 11px;" title={p.url}>{p.url}</div>
          </div>
        {/each}
      </div>
    </section>
  </div>

  <section class="card" aria-labelledby="connectivity-probe-title">
    <div class="card-header">
      <h2 id="connectivity-probe-title" class="card-title">实时连通性探测</h2>
      <span class="card-desc">直接向本机监听端口发起最小对话请求，验证全链路与首字延迟</span>
    </div>

    <div class="toolbar">
      <div class="toolbar-group">
        <label for="select-test-protocol" class="card-desc">测试协议</label>
        <select id="select-test-protocol" class="select" bind:value={testProtocol}>
          <option value="chat">OpenAI Chat (/v1/chat/completions)</option>
          <option value="messages">Anthropic Messages (/v1/messages)</option>
          <option value="responses">OpenAI Responses (/v1/responses)</option>
        </select>

        <label for="input-test-model" class="card-desc">模型</label>
        <input
          id="input-test-model"
          type="text"
          class="input mono"
          style="width: 170px;"
          bind:value={testModel}
        />
      </div>

      <button
        id="btn-test-chat"
        type="button"
        class="btn btn-primary"
        disabled={!app.running || testRunning}
        title={app.running ? '发起实时连通性测试' : '请先启动反代服务'}
        onclick={() => void runConnectivityTest()}
      >
        {testRunning ? '探测中...' : '测试连通性'}
      </button>
    </div>

    {#if testError}
      <div class="badge badge-danger" style="white-space: normal;">{testError}</div>
    {:else if testResult}
      <div class="card" style="background: var(--bg-elevated); padding: 12px;">
        <div class="toolbar">
          <div class="toolbar-group">
            <span class="badge" class:badge-ok={testResult.success} class:badge-danger={!testResult.success}>
              {testResult.success ? '探测通过' : '探测失败'}
            </span>
            <span class="badge">{testResult.protocol}</span>
            <span class="badge mono">{testResult.model}</span>
            <span class="badge badge-accent mono">
              {testResult.ttft_ms != null ? `TTFT ${testResult.ttft_ms}ms` : 'TTFT —'}
            </span>
            <span class="badge mono">总耗时 {testResult.latency_ms}ms</span>
          </div>
        </div>
        <pre class="code-block" style="margin-top: 8px;">{formatTestResultOutput(testResult)}</pre>
      </div>
    {/if}
  </section>
</div>
