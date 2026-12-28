<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { copyToClipboard, invokeTauri } from '../lib/api/tauri';
  import type {
    AccountItem,
    ModelMetaItem,
    ProbeRegion,
    RateLimitPayload,
    TestChatResult,
    TestProtocol,
  } from '../lib/api/types';
  import { createSeq } from '../lib/domain/guards';
  import { effectiveApiKey } from '../lib/domain/agents-snippets';
  import { app } from '../lib/stores/app.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  let rateLimit = $state<RateLimitPayload | null>(null);
  let rateLimitError = $state<string | null>(null);
  let accounts = $state<AccountItem[]>([]);
  let accountsLoaded = $state(false);
  let accountsError = $state<string | null>(null);

  let testProtocol = $state<TestProtocol>('chat');
  let testRegion = $state<ProbeRegion>('cn');
  let regionTouched = false;
  let testModel = $state('');
  let modelMenuOpen = $state(false);
  let modelMenuStyle = $state('top: 0px; left: 0px;');
  let modelSearch = $state('');
  let modelPickerEl = $state<HTMLDivElement | null>(null);
  let modelTriggerEl = $state<HTMLButtonElement | null>(null);

  let modelsByRegion = $state<Record<ProbeRegion, ModelMetaItem[] | null>>({
    cn: null,
    intl: null,
  });
  let modelsLoading = $state(false);
  let modelsError = $state<string | null>(null);

  let testRunning = $state(false);
  let testResult = $state<TestChatResult | null>(null);
  let testError = $state<string | null>(null);

  const rlSeq = createSeq();
  const accSeq = createSeq();
  const modelsSeq = createSeq();
  const testSeq = createSeq();
  let unsubStatus: (() => void) | null = null;

  const port = $derived(app.effectivePort);
  const baseUrl = $derived(`http://127.0.0.1:${port}/v1`);
  const maskedKey = $derived(effectiveApiKey(settings.cfg.api_key));
  const serverProtocols = $derived(rateLimit?.server?.protocols ?? []);

  const cnUsableAccounts = $derived(accounts.filter((a) => !a.is_intl && !a.token_invalid_reason));
  const intlUsableAccounts = $derived(accounts.filter((a) => Boolean(a.is_intl) && !a.token_invalid_reason));
  const selectedRegionLabel = $derived(testRegion === 'intl' ? '国际版' : '国内版');
  const selectedRegionHasAccount = $derived(
    testRegion === 'intl' ? intlUsableAccounts.length > 0 : cnUsableAccounts.length > 0
  );

  const currentRegionModels = $derived(modelsByRegion[testRegion] ?? []);
  const filteredProbeModels = $derived.by(() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return currentRegionModels;
    return currentRegionModels.filter(
      (m) => m.id.toLowerCase().includes(q) || (m.name && m.name.toLowerCase().includes(q))
    );
  });

  const probeButtonDisabled = $derived(
    !app.running || testRunning || !selectedRegionHasAccount || !testModel.trim()
  );
  const probeButtonTitle = $derived.by(() => {
    if (!app.running) return '请先启动反代服务';
    if (accountsLoaded && !selectedRegionHasAccount) return `当前没有可用的${selectedRegionLabel}账号`;
    if (!testModel.trim()) return '请先展开并选择要探测的模型';
    return '发起实时连通性测试';
  });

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

  function regionBadgeText(region: string | null | undefined): string {
    return region === 'intl' ? '国际 Global' : '国内 CN';
  }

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

  async function loadAccounts() {
    const seq = accSeq.next();
    accountsError = null;
    try {
      const res = await invokeTauri<AccountItem[]>('accounts_list', {});
      if (!accSeq.isCurrent(seq)) return;
      const list = Array.isArray(res) ? res : [];
      accounts = list;
      accountsLoaded = true;
      if (!regionTouched && list.length > 0) {
        const active = list.find((a) => a.is_active);
        if (active) {
          testRegion = active.is_intl ? 'intl' : 'cn';
        } else if (
          list.some((a) => a.is_intl && !a.token_invalid_reason) &&
          !list.some((a) => !a.is_intl && !a.token_invalid_reason)
        ) {
          testRegion = 'intl';
        } else {
          testRegion = 'cn';
        }
      }
    } catch (err) {
      if (!accSeq.isCurrent(seq)) return;
      accountsLoaded = true;
      accountsError = String(err);
    }
  }

  async function fetchRegionModels(region: ProbeRegion, force = false) {
    if (!force && modelsByRegion[region] !== null) return;
    const seq = modelsSeq.next();
    modelsLoading = true;
    modelsError = null;
    try {
      const list = await invokeTauri<ModelMetaItem[]>('models_fetch_all', { region });
      if (!modelsSeq.isCurrent(seq)) return;
      modelsByRegion[region] = Array.isArray(list) ? list : [];
    } catch (err) {
      if (!modelsSeq.isCurrent(seq)) return;
      modelsError = String(err);
    } finally {
      if (modelsSeq.isCurrent(seq)) {
        modelsLoading = false;
      }
    }
  }

  function updateModelMenuPosition() {
    if (!modelTriggerEl) return;
    const rect = modelTriggerEl.getBoundingClientRect();
    const vw = typeof window !== 'undefined' ? window.innerWidth : 960;
    const left = Math.min(Math.max(8, rect.left), Math.max(8, vw - 320));
    modelMenuStyle = `top: ${Math.round(rect.bottom + 6)}px; left: ${Math.round(left)}px;`;
  }

  function selectRegion(next: ProbeRegion) {
    if (next === testRegion) return;
    regionTouched = true;
    testRegion = next;
    testModel = '';
    modelSearch = '';
    modelMenuOpen = false;
    modelsSeq.invalidate();
    modelsLoading = false;
    modelsError = null;
    testSeq.invalidate();
    testRunning = false;
    testResult = null;
    testError = null;
  }

  function toggleModelMenu() {
    if (!modelMenuOpen) {
      updateModelMenuPosition();
      modelMenuOpen = true;
      if (selectedRegionHasAccount && modelsByRegion[testRegion] === null && !modelsLoading) {
        void fetchRegionModels(testRegion, false);
      }
    } else {
      modelMenuOpen = false;
    }
  }

  function selectProbeModel(modelId: string) {
    testModel = modelId;
    modelMenuOpen = false;
    modelSearch = '';
    modelTriggerEl?.focus();
  }

  function clearProbeModel() {
    testModel = '';
    modelSearch = '';
    modelTriggerEl?.focus();
  }

  function handleModelDropdownKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && modelMenuOpen) {
      e.preventDefault();
      e.stopPropagation();
      modelMenuOpen = false;
      modelTriggerEl?.focus();
    }
  }

  function handleWindowClick(e: MouseEvent) {
    if (!modelMenuOpen || !modelPickerEl) return;
    if (e.target instanceof Node && !modelPickerEl.contains(e.target)) {
      modelMenuOpen = false;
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
    const modelId = testModel.trim();
    if (!app.running || testRunning || !selectedRegionHasAccount || !modelId) return;
    const seq = testSeq.next();
    testRunning = true;
    testError = null;
    try {
      const res = await invokeTauri<TestChatResult>('proxy_test_chat', {
        port,
        model: modelId,
        protocol: testProtocol,
        region: testRegion,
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
    void loadAccounts();
    unsubStatus = app.onServiceStatusChange((isRunning) => {
      if (isRunning) {
        void loadRateLimit();
        void loadAccounts();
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
    accSeq.invalidate();
    modelsSeq.invalidate();
    testSeq.invalidate();
    unsubStatus?.();
  });
</script>

<svelte:window onclick={handleWindowClick} />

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
      <span class="card-desc">显式区分国内版与国际版账号，手动展开选择对应区域模型后发起探测</span>
    </div>

    <div class="toolbar">
      <div class="toolbar-group">
        <div class="segmented-tabs" role="group" aria-label="探测区域">
          <button
            id="btn-probe-region-cn"
            type="button"
            class="seg-tab"
            aria-pressed={testRegion === 'cn'}
            onclick={() => selectRegion('cn')}
          >
            国内版 CN
            {#if accountsLoaded}
              <span class="mono muted" style="margin-left: 4px;">({cnUsableAccounts.length})</span>
            {/if}
          </button>
          <button
            id="btn-probe-region-intl"
            type="button"
            class="seg-tab"
            aria-pressed={testRegion === 'intl'}
            onclick={() => selectRegion('intl')}
          >
            国际版 Global
            {#if accountsLoaded}
              <span class="mono muted" style="margin-left: 4px;">({intlUsableAccounts.length})</span>
            {/if}
          </button>
        </div>

        <label for="select-test-protocol" class="card-desc">测试协议</label>
        <select id="select-test-protocol" class="select" bind:value={testProtocol}>
          <option value="chat">OpenAI Chat (/v1/chat/completions)</option>
          <option value="messages">Anthropic Messages (/v1/messages)</option>
          <option value="responses">OpenAI Responses (/v1/responses)</option>
        </select>

        <span class="card-desc">模型</span>
        <div
          id="probe-model-dropdown"
          bind:this={modelPickerEl}
          class="tag-dropdown probe-model-picker-wrap"
        >
          <button
            id="btn-probe-model-picker"
            bind:this={modelTriggerEl}
            type="button"
            class="btn btn-secondary btn-sm probe-model-trigger"
            class:mono={Boolean(testModel)}
            aria-label="探测模型"
            aria-expanded={modelMenuOpen}
            aria-haspopup="listbox"
            onclick={toggleModelMenu}
            onkeydown={handleModelDropdownKeydown}
          >
            <span class="truncate" class:muted={!testModel}>{testModel || '选择模型'}</span>
            <span aria-hidden="true">{modelMenuOpen ? '▴' : '▾'}</span>
          </button>
          {#if testModel}
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              aria-label="清空已选模型"
              title="清空已选模型"
              onclick={clearProbeModel}
            >
              ×
            </button>
          {/if}

          {#if modelMenuOpen}
            <div
              class="tag-menu probe-model-menu"
              style={modelMenuStyle}
              role="presentation"
              onkeydown={handleModelDropdownKeydown}
            >
              <div class="probe-model-menu-head">
                <input
                  type="search"
                  class="input input-sm"
                  style="flex: 1;"
                  placeholder="搜索模型 ID..."
                  aria-label="搜索探测模型"
                  bind:value={modelSearch}
                />
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  disabled={modelsLoading || !selectedRegionHasAccount}
                  onclick={() => void fetchRegionModels(testRegion, true)}
                >
                  {modelsLoading ? '...' : '刷新'}
                </button>
              </div>

              {#if !selectedRegionHasAccount}
                <div class="card-desc" style="padding: 8px 4px;">
                  当前没有可用的{selectedRegionLabel}账号，无法拉取模型列表
                </div>
              {:else if modelsLoading && currentRegionModels.length === 0}
                <div class="card-desc" style="padding: 8px 4px;">正在加载{selectedRegionLabel}模型...</div>
              {:else if modelsError}
                <div class="badge badge-danger" style="white-space: normal;">{modelsError}</div>
              {:else}
                <div
                  class="probe-model-menu-list"
                  role="listbox"
                  tabindex="-1"
                  aria-label="选择要探测的模型"
                >
                  {#if filteredProbeModels.length === 0}
                    <div class="card-desc" style="padding: 8px 4px;">没有匹配的模型</div>
                  {:else}
                    {#each filteredProbeModels as m (m.id)}
                      <button
                        type="button"
                        role="option"
                        class="tag-menu-item probe-model-option"
                        class:active={testModel === m.id}
                        aria-selected={testModel === m.id}
                        onclick={() => selectProbeModel(m.id)}
                      >
                        <span class="mono truncate">{m.id}</span>
                        {#if m.availability === 'unavailable'}
                          <span class="badge badge-warn">需授权</span>
                        {:else if m.credits && m.credits !== '—'}
                          <span class="mono muted" style="font-size: 11px;">{m.credits}</span>
                        {/if}
                      </button>
                    {/each}
                  {/if}
                </div>
              {/if}
            </div>
          {/if}
        </div>
      </div>

      <button
        id="btn-test-chat"
        type="button"
        class="btn btn-primary"
        disabled={probeButtonDisabled}
        title={probeButtonTitle}
        onclick={() => void runConnectivityTest()}
      >
        {testRunning ? '探测中...' : '测试连通性'}
      </button>
    </div>

    {#if accountsError}
      <div class="badge badge-danger" style="white-space: normal;">账号列表读取失败：{accountsError}</div>
    {:else if accountsLoaded && !selectedRegionHasAccount}
      <div class="badge badge-warn" style="white-space: normal;">
        当前没有可用的{selectedRegionLabel}账号，请先在「账号与资产」中授权登录或导入{selectedRegionLabel}账号
      </div>
    {/if}

    {#if testError}
      <div class="badge badge-danger" style="white-space: normal;">{testError}</div>
    {:else if testResult}
      <div class="card" style="background: var(--bg-elevated); padding: 12px;">
        <div class="toolbar">
          <div class="toolbar-group">
            <span class="badge" class:badge-ok={testResult.success} class:badge-danger={!testResult.success}>
              {testResult.success ? '探测通过' : '探测失败'}
            </span>
            <span class="badge" class:badge-accent={(testResult.region ?? testRegion) === 'intl'}>
              {regionBadgeText(testResult.region ?? testRegion)}
            </span>
            {#if testResult.account_label}
              <span class="badge">账号 {testResult.account_label}</span>
            {/if}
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
