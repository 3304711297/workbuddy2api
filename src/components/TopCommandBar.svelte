<script lang="ts">
  import { app, type Workspace } from '../lib/stores/app.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';

  const WORKSPACE_TITLES: Record<Workspace, string> = {
    overview: '总览',
    accounts: '账号与配额',
    models: '模型与接入',
    observability: '观测与调试',
    settings: '系统设置',
  };
</script>

<header class="top-command-bar">
  <div class="cmd-left">
    <h1 class="cmd-title">{WORKSPACE_TITLES[app.workspace]}</h1>
    <span class="status-pill" class:online={app.running}>
      <span class="status-dot" aria-hidden="true"></span>
      <span>{app.running ? '运行中' : '已停止'}</span>
      <span class="mono">:{app.effectivePort}</span>
      {#if app.portPendingRestart}
        <span class="mono" title="已保存新端口配置，需重启内核后生效">→:{settings.cfg.port} 待重启</span>
      {/if}
    </span>
    <div class="cmd-meta">
      <span class="badge">{app.runtimeModeLabel}</span>
      {#if app.activeAccountName}
        <span class="badge truncate" title={`活跃账号：${app.activeAccountName}`}>
          {app.activeAccountName}
        </span>
      {/if}
      <span class="badge">{settings.cfg.desensitize ? '脱敏已开' : '脱敏已关'}</span>
      {#if app.lastHealthTime}
        <span class="mono">探测 {app.lastHealthTime}</span>
      {/if}
    </div>
  </div>

  <div class="lifecycle-group">
    <button
      id="btn-start"
      type="button"
      class="btn btn-primary btn-sm"
      disabled={!app.canStart}
      onclick={() => void app.startProxy()}
    >
      启动服务
    </button>
    <button
      id="btn-restart"
      type="button"
      class="btn btn-secondary btn-sm"
      disabled={!app.canRestart}
      onclick={() => void app.restartProxy()}
    >
      重启
    </button>
    <button
      id="btn-stop"
      type="button"
      class="btn btn-danger btn-sm"
      disabled={!app.canStop}
      onclick={() => void app.stopProxy()}
    >
      停止
    </button>
  </div>
</header>
