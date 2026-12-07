<script lang="ts">
  import { toast } from '../lib/stores/toast.svelte.ts';
</script>

<div class="toast-stack" role="status" aria-live="polite" aria-label="提示消息">
  {#each toast.list as item (item.id)}
    <div class="toast-item {item.type}" class:leaving={item.leaving}>
      <span>{item.message}</span>
      <button
        type="button"
        class="btn btn-ghost btn-sm"
        aria-label="关闭通知"
        onclick={() => toast.dismiss(item.id)}
      >
        ✕
      </button>
    </div>
  {/each}
</div>
