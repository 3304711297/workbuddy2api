<script lang="ts">
  import { invokeTauri } from '../lib/api/tauri';
  import type { ModelMetaItem } from '../lib/api/types';
  import { toast } from '../lib/stores/toast.svelte.ts';

  interface Props {
    model: ModelMetaItem | null;
    onClose: () => void;
    onSaved: () => void;
  }

  let { model, onClose, onSaved }: Props = $props();

  let selectedEffort = $state('medium');
  let saving = $state(false);

  const effortOptions = $derived.by(() => {
    const raw = model?.supported_efforts ?? [];
    return raw.length > 0 ? raw : ['none', 'low', 'medium', 'high'];
  });

  $effect(() => {
    if (model) {
      selectedEffort =
        model.custom_reasoning_effort ||
        model.default_effort ||
        model.supported_efforts?.[0] ||
        'medium';
    }
  });

  async function saveModelConfig() {
    if (!model || saving) return;
    saving = true;
    try {
      await invokeTauri('model_save_config', {
        modelId: model.id,
        reasoningEffort: selectedEffort || null,
      });
      toast.push(`已保存 ${model.id} 思考强度配置`, 'success');
      onSaved();
      onClose();
    } catch (err) {
      toast.push(`保存模型配置失败: ${String(err)}`, 'error');
    } finally {
      saving = false;
    }
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && model && !saving) {
      e.preventDefault();
      onClose();
    }
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if model}
  <div
    class="modal-backdrop"
    role="presentation"
    onclick={(e) => {
      if (e.target === e.currentTarget && !saving) onClose();
    }}
  >
    <div class="modal-panel" role="dialog" aria-modal="true" aria-labelledby="model-edit-title">
      <div class="card-header">
        <h2 id="model-edit-title" class="card-title">配置模型参数 · {model.id}</h2>
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          aria-label="关闭弹窗"
          disabled={saving}
          onclick={onClose}
        >
          ✕
        </button>
      </div>

      <div class="metric-row">
        <span class="muted">上下文窗口（上游只读）</span>
        <span class="mono">
          {model.max_input_tokens ? model.max_input_tokens.toLocaleString('en-US') : '—'} tokens
        </span>
      </div>

      <div class="form-row" style="border-bottom: none;">
        <label for="model-effort-select" class="form-info">
          <div class="form-label">思考强度（reasoningEffort）</div>
          <div class="form-hint">默认强度：{model.default_effort || '—'} · 来源：{model.efforts_source || '默认'}</div>
        </label>
        <select
          id="model-effort-select"
          class="select"
          bind:value={selectedEffort}
          disabled={!model.supports_reasoning}
        >
          {#each effortOptions as eff}
            <option value={eff}>{eff}</option>
          {/each}
        </select>
      </div>

      <div class="toolbar-group" style="justify-content: flex-end;">
        <button type="button" class="btn btn-secondary" disabled={saving} onclick={onClose}>
          取消
        </button>
        <button
          type="button"
          class="btn btn-primary"
          disabled={saving}
          onclick={() => void saveModelConfig()}
        >
          {saving ? '保存中...' : '保存模型配置'}
        </button>
      </div>
    </div>
  </div>
{/if}
