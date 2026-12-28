<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import ModelEditModal from '../components/ModelEditModal.svelte';
  import { copyToClipboard, invokeTauri } from '../lib/api/tauri';
  import type { AgentStatus, HermesEndpointGuide, ModelMetaItem } from '../lib/api/types';
  import {
    buildClaudeSnippet,
    buildCodexSnippet,
    buildOverviewSnippets,
    patchHermesYamlApiKey,
  } from '../lib/domain/agents-snippets';
  import { createSeq } from '../lib/domain/guards';
  import {
    computeTagCounts,
    describeRegionalMultipliers,
    filterModels,
    filterModelTags,
    getNextWindowBoundaryDelayMs,
    isNightWindowNow,
    resolveBadgeAppearance,
    sortModels,
  } from '../lib/domain/models';
  import { app } from '../lib/stores/app.svelte.ts';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  let models = $state<ModelMetaItem[]>([]);
  let modelsSyncing = $state(false);
  let modelsError = $state<string | null>(null);
  let searchQuery = $state('');
  let selectedTag = $state('ALL');
  let sortField = $state<'id' | 'credits' | null>(null);
  let sortOrder = $state<'asc' | 'desc' | null>(null);
  let editingModel = $state<ModelMetaItem | null>(null);
  let now = $state(new Date());

  let tagMenuOpen = $state(false);
  let tagMenuStyle = $state('top: 0px; left: 0px;');
  let tagBtnEl = $state<HTMLButtonElement | null>(null);
  let tagDropdownEl = $state<HTMLDivElement | null>(null);

  let agentStatus = $state<AgentStatus | null>(null);
  let hermesGuide = $state<HermesEndpointGuide | null>(null);
  let agentsLoading = $state(false);
  let zcodeBusy = $state(false);

  const modelsSeq = createSeq();
  const agentsSeq = createSeq();
  let boundaryTimer: ReturnType<typeof setTimeout> | null = null;

  const cleanModels = $derived(
    models.map((m) => ({
      ...m,
      tags: filterModelTags(m.tags),
    }))
  );
  const tagCounts = $derived(computeTagCounts(cleanModels));
  const filteredModels = $derived(
    sortModels(filterModels(cleanModels, { query: searchQuery, tag: selectedTag }), sortField, sortOrder, now)
  );
  const isNight = $derived(isNightWindowNow(now));

  const overviewSnippets = $derived(buildOverviewSnippets(settings.cfg.port || 8787, settings.cfg.api_key));
  const claudeSnippet = $derived(buildClaudeSnippet(settings.cfg.port || 8787, settings.cfg.api_key));
  const codexSnippet = $derived(buildCodexSnippet(settings.cfg.port || 8787, settings.cfg.api_key));
  const patchedHermesYaml = $derived(
    hermesGuide ? patchHermesYamlApiKey(hermesGuide.yaml_snippet, settings.cfg.api_key) : ''
  );

  function scheduleBoundaryRefresh() {
    if (boundaryTimer !== null) clearTimeout(boundaryTimer);
    boundaryTimer = setTimeout(() => {
      now = new Date();
      scheduleBoundaryRefresh();
    }, getNextWindowBoundaryDelayMs(new Date()));
  }

  function handleWindowFocusOrVisible() {
    if (typeof document !== 'undefined' && document.hidden) return;
    now = new Date();
  }

  async function fetchModels(manual = false) {
    if (modelsSyncing) return;
    const seq = modelsSeq.next();
    modelsSyncing = true;
    modelsError = null;

    try {
      const list = await invokeTauri<ModelMetaItem[]>('models_fetch_all', {});
      if (!modelsSeq.isCurrent(seq)) return;
      models = Array.isArray(list) ? list : [];
      if (manual) {
        toast.push(`已同步 ${models.length} 个模型`, 'success');
      }
    } catch (err) {
      if (!modelsSeq.isCurrent(seq)) return;
      modelsError = String(err);
      if (manual) {
        toast.push(`同步失败: ${modelsError}`, 'error');
      }
    } finally {
      if (modelsSeq.isCurrent(seq)) {
        modelsSyncing = false;
      }
    }
  }

  async function loadAgentsData() {
    const seq = agentsSeq.next();
    agentsLoading = true;
    const port = settings.cfg.port || 8787;
    try {
      const [detRes, hermesRes] = await Promise.allSettled([
        invokeTauri<AgentStatus>('agent_detect', { port }),
        invokeTauri<HermesEndpointGuide>('hermes_endpoint_guide', { port }),
      ]);
      if (!agentsSeq.isCurrent(seq)) return;
      if (detRes.status === 'fulfilled') agentStatus = detRes.value;
      if (hermesRes.status === 'fulfilled') hermesGuide = hermesRes.value;
    } finally {
      if (agentsSeq.isCurrent(seq)) agentsLoading = false;
    }
  }

  function toggleSort(field: 'id' | 'credits') {
    if (sortField !== field) {
      sortField = field;
      sortOrder = field === 'credits' ? 'desc' : 'asc';
      return;
    }
    const first = field === 'credits' ? 'desc' : 'asc';
    const second = field === 'credits' ? 'asc' : 'desc';
    if (sortOrder === first) {
      sortOrder = second;
    } else {
      sortField = null;
      sortOrder = null;
    }
  }

  function toggleTagMenu() {
    if (!tagMenuOpen && tagBtnEl) {
      const rect = tagBtnEl.getBoundingClientRect();
      const left = Math.min(Math.max(8, rect.left), (typeof window !== 'undefined' ? window.innerWidth : 960) - 210);
      tagMenuStyle = `top: ${Math.round(rect.bottom + 6)}px; left: ${Math.round(left)}px;`;
    }
    tagMenuOpen = !tagMenuOpen;
  }

  function selectTag(tag: string) {
    selectedTag = tag;
    tagMenuOpen = false;
  }

  function handleTagItemKeydown(e: KeyboardEvent, tag: string) {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      selectTag(tag);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      tagMenuOpen = false;
      tagBtnEl?.focus();
    }
  }

  function handleTagDropdownKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && tagMenuOpen) {
      e.preventDefault();
      e.stopPropagation();
      tagMenuOpen = false;
      tagBtnEl?.focus();
    }
  }

  function handleWindowClick(e: MouseEvent) {
    if (!tagMenuOpen || !tagDropdownEl) return;
    if (e.target instanceof Node && !tagDropdownEl.contains(e.target)) {
      tagMenuOpen = false;
    }
  }

  async function copyText(text: string, label: string) {
    const ok = await copyToClipboard(text);
    if (ok) {
      toast.push(`已复制 ${label}`, 'info');
    } else {
      toast.push('复制失败，请手动选择文本复制', 'error');
    }
  }

  async function configureZCode() {
    if (zcodeBusy) return;
    zcodeBusy = true;
    try {
      const msg = await invokeTauri<string>('zcode_guide', { port: settings.cfg.port || 8787 });
      toast.push(msg || '已写入 ZCode CLI 配置', 'success');
      await loadAgentsData();
    } catch (err) {
      toast.push(`配置 ZCode 失败: ${String(err)}`, 'error');
    } finally {
      zcodeBusy = false;
    }
  }

  async function removeZCode() {
    const ok = await confirm.ask({
      title: '移除 ZCode 配置',
      message: '确定移除写入 ZCode CLI 的 WorkBuddy2API Provider 配置吗？',
      danger: true,
    });
    if (!ok || zcodeBusy) return;
    zcodeBusy = true;
    try {
      const msg = await invokeTauri<string>('zcode_remove', {});
      toast.push(msg || '已移除 ZCode 配置', 'info');
      await loadAgentsData();
    } catch (err) {
      toast.push(`移除 ZCode 配置失败: ${String(err)}`, 'error');
    } finally {
      zcodeBusy = false;
    }
  }

  $effect(() => {
    if (app.modelsSub === 'agents') {
      void loadAgentsData();
    }
  });

  onMount(() => {
    void fetchModels(false);
    scheduleBoundaryRefresh();
  });

  onDestroy(() => {
    modelsSeq.invalidate();
    agentsSeq.invalidate();
    if (boundaryTimer !== null) clearTimeout(boundaryTimer);
  });
</script>

<svelte:window onfocus={handleWindowFocusOrVisible} onclick={handleWindowClick} />
<svelte:document onvisibilitychange={handleWindowFocusOrVisible} />

<div class="workspace-stack">
  <div class="toolbar">
    <div class="segmented-tabs" role="tablist" aria-label="模型与接入子视图">
      <button
        type="button"
        role="tab"
        class="seg-tab"
        aria-selected={app.modelsSub === 'matrix'}
        onclick={() => app.setWorkspace('models', 'matrix')}
      >
        模型矩阵
      </button>
      <button
        type="button"
        role="tab"
        class="seg-tab"
        aria-selected={app.modelsSub === 'agents'}
        onclick={() => app.setWorkspace('models', 'agents')}
      >
        Agent 接入
      </button>
    </div>

    {#if app.modelsSub === 'matrix'}
      <span class="badge" class:badge-ok={isNight}>
        {isNight ? '🌙 当前处于夜间时段 (23:00–08:00 CST)' : '日间常规倍率时段'}
      </span>
    {/if}
  </div>

  {#if app.modelsSub === 'matrix'}
    <section class="card">
      <div class="card-header">
        <h2 class="card-title">可用模型矩阵与参数定制</h2>
        <button
          id="btn-refresh-models"
          type="button"
          class="btn btn-secondary btn-sm"
          disabled={modelsSyncing}
          onclick={() => void fetchModels(true)}
        >
          {modelsSyncing ? '同步中...' : '从云端同步模型列表'}
        </button>
      </div>

      <div class="toolbar">
        <div class="toolbar-group">
          <input
            type="search"
            class="input"
            placeholder="搜索模型 ID 或名称..."
            aria-label="搜索模型"
            bind:value={searchQuery}
          />

          <div id="tag-filter-dropdown" bind:this={tagDropdownEl} class="tag-dropdown">
            <button
              id="btn-tag-filter"
              bind:this={tagBtnEl}
              type="button"
              class="btn btn-secondary btn-sm"
              aria-expanded={tagMenuOpen}
              aria-haspopup="listbox"
              onclick={toggleTagMenu}
              onkeydown={handleTagDropdownKeydown}
            >
              标签筛选：{selectedTag === 'ALL' ? '全部' : selectedTag}
            </button>

            {#if tagMenuOpen}
              <div
                class="tag-menu"
                role="listbox"
                tabindex="-1"
                style={tagMenuStyle}
                aria-label="按标签筛选模型"
                onkeydown={handleTagDropdownKeydown}
              >
                <div
                  class="tag-menu-item"
                  class:active={selectedTag === 'ALL'}
                  role="button"
                  tabindex="0"
                  data-tag="ALL"
                  onclick={() => selectTag('ALL')}
                  onkeydown={(e) => handleTagItemKeydown(e, 'ALL')}
                >
                  <span>全部模型</span>
                  <span class="mono muted">{cleanModels.length}</span>
                </div>
                {#each tagCounts as item}
                  <div
                    class="tag-menu-item"
                    class:active={selectedTag === item.tag}
                    role="button"
                    tabindex="0"
                    data-tag={item.tag}
                    onclick={() => selectTag(item.tag)}
                    onkeydown={(e) => handleTagItemKeydown(e, item.tag)}
                  >
                    <span>{item.tag}</span>
                    <span class="mono muted">{item.count}</span>
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        </div>

        <span class="card-desc">共 {filteredModels.length} 个匹配模型</span>
      </div>

      {#if modelsError}
        <div class="badge badge-danger" style="white-space: normal;">{modelsError}</div>
      {/if}

      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th id="th-sort-model">
                <button type="button" class="sort-btn" onclick={() => toggleSort('id')}>
                  <span>模型 ID</span>
                  <span>{sortField === 'id' ? (sortOrder === 'asc' ? '▲' : '▼') : '↕'}</span>
                </button>
              </th>
              <th id="th-sort-credits">
                <button type="button" class="sort-btn" onclick={() => toggleSort('credits')}>
                  <span>计费倍率</span>
                  <span>{sortField === 'credits' ? (sortOrder === 'desc' ? '高→低 ▼' : '低→高 ▲') : '↕'}</span>
                </button>
              </th>
              <th>上下文窗口</th>
              <th>思考强度</th>
              <th id="th-filter-tags">来源与标签</th>
            </tr>
          </thead>
          <tbody>
            {#each filteredModels as m (m.id)}
              {@const regMult = describeRegionalMultipliers(m, now)}
              <tr>
                <td>
                  <button
                    type="button"
                    class="model-id-copy"
                    data-copy-model={m.id}
                    aria-label={`复制模型调用名 ${m.id}`}
                    onclick={() => void copyText(m.id, m.id)}
                  >
                    <span>{m.id}</span>
                    <span class="model-id-copy-icon" aria-hidden="true">📋</span>
                  </button>
                </td>
                <td>
                  {#if regMult.isSplit}
                    <div class="credits-region-stack">
                      {#each regMult.entries as entry (entry.region)}
                        <div class="credits-region-row" title={entry.display.title}>
                          <span
                            class="badge credits-region-tag"
                            class:badge-accent={entry.region === 'intl'}
                          >
                            {entry.label}
                          </span>
                          <span class="mono">{entry.display.primaryText}</span>
                          {#if entry.display.secondaryText}
                            <span class="card-desc">{entry.display.secondaryText}</span>
                          {/if}
                        </div>
                      {/each}
                    </div>
                  {:else}
                    {@const mult = regMult.entries[0].display}
                    <div title={mult.title}>
                      <span class="mono">{mult.primaryText}</span>
                      {#if mult.secondaryText}
                        <span class="card-desc" style="margin-left: 4px;">{mult.secondaryText}</span>
                      {/if}
                    </div>
                  {/if}
                </td>
                <td class="mono muted">
                  {m.max_input_tokens ? m.max_input_tokens.toLocaleString('en-US') : '—'}
                </td>
                <td>
                  {#if m.supports_reasoning}
                    <button
                      type="button"
                      class="btn btn-ghost btn-sm mono"
                      onclick={() => (editingModel = m)}
                    >
                      {m.custom_reasoning_effort === 'disable'
                        ? '已关闭思考'
                        : m.custom_reasoning_effort && m.custom_reasoning_effort !== 'default'
                          ? `强度: ${m.custom_reasoning_effort}`
                          : '默认 (跟随客户端)'}
                    </button>
                  {:else}
                    <span class="muted" style="font-size: 11px;">不支持思考</span>
                  {/if}
                </td>
                <td>
                  <div class="toolbar-group">
                    {#if m.availability === 'unavailable'}
                      <span class="badge badge-warn">需授权</span>
                    {/if}
                    {#each m.tags as tag}
                      {@const appBadge = resolveBadgeAppearance(tag, m, isNight)}
                      <span
                        class="badge"
                        class:badge-ok={(appBadge.variant === 'night_free' && appBadge.active) || appBadge.variant === 'dual'}
                        class:badge-accent={appBadge.variant === 'exclusive' || appBadge.variant === 'intl'}
                        style={appBadge.customHexColor
                          ? `color: ${appBadge.customHexColor}; border-color: ${appBadge.customHexColor}44;`
                          : undefined}
                        title={appBadge.title}
                      >
                        {appBadge.text}
                      </span>
                    {/each}
                  </div>
                </td>
              </tr>
            {/each}
            {#if filteredModels.length === 0}
              <tr>
                <td colspan="5" class="muted" style="text-align: center; padding: 20px;">
                  无匹配模型
                </td>
              </tr>
            {/if}
          </tbody>
        </table>
      </div>
    </section>

    <div class="bento-grid">
      <section class="card">
        <div class="card-header">
          <h3 class="card-title">Claude Code 快速接入</h3>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(overviewSnippets.claudeCode, 'Claude Code 启动命令')}
          >
            复制命令
          </button>
        </div>
        <pre class="code-block">{overviewSnippets.claudeCode}</pre>
      </section>

      <section class="card">
        <div class="card-header">
          <h3 class="card-title">Python OpenAI SDK 示例</h3>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(overviewSnippets.pythonOpenAi, 'Python SDK 示例')}
          >
            复制代码
          </button>
        </div>
        <pre class="code-block">{overviewSnippets.pythonOpenAi}</pre>
      </section>
    </div>
  {:else}
    <div class="agents-grid">
      <section class="card" aria-labelledby="agent-hermes-title">
        <div class="card-header">
          <h2 id="agent-hermes-title" class="card-title">Hermes Agent（只读手动引导）</h2>
          {#if agentStatus}
            <span class="badge" class:badge-ok={agentStatus.hermes_configured}>
              {agentStatus.hermes_configured ? '已配置指向本机' : agentStatus.hermes_installed ? '已安装未配置' : '未检测到'}
            </span>
          {/if}
        </div>
        <p class="card-desc">
          遵循安全边界，控制台不主动改写 ~/.hermes/config.yaml；请按下方 YAML 片段手动配置。
        </p>

        {#if agentStatus}
          <div class="metric-row">
            <span class="muted">配置文件</span>
            <span class="mono truncate">{agentStatus.hermes_config_path}</span>
          </div>
          <div class="metric-row">
            <span class="muted">检测到的当前底座 URL</span>
            <span id="hermes-proxy-url" class="mono truncate">{agentStatus.hermes_proxy_base_url || '—'}</span>
          </div>
        {/if}

        {#if hermesGuide}
          <div id="hermes-guide" class="stack-sm">
            <pre class="code-block">{patchedHermesYaml}</pre>
            <div class="toolbar-group">
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => void copyText(patchedHermesYaml, 'Hermes YAML 配置')}
              >
                复制 YAML 片段
              </button>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onclick={() => void copyText(hermesGuide?.config_path || '', 'Hermes 配置路径')}
              >
                复制路径
              </button>
            </div>
          </div>
        {:else if agentsLoading}
          <span class="card-desc">正在探测 Hermes Agent 状态...</span>
        {/if}
      </section>

      <section class="card" aria-labelledby="agent-zcode-title">
        <div class="card-header">
          <h2 id="agent-zcode-title" class="card-title">ZCode CLI</h2>
          {#if agentStatus}
            <span class="badge" class:badge-ok={agentStatus.zcode_provider_registered}>
              {agentStatus.zcode_provider_registered ? 'Provider 已注册' : agentStatus.zcode_installed ? '已安装待配置' : '未检测到'}
            </span>
          {/if}
        </div>
        <p class="card-desc">支持一键向 ZCode CLI 注册 WorkBuddy2API Provider，或安全移除已有注入。</p>

        <div class="toolbar-group">
          <button
            type="button"
            class="btn btn-primary btn-sm"
            disabled={zcodeBusy}
            onclick={() => void configureZCode()}
          >
            一键写入 ZCode 配置
          </button>
          <button
            type="button"
            class="btn btn-danger btn-sm"
            disabled={zcodeBusy}
            onclick={() => void removeZCode()}
          >
            移除 ZCode 配置
          </button>
        </div>
      </section>

      <section class="card" aria-labelledby="agent-claude-title">
        <div class="card-header">
          <h2 id="agent-claude-title" class="card-title">Claude Code CLI</h2>
          <span class="badge badge-accent">{claudeSnippet.endpoint}</span>
        </div>
        <pre class="code-block">{claudeSnippet.bashCmd}</pre>
        <div class="toolbar-group">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(claudeSnippet.bashCmd, 'Bash 启动命令')}
          >
            复制 Bash 命令
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(claudeSnippet.psCmd, 'PowerShell 启动命令')}
          >
            复制 PowerShell 命令
          </button>
        </div>
      </section>

      <section class="card" aria-labelledby="agent-codex-title">
        <div class="card-header">
          <h2 id="agent-codex-title" class="card-title">Codex CLI</h2>
          <span class="badge badge-accent">{codexSnippet.endpoint}</span>
        </div>
        <pre id="codex-guide" class="code-block">{codexSnippet.tomlSnippet}</pre>
        <div class="toolbar-group">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(codexSnippet.tomlSnippet, '~/.codex/config.toml')}
          >
            复制 config.toml
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(codexSnippet.psCmd, 'Codex PowerShell 命令')}
          >
            复制运行命令
          </button>
        </div>
      </section>
    </div>
  {/if}
</div>

<ModelEditModal
  model={editingModel}
  onClose={() => (editingModel = null)}
  onSaved={() => void fetchModels(false)}
/>
