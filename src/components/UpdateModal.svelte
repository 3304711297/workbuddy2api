<script lang="ts">
  import { openExternal } from '../lib/api/tauri';
  import { UPDATE_PHASES } from '../lib/domain/update';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';
  import { updateStore } from '../lib/stores/update.svelte.ts';

  const PHASE_LABELS: Record<string, string> = {
    preparing: '准备环境',
    fetching: '拉取提交',
    merging: '合并分支',
    deps: '同步依赖',
    frontend: '构建前端',
    building: '编译内核',
    verifying: '校验产物',
    restarting: '重启应用',
  };

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && updateStore.modalOpen && updateStore.canCloseModal && !confirm.state.open) {
      e.preventDefault();
      updateStore.closeModal();
    }
  }

  function handleBackdropClick(e: MouseEvent) {
    if (e.target === e.currentTarget && updateStore.canCloseModal) {
      updateStore.closeModal();
    }
  }

  async function openReleasePage(url: string) {
    await openExternal(url, {
      onBlocked: (msg) => toast.push(msg, 'warning'),
    });
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if updateStore.modalOpen}
  <div class="modal-backdrop" role="presentation" onclick={handleBackdropClick}>
    <div class="modal-panel" role="dialog" aria-modal="true" aria-labelledby="update-modal-title">
      <div class="card-header">
        <h2 id="update-modal-title" class="card-title">
          {#if updateStore.view === 'available'}
            发现新版本
          {:else if updateStore.view === 'applying'}
            {updateStore.applyingState.title}
          {:else}
            {updateStore.statusState.title}
          {/if}
        </h2>
        {#if updateStore.canCloseModal}
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            aria-label="关闭更新弹窗"
            onclick={() => updateStore.closeModal()}
          >
            ✕
          </button>
        {/if}
      </div>

      {#if updateStore.view === 'status'}
        <p class="text-secondary">{updateStore.statusState.detail}</p>
        <div class="toolbar-group" style="justify-content: flex-end;">
          {#if updateStore.statusState.releaseUrl}
            <button
              type="button"
              class="btn btn-primary"
              onclick={() => {
                const url = updateStore.statusState.releaseUrl;
                if (url) void openReleasePage(url);
              }}
            >
              前往 Releases 下载
            </button>
          {/if}
          <button
            type="button"
            class="btn btn-secondary"
            onclick={() => void updateStore.check({ silent: false, force: true })}
          >
            重新检查
          </button>
          <button
            type="button"
            class="btn btn-ghost"
            onclick={() => updateStore.closeModal()}
          >
            关闭
          </button>
        </div>
      {:else if updateStore.view === 'available' && updateStore.info}
        <div class="metric-row">
          <span class="muted">当前分支与版本</span>
          <span class="mono">
            {updateStore.info.branch} · {updateStore.info.current_sha?.slice(0, 7)}
            {#if updateStore.info.target_sha}
              → {updateStore.info.target_sha.slice(0, 7)}
            {/if}
          </span>
        </div>

        {#if updateStore.info.dirty}
          <span class="badge badge-warn">
            检测到本地工作区存在未提交改动，更新脚本将自动尝试暂存与恢复
          </span>
        {/if}

        <div style="display: flex; flex-direction: column; gap: 8px; max-height: 240px; overflow-y: auto;">
          {#each updateStore.changelogGroups as group}
            <div class="card" style="padding: 10px 12px; gap: 6px;">
              <div class="card-title" style="font-size: 12px;">{group.label}</div>
              <ul style="padding-left: 16px; margin: 0; font-size: 12px; color: var(--text-secondary);">
                {#each group.items as item}
                  <li>{item}</li>
                {/each}
              </ul>
            </div>
          {/each}
          {#if updateStore.remainingChangelogCount > 0}
            <span class="card-desc">
              另有 {updateStore.remainingChangelogCount} 条细节提交未全部列出
            </span>
          {/if}
        </div>

        <div class="toolbar-group" style="justify-content: flex-end;">
          <button
            type="button"
            class="btn btn-secondary"
            onclick={() => updateStore.closeModal()}
          >
            稍后再说
          </button>
          <button
            type="button"
            class="btn btn-primary"
            onclick={() => void updateStore.startApply()}
          >
            立即更新
          </button>
        </div>
      {:else}
        <p class="text-secondary">{updateStore.applyingState.message}</p>

        <div style="display: flex; flex-wrap: wrap; gap: 6px;">
          {#each UPDATE_PHASES as phase}
            <span
              class="badge"
              class:badge-accent={updateStore.applyingState.phase === phase && !updateStore.applyingState.finished}
              class:badge-ok={updateStore.applyingState.finished && updateStore.applyingState.success}
            >
              {PHASE_LABELS[phase] ?? phase}
            </span>
          {/each}
        </div>

        {#if updateStore.applyingState.hint}
          <div class="badge badge-warn" style="white-space: normal;">
            {updateStore.applyingState.hint}
          </div>
        {/if}

        {#if updateStore.applyingState.log}
          <pre class="code-block" style="max-height: 150px; overflow-y: auto;">{updateStore.applyingState.log}</pre>
        {/if}

        <div class="toolbar-group" style="justify-content: flex-end;">
          {#if updateStore.canCloseModal}
            <button
              type="button"
              class="btn btn-primary"
              onclick={() => updateStore.closeModal()}
            >
              关闭
            </button>
          {:else}
            <span class="card-desc">更新进行期间请勿关闭窗口...</span>
          {/if}
        </div>
      {/if}
    </div>
  </div>
{/if}
