<script lang="ts">
  import { invokeTauri } from '../lib/api/tauri';
  import type { ModelMetaItem } from '../lib/api/types';
  import { confirm } from '../lib/stores/confirm.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  interface Props {
    model: ModelMetaItem | null;
    onClose: () => void;
    onSaved: () => void;
  }

  let { model, onClose, onSaved }: Props = $props();

  let selectedEffort = $state('default');
  let saving = $state(false);

  const effortOptions = $derived.by(() => {
    return model?.supported_efforts ?? [];
  });

  const sourceHint = $derived.by(() => {
    if (model?.efforts_source === 'catalog') {
      return '（档位矩阵来自内置覆盖表，上游此接口未下发完整档位）';
    }
    if (model?.efforts_source === 'merged') {
      return '（上游只下发部分档位，已按内置覆盖表补全）';
    }
    return '';
  });

  $effect(() => {
    if (model) {
      selectedEffort = model.custom_reasoning_effort || 'default';
    }
  });

  async function saveModelConfig() {
    if (!model || saving) return;
    saving = true;
    try {
      await invokeTauri('model_save_config', {
        modelId: model.id,
        reasoningEffort: selectedEffort && selectedEffort !== 'default' ? selectedEffort : null,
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
    if (e.key === 'Escape' && model && !saving && !confirm.state.open) {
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
          <div class="form-label">思考强度（reasoningEffort）{sourceHint}</div>
          <div class="form-hint">
            默认档位 = 不覆盖，原样透传客户端（如 Hermes 的 reasoning_effort）下发的值；模型上游默认档为 {model.default_effort || '—'}。
          </div>
        </label>
        <select
          id="model-effort-select"
          class="select"
          bind:value={selectedEffort}
          disabled={!model.supports_reasoning}
        >
          <option value="default">默认（跟随客户端下发值）</option>
          {#each effortOptions as ef}
            <option value={ef}>强度: {ef}</option>
          {/each}
          {#if model.can_disable_thinking}
            <option value="disable">🚫 关闭思考</option>
          {/if}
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
