<script lang="ts">
  import { onDestroy, tick, untrack } from 'svelte';
  import { copyToClipboard, invokeTauri } from '../lib/api/tauri';
  import type {
    SnapshotItem,
    SnapshotReplayResponse,
    SnapshotsListResponse,
    UsageBucket,
    UsageEventsResponse,
    UsageStatsSummary,
  } from '../lib/api/types';
  import { createSeq } from '../lib/domain/guards';
  import {
    clipHourlyByRange,
    fmtEventDuration,
    fmtEventTime,
    fmtUsageHour,
    fmtUsageTokens,
    rangeToSinceMs,
    summarizeClipped,
    USAGE_RANGE_LABEL,
    type UsageRange,
  } from '../lib/domain/usage';
  import { app, type ObservabilitySub } from '../lib/stores/app.svelte.ts';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  const RANGES: UsageRange[] = ['4h', '24h', 'today', '7d', '30d', 'all'];

  // Usage state
  let range = $state<UsageRange>('24h');
  let cachedSummary = $state<UsageStatsSummary | null>(null);
  let eventsRes = $state<UsageEventsResponse | null>(null);
  let filterModel = $state('');
  let filterStatus = $state<'all' | 'ok' | 'failed'>('all');
  let page = $state(1);
  let usageLoading = $state(false);
  let eventsLoading = $state(false);
  let usageInFlight = false;
  let modelDebounceTimer: ReturnType<typeof setTimeout> | null = null;
  let usagePollTimer: ReturnType<typeof setInterval> | null = null;

  const usageSeq = createSeq();
  const eventsSeq = createSeq();

  // Logs state
  let logContent = $state('');
  let autoScroll = $state(true);
  let logsInFlight = false;
  let logPreEl = $state<HTMLPreElement | null>(null);
  let logsPollTimer: ReturnType<typeof setInterval> | null = null;
  const logsSeq = createSeq();

  // Debug snapshots state
  let snapshots = $state<SnapshotItem[]>([]);
  let snapshotsTotal = $state(0);
  let snapshotsLoading = $state(false);
  let snapshotsError = $state<string | null>(null);
  let selectedSnapId = $state<string | null>(null);
  let replayRunning = $state(false);
  let replayResult = $state<SnapshotReplayResponse | null>(null);
  let replayResultSnapId = $state<string | null>(null);
  const snapshotsSeq = createSeq();
  const replaySeq = createSeq();

  function selectSnapshot(id: string) {
    if (selectedSnapId === id) return;
    selectedSnapId = id;
    replaySeq.invalidate();
    replayRunning = false;
    replayResult = null;
    replayResultSnapId = null;
  }

  const clippedBuckets = $derived<UsageBucket[]>(
    cachedSummary ? clipHourlyByRange(cachedSummary.hourly ?? [], range).slice(-48) : []
  );

  const summaryKpi = $derived.by(() => {
    if (!cachedSummary) {
      return { requests: 0, ok: 0, failed: 0, tokens: 0, avgLatency: 0, tps: 0 };
    }
    const clipped = summarizeClipped(clippedBuckets);
    const totalReq = range === 'all' ? cachedSummary.overall.requests : clipped.requests;
    const totalOk = range === 'all' ? cachedSummary.overall.ok : clipped.ok;
    const totalFailed = range === 'all' ? cachedSummary.overall.failed : clipped.failed;
    const totalTokens =
      range === 'all'
        ? (cachedSummary.overall.input_tokens || 0) + (cachedSummary.overall.output_tokens || 0)
        : clipped.input_tokens + clipped.output_tokens;
    return {
      requests: totalReq,
      ok: totalOk,
      failed: totalFailed,
      tokens: totalTokens,
      avgLatency: cachedSummary.overall.avg_latency_ms || 0,
      tps: cachedSummary.overall.tps || 0,
    };
  });

  const successRateLabel = $derived(
    summaryKpi.requests > 0 ? `${Math.round((summaryKpi.ok / summaryKpi.requests) * 100)}%` : '—'
  );

  const maxBucketReq = $derived(
    clippedBuckets.reduce((m, b) => Math.max(m, Number(b.requests) || 0), 1)
  );

  const selectedSnap = $derived(
    snapshots.find((s) => s.id === selectedSnapId) ?? snapshots[0] ?? null
  );

  async function refreshUsageSummary() {
    const seq = usageSeq.next();
    usageLoading = true;
    try {
      const res = await invokeTauri<UsageStatsSummary>('usage_summary', {});
      if (!usageSeq.isCurrent(seq)) return;
      cachedSummary = res ?? null;
    } catch (err) {
      if (usageSeq.isCurrent(seq)) {
        toast.push(`加载用量汇总失败: ${String(err)}`, 'error');
      }
    } finally {
      if (usageSeq.isCurrent(seq)) usageLoading = false;
    }
  }

  async function fetchUsageEvents(targetPage = page) {
    const seq = eventsSeq.next();
    eventsLoading = true;
    page = targetPage;

    try {
      const res = await invokeTauri<UsageEventsResponse>('usage_events', {
        model: filterModel.trim() || null,
        status: filterStatus === 'all' ? null : filterStatus,
        sinceMs: rangeToSinceMs(range),
        page: targetPage,
        pageSize: 50,
      });
      if (!eventsSeq.isCurrent(seq)) return;
      eventsRes = res ?? null;
    } catch (err) {
      if (eventsSeq.isCurrent(seq)) {
        toast.push(`加载请求明细失败: ${String(err)}`, 'error');
      }
    } finally {
      if (eventsSeq.isCurrent(seq)) eventsLoading = false;
    }
  }

  function selectRange(nextRange: UsageRange) {
    range = nextRange;
    void refreshUsageSummary();
    void fetchUsageEvents(1);
  }

  function handleModelFilterInput() {
    if (modelDebounceTimer !== null) clearTimeout(modelDebounceTimer);
    modelDebounceTimer = setTimeout(() => {
      void fetchUsageEvents(1);
    }, 350);
  }

  function resetEventFilters() {
    filterModel = '';
    filterStatus = 'all';
    void fetchUsageEvents(1);
  }

  function handleLogScroll() {
    if (!logPreEl) return;
    const nearBottom = logPreEl.scrollHeight - logPreEl.scrollTop - logPreEl.clientHeight < 8;
    autoScroll = nearBottom;
  }

  async function fetchLogs() {
    if (logsInFlight) return;
    const seq = logsSeq.next();
    logsInFlight = true;
    try {
      const shouldFollow =
        autoScroll &&
        (!logPreEl ||
          logPreEl.scrollHeight <= logPreEl.clientHeight ||
          logPreEl.scrollHeight - logPreEl.scrollTop - logPreEl.clientHeight < 8);
      const raw = await invokeTauri<string>('proxy_get_logs', {});
      if (!logsSeq.isCurrent(seq)) return;
      logContent = raw || '(暂无日志)';
      await tick();
      if (!logsSeq.isCurrent(seq)) return;
      if (shouldFollow && logPreEl) {
        logPreEl.scrollTop = logPreEl.scrollHeight;
      }
    } catch (err) {
      if (logsSeq.isCurrent(seq)) {
        toast.push(`读取日志失败: ${String(err)}`, 'error');
      }
    } finally {
      if (logsSeq.isCurrent(seq)) {
        logsInFlight = false;
      }
    }
  }

  async function clearLogs() {
    const ok = await confirm.ask({
      title: '清空运行日志',
      message: '确定要清空所有运行日志吗？此操作不可撤销。',
      confirmText: '清空日志',
      danger: true,
    });
    if (!ok) return;

    try {
      await invokeTauri('proxy_clear_logs', {});
      logsSeq.invalidate();
      logsInFlight = false;
      logContent = '';
      toast.push('日志已清空', 'info');
    } catch (err) {
      toast.push(`清空日志失败: ${String(err)}`, 'error');
    }
  }

  async function openLogsDir() {
    try {
      await invokeTauri('open_logs_dir', {});
      toast.push('已打开日志目录', 'success');
    } catch (err) {
      toast.push(`打开日志目录失败: ${String(err)}`, 'error');
    }
  }

  async function loadSnapshots(manual = false) {
    const seq = snapshotsSeq.next();
    snapshotsLoading = true;
    snapshotsError = null;
    try {
      const res = await invokeTauri<SnapshotsListResponse>('snapshots_list', { limit: 100 });
      if (!snapshotsSeq.isCurrent(seq)) return;
      const prevSelectedId = selectedSnapId;
      snapshots = Array.isArray(res?.snapshots) ? res.snapshots : [];
      snapshotsTotal = typeof res?.total === 'number' ? res.total : snapshots.length;
      if (snapshots.length === 0) {
        if (prevSelectedId !== null) {
          selectedSnapId = null;
          replaySeq.invalidate();
          replayRunning = false;
          replayResult = null;
          replayResultSnapId = null;
        }
      } else if (!snapshots.some((s) => s.id === selectedSnapId)) {
        const nextId = snapshots[0].id;
        selectedSnapId = nextId;
        if (prevSelectedId !== nextId) {
          replaySeq.invalidate();
          replayRunning = false;
          replayResult = null;
          replayResultSnapId = null;
        }
      }
      if (manual) {
        toast.push('快照列表已刷新', 'success');
      }
    } catch (err) {
      if (!snapshotsSeq.isCurrent(seq)) return;
      snapshotsError = String(err);
      if (manual) {
        toast.push(`加载快照失败: ${snapshotsError}`, 'error');
      }
    } finally {
      if (snapshotsSeq.isCurrent(seq)) snapshotsLoading = false;
    }
  }

  async function clearSnapshots() {
    const ok = await confirm.ask({
      title: '清空请求快照',
      message: '确定删除全部本地记录的请求快照吗？',
      danger: true,
    });
    if (!ok) return;
    try {
      await invokeTauri('snapshots_clear', {});
      snapshotsSeq.invalidate();
      replaySeq.invalidate();
      snapshotsLoading = false;
      replayRunning = false;
      snapshots = [];
      snapshotsTotal = 0;
      selectedSnapId = null;
      replayResult = null;
      replayResultSnapId = null;
      toast.push('已清空请求快照', 'info');
    } catch (err) {
      toast.push(`清空快照失败: ${String(err)}`, 'error');
    }
  }

  async function replaySelectedSnapshot() {
    const targetSnap = selectedSnap;
    if (!targetSnap || replayRunning) return;
    const ok = await confirm.ask({
      title: '重放请求快照',
      message: `将向本机 :${app.effectivePort} ${targetSnap.endpoint} 重放该请求（可能产生实际额度消耗）。继续吗？`,
    });
    if (!ok || selectedSnap?.id !== targetSnap.id) return;

    const seq = replaySeq.next();
    replayRunning = true;
    replayResult = null;
    replayResultSnapId = null;
    try {
      const res = await invokeTauri<SnapshotReplayResponse>('snapshot_replay', {
        id: targetSnap.id,
        port: app.effectivePort,
        apiKey: settings.cfg.api_key.trim() || null,
      });
      if (!replaySeq.isCurrent(seq) || selectedSnap?.id !== targetSnap.id) return;
      replayResult = res;
      replayResultSnapId = targetSnap.id;
      toast.push(`重放完成：HTTP ${res.status} (${res.latency_ms}ms)`, 'success');
    } catch (err) {
      if (replaySeq.isCurrent(seq) && selectedSnap?.id === targetSnap.id) {
        toast.push(`重放失败: ${String(err)}`, 'error');
      }
    } finally {
      if (replaySeq.isCurrent(seq)) {
        replayRunning = false;
      }
    }
  }

  async function copyReplayCurl() {
    if (!selectedSnap) return;
    const port = app.effectivePort;
    const bodyStr = JSON.stringify(selectedSnap.req ?? {});
    const curl = [
      `curl -X POST "http://127.0.0.1:${port}${selectedSnap.endpoint}" \\`,
      `  -H "Content-Type: application/json" \\`,
      `  -H "Authorization: Bearer YOUR_KEY" \\`,
      `  -d '${bodyStr.replace(/'/g, "'\\''")}'`,
    ].join('\n');
    const ok = await copyToClipboard(curl);
    if (ok) toast.push('已复制脱敏 cURL 命令', 'info');
  }

  function clearTimers() {
    if (usagePollTimer !== null) {
      clearInterval(usagePollTimer);
      usagePollTimer = null;
    }
    if (logsPollTimer !== null) {
      clearInterval(logsPollTimer);
      logsPollTimer = null;
    }
  }

  function syncActiveSubView(sub: ObservabilitySub) {
    clearTimers();
    if (sub === 'usage') {
      void refreshUsageSummary();
      void fetchUsageEvents(1);
      usagePollTimer = setInterval(() => {
        if (typeof document !== 'undefined' && document.hidden) return;
        if (usageInFlight || usageLoading || eventsLoading) return;
        usageInFlight = true;
        void Promise.allSettled([
          refreshUsageSummary(),
          fetchUsageEvents(page),
        ]).finally(() => {
          usageInFlight = false;
        });
      }, 30_000);
    } else if (sub === 'logs') {
      void fetchLogs();
      logsPollTimer = setInterval(() => {
        if (typeof document !== 'undefined' && document.hidden) return;
        if (logsInFlight) return;
        void fetchLogs();
      }, 2000);
    } else if (sub === 'debug') {
      void loadSnapshots(false);
    }
  }

  $effect(() => {
    const sub = app.observabilitySub;
    untrack(() => syncActiveSubView(sub));
    return () => {
      clearTimers();
    };
  });

  onDestroy(() => {
    clearTimers();
    if (modelDebounceTimer !== null) clearTimeout(modelDebounceTimer);
    usageSeq.invalidate();
    eventsSeq.invalidate();
    logsSeq.invalidate();
    snapshotsSeq.invalidate();
    replaySeq.invalidate();
  });
</script>

<div class="workspace-stack">
  <div class="toolbar">
    <div class="segmented-tabs" role="tablist" aria-label="观测子视图">
      <button
        type="button"
        role="tab"
        class="seg-tab"
        aria-selected={app.observabilitySub === 'usage'}
        onclick={() => app.setWorkspace('observability', 'usage')}
      >
        用量分析
      </button>
      <button
        type="button"
        role="tab"
        class="seg-tab"
        aria-selected={app.observabilitySub === 'logs'}
        onclick={() => app.setWorkspace('observability', 'logs')}
      >
        实时日志
      </button>
      <button
        type="button"
        role="tab"
        class="seg-tab"
        aria-selected={app.observabilitySub === 'debug'}
        onclick={() => app.setWorkspace('observability', 'debug')}
      >
        快照调试
      </button>
    </div>
  </div>

  {#if app.observabilitySub === 'usage'}
    <div class="toolbar">
      <div id="select-usage-range" class="range-pills" role="group" aria-label="统计时间范围">
        {#each RANGES as r}
          <button
            type="button"
            class="range-pill"
            class:active={range === r}
            onclick={() => selectRange(r)}
          >
            {USAGE_RANGE_LABEL[r]}
          </button>
        {/each}
      </div>
      <button
        id="btn-refresh-usage"
        type="button"
        class="btn btn-secondary btn-sm"
        disabled={usageLoading}
        onclick={() => {
          void refreshUsageSummary();
          void fetchUsageEvents(1);
        }}
      >
        {usageLoading ? '刷新中...' : '刷新统计'}
      </button>
    </div>

    <div class="kpi-grid">
      <div class="kpi-card">
        <span class="kpi-label">总请求数</span>
        <span class="kpi-value">{summaryKpi.requests}</span>
        <span class="kpi-sub">成功 {summaryKpi.ok} · 失败 {summaryKpi.failed}</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">成功率</span>
        <span class="kpi-value">{successRateLabel}</span>
        <span class="kpi-sub">{USAGE_RANGE_LABEL[range]}</span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">累计 Tokens</span>
        <span class="kpi-value">{fmtUsageTokens(summaryKpi.tokens)}</span>
        <span class="kpi-sub">
          输入 + 输出{#if (cachedSummary?.overall.input_missing ?? 0) + (cachedSummary?.overall.output_missing ?? 0) > 0} · 缺失 {cachedSummary?.overall.input_missing ?? 0}/{cachedSummary?.overall.output_missing ?? 0}{/if}
        </span>
      </div>
      <div class="kpi-card">
        <span class="kpi-label">平均延迟 & TPS{range !== 'all' ? '（全量）' : ''}</span>
        <span class="kpi-value">{Math.round(summaryKpi.avgLatency)}ms</span>
        <span class="kpi-sub">
          {#if cachedSummary?.overall.p50_latency_ms != null && cachedSummary?.overall.p95_latency_ms != null}
            P50 {cachedSummary.overall.p50_latency_ms} / P95 {cachedSummary.overall.p95_latency_ms}ms ·
          {/if}
          {summaryKpi.tps ? `${summaryKpi.tps.toFixed(1)} tok/s` : 'TPS —'}{range !== 'all' ? ' · 全量均值' : ''}
        </span>
      </div>
    </div>

    <section class="card" aria-labelledby="usage-chart-title">
      <div class="card-header">
        <h2 id="usage-chart-title" class="card-title">请求时序分布</h2>
        <span class="card-desc">最多展示最近 48 个小时桶</span>
      </div>
      <div class="chart-box">
        <svg class="usage-svg" viewBox="0 0 720 140" preserveAspectRatio="none">
          {#if clippedBuckets.length === 0}
            <text x="50%" y="50%" text-anchor="middle" fill="var(--text-muted)" font-size="13">
              暂无数据
            </text>
          {:else}
            {@const step = 700 / Math.max(clippedBuckets.length, 1)}
            {#each clippedBuckets as bucket, idx}
              {@const h = Math.max(2, Math.round(((bucket.requests || 0) / maxBucketReq) * 100))}
              <rect
                x={10 + idx * step}
                y={114 - h}
                width={Math.max(4, step - 3)}
                height={h}
                rx="2"
                fill="var(--accent)"
              >
                <title>{`${fmtUsageHour(bucket.ts)}: ${bucket.requests} 请求`}</title>
              </rect>
            {/each}
            <text x="10" y="132" fill="var(--text-muted)" font-size="10">
              {fmtUsageHour(clippedBuckets[0].ts)}
            </text>
            <text x="710" y="132" text-anchor="end" fill="var(--text-muted)" font-size="10">
              {fmtUsageHour(clippedBuckets[clippedBuckets.length - 1].ts)}
            </text>
          {/if}
        </svg>
      </div>
      {#if clippedBuckets.length > 0}
        <div style="display: grid; grid-template-columns: repeat({clippedBuckets.length}, minmax(0, 1fr)); gap: 2px; margin-top: 8px;" aria-label="48 小时请求强度热力条">
          {#each clippedBuckets as bucket}
            {@const ratio = Math.min(1, (bucket.requests || 0) / maxBucketReq)}
            <div
              title={`${fmtUsageHour(bucket.ts)}: ${bucket.requests} 请求（成功 ${bucket.ok} / 失败 ${bucket.failed}）`}
              style={`height: 8px; border-radius: 2px; background: var(--accent); opacity: ${bucket.requests > 0 ? (0.22 + ratio * 0.78).toFixed(2) : '0.08'};`}
            ></div>
          {/each}
        </div>
      {/if}
    </section>

    <section class="card" aria-labelledby="usage-events-title">
      <div class="card-header">
        <h2 id="usage-events-title" class="card-title">请求明细流水</h2>
        <div class="toolbar-group">
          <input
            id="input-usage-model"
            type="search"
            class="input"
            placeholder="按模型过滤..."
            aria-label="按模型过滤请求明细"
            bind:value={filterModel}
            oninput={handleModelFilterInput}
          />
          <select
            id="select-usage-status"
            class="select"
            aria-label="筛选请求状态"
            bind:value={filterStatus}
            onchange={() => void fetchUsageEvents(1)}
          >
            <option value="all">全部状态</option>
            <option value="ok">成功</option>
            <option value="failed">失败</option>
          </select>
          <button type="button" class="btn btn-ghost btn-sm" onclick={resetEventFilters}>
            重置
          </button>
        </div>
      </div>

      <div class="table-wrap">
        <table id="usage-events-table" class="data-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>模型（请求/实际）</th>
              <th>状态</th>
              <th>Tokens</th>
              <th>耗时 / TTFT</th>
            </tr>
          </thead>
          <tbody>
            {#each eventsRes?.items ?? [] as ev}
              <tr>
                <td class="mono muted">{fmtEventTime(ev.ts)}</td>
                <td class="mono">
                  {ev.requested_model || ev.model}
                  {#if ev.actual_model && ev.actual_model !== (ev.requested_model || ev.model)}
                    <span class="badge badge-warn">→ {ev.actual_model}</span>
                  {/if}
                  {#if ev.retry_count && ev.retry_count > 0}
                    <span class="badge">重试 {ev.retry_count}</span>
                  {/if}
                  {#if ev.fallback_reason}
                    <span class="muted"> · {ev.fallback_reason}</span>
                  {/if}
                </td>
                <td>
                  <span class="badge" class:badge-ok={ev.ok} class:badge-danger={!ev.ok}>
                    {ev.ok ? '成功' : '失败'}
                  </span>
                </td>
                <td class="mono">
                  {(ev.input_tokens ?? 0) + (ev.output_tokens ?? 0)}
                </td>
                <td class="mono">
                  {fmtEventDuration(ev.latency_ms)}
                  {#if ev.ttft_ms != null}
                    <span class="muted"> · TTFT {ev.ttft_ms}ms</span>
                  {/if}
                </td>
              </tr>
            {/each}
            {#if !eventsRes?.items || eventsRes.items.length === 0}
              <tr>
                <td colspan="5" class="muted" style="text-align: center; padding: 16px;">
                  {eventsLoading ? '加载中...' : '暂无符合条件的请求明细'}
                </td>
              </tr>
            {/if}
          </tbody>
        </table>
      </div>

      {#if eventsRes && eventsRes.total_pages > 1}
        <div class="toolbar">
          <span id="usage-page-info" class="card-desc">第 {eventsRes.page} / {eventsRes.total_pages} 页（共 {eventsRes.total} 条）</span>
          <div class="toolbar-group">
            <button
              id="usage-page-prev"
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={page <= 1}
              onclick={() => void fetchUsageEvents(page - 1)}
            >
              上一页
            </button>
            <button
              id="usage-page-next"
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={page >= eventsRes.total_pages}
              onclick={() => void fetchUsageEvents(page + 1)}
            >
              下一页
            </button>
          </div>
        </div>
      {/if}
    </section>
  {:else if app.observabilitySub === 'logs'}
    <div class="log-console">
      <div class="log-console-header">
        <div class="toolbar-group">
          <strong style="font-size: 12.5px; color: #f8fafc;">实时运行日志</strong>
          <span class="log-console-hint">每 2 秒自动同步最新尾部输出</span>
        </div>
        <div class="toolbar-group">
          <button
            id="btn-toggle-autoscroll"
            type="button"
            class="btn btn-secondary btn-sm"
            aria-pressed={autoScroll}
            onclick={() => (autoScroll = !autoScroll)}
          >
            {autoScroll ? '自动滚动：开' : '自动滚动：关'}
          </button>
          <button type="button" class="btn btn-secondary btn-sm" onclick={() => void fetchLogs()}>
            刷新
          </button>
          <button type="button" class="btn btn-secondary btn-sm" onclick={() => void openLogsDir()}>
            打开日志目录
          </button>
          <button type="button" class="btn btn-danger btn-sm" onclick={() => void clearLogs()}>
            清空日志
          </button>
        </div>
      </div>

      <pre id="log-output" class="log-output" bind:this={logPreEl} onscroll={handleLogScroll}>{logContent}</pre>
    </div>
  {:else}
    <div class="toolbar">
      <span class="card-desc">最近捕获 {snapshots.length} 条快照（累计 {snapshotsTotal} 条）</span>
      <div class="toolbar-group">
        <button
          id="btn-refresh-debug"
          type="button"
          class="btn btn-secondary btn-sm"
          disabled={snapshotsLoading}
          onclick={() => void loadSnapshots(true)}
        >
          {snapshotsLoading ? '加载中...' : '刷新快照'}
        </button>
        <button type="button" class="btn btn-danger btn-sm" onclick={() => void clearSnapshots()}>
          清空快照
        </button>
      </div>
    </div>

    {#if snapshotsError}
      <div class="badge badge-danger" style="white-space: normal;">{snapshotsError}</div>
    {/if}

    <div class="master-detail">
      <div class="snapshot-list" role="listbox" aria-label="请求快照列表">
        {#each snapshots as snap (snap.id)}
          <button
            type="button"
            class="snapshot-item"
            class:active={selectedSnap?.id === snap.id}
            onclick={() => selectSnapshot(snap.id)}
          >
            <div style="display: flex; align-items: center; justify-content: space-between; width: 100%;">
              <span class="mono" style="font-size: 11.5px;">{snap.endpoint}</span>
              <span class="badge" class:badge-ok={snap.ok !== false} class:badge-danger={snap.ok === false}>
                {snap.ok === false ? 'ERR' : 'OK'}
              </span>
            </div>
            <div class="card-desc mono">
              {snap.model || '—'} · {fmtEventTime(snap.ts)}
            </div>
          </button>
        {/each}
        {#if snapshots.length === 0}
          <div class="muted" style="padding: 20px; text-align: center;">暂无请求快照</div>
        {/if}
      </div>

      <div class="snapshot-detail">
        {#if selectedSnap}
          <div class="toolbar">
            <div class="toolbar-group">
              <strong class="mono">{selectedSnap.endpoint}</strong>
              <span class="badge mono">{selectedSnap.model || '—'}</span>
              {#if selectedSnap.latency_ms != null}
                <span class="badge mono">{selectedSnap.latency_ms}ms</span>
              {/if}
            </div>
            <div class="toolbar-group">
              <button
                type="button"
                class="btn btn-primary btn-sm"
                disabled={replayRunning}
                onclick={() => void replaySelectedSnapshot()}
              >
                {replayRunning ? '重放中...' : '基于快照重放'}
              </button>
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => void copyReplayCurl()}
              >
                复制 curl
              </button>
            </div>
          </div>

          {#if replayResult && replayResultSnapId === selectedSnap?.id}
            <div class="badge badge-accent mono">
              重放结果：HTTP {replayResult.status} · {replayResult.latency_ms}ms
              {replayResult.excerpt ? ` · ${replayResult.excerpt}` : ''}
            </div>
          {/if}

          <div>
            <div class="card-desc" style="margin-bottom: 4px;">请求载荷（已脱敏）</div>
            <pre class="code-block" style="max-height: 170px; overflow-y: auto;">{JSON.stringify(selectedSnap.req ?? {}, null, 2)}</pre>
          </div>
          <div>
            <div class="card-desc" style="margin-bottom: 4px;">响应内容</div>
            <pre class="code-block" style="max-height: 170px; overflow-y: auto;">{JSON.stringify(selectedSnap.resp ?? { error: selectedSnap.error ?? null }, null, 2)}</pre>
          </div>
        {:else}
          <span class="muted">请从左侧选择一个请求快照以查看详情或重放。</span>
        {/if}
      </div>
    </div>
  {/if}
</div>
