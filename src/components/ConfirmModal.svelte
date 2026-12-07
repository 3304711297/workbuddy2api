<script lang="ts">
  import { confirm } from '../lib/stores/confirm.svelte.ts';

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && confirm.state.open) {
      e.preventDefault();
      confirm.resolve(false);
    }
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if confirm.state.open}
  <div
    class="modal-backdrop"
    role="presentation"
    onclick={(e) => {
      if (e.target === e.currentTarget) confirm.resolve(false);
    }}
  >
    <div class="modal-panel" role="dialog" aria-modal="true" aria-labelledby="confirm-title">
      <div class="card-header">
        <h2 id="confirm-title" class="card-title">{confirm.state.title}</h2>
      </div>
      <p class="text-secondary">{confirm.state.message}</p>
      <div class="toolbar-group" style="justify-content: flex-end;">
        <button
          type="button"
          class="btn btn-secondary"
          onclick={() => confirm.resolve(false)}
        >
          {confirm.state.cancelText}
        </button>
        <button
          type="button"
          class="btn"
          class:btn-danger={confirm.state.danger}
          class:btn-primary={!confirm.state.danger}
          onclick={() => confirm.resolve(true)}
        >
          {confirm.state.confirmText}
        </button>
      </div>
    </div>
  </div>
{/if}
