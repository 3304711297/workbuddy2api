<script lang="ts">
  import { errorOverlay } from '../lib/stores/error.svelte.ts';
</script>

{#if errorOverlay.current}
  <div class="error-overlay" role="alertdialog" aria-modal="true" aria-labelledby="err-overlay-title">
    <div class="modal-panel" style="width: min(640px, calc(100vw - 32px));">
      <div class="card-header">
        <h2 id="err-overlay-title" class="card-title text-danger">前端发生未捕获异常</h2>
        <span class="badge badge-danger">ErrorBoundary</span>
      </div>
      <p class="card-desc">完整堆栈已输出至开发者控制台；您可以忽略后继续操作或刷新界面。</p>
      <pre class="code-block" style="max-height: 280px; overflow-y: auto;">{errorOverlay.current.message}</pre>
      <div class="toolbar-group" style="justify-content: flex-end;">
        <button
          type="button"
          class="btn btn-secondary"
          onclick={() => errorOverlay.dismiss()}
        >
          忽略继续
        </button>
        <button
          type="button"
          class="btn btn-primary"
          onclick={() => errorOverlay.reload()}
        >
          刷新界面
        </button>
      </div>
    </div>
  </div>
{/if}
