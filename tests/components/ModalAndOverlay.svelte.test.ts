import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';

const mockInvoke = vi.fn();

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  isTauriEnv: () => false,
  listenTauriEvent: vi.fn().mockResolvedValue(() => {}),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
  copyToClipboard: vi.fn().mockResolvedValue(true),
  openExternal: vi.fn().mockResolvedValue(true),
}));

import ToastStack from '../../src/components/ToastStack.svelte';
import ConfirmModal from '../../src/components/ConfirmModal.svelte';
import ErrorOverlay from '../../src/components/ErrorOverlay.svelte';
import UpdateModal from '../../src/components/UpdateModal.svelte';
import ModelEditModal from '../../src/components/ModelEditModal.svelte';
import { toast } from '../../src/lib/stores/toast.svelte.ts';
import { confirm } from '../../src/lib/stores/confirm.svelte.ts';
import { errorOverlay } from '../../src/lib/stores/error.svelte.ts';
import { updateStore } from '../../src/lib/stores/update.svelte.ts';
import type { ModelMetaItem } from '../../src/lib/api/types';

describe('Global Modals & Overlays', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    toast.clear();
    if (confirm.state.open) confirm.resolve(false);
    errorOverlay.dismiss();
    updateStore.resetForTest();
  });

  afterEach(() => {
    updateStore.stopPolling();
    vi.useRealTimers();
  });

  test('ToastStack、ConfirmModal 与 ErrorOverlay 正常展示并响应交互', async () => {
    toast.push('测试通知', 'success');
    const p = confirm.ask({ title: '确认操作', message: '确认继续？', danger: true });

    render(ToastStack);
    render(ConfirmModal);
    render(ErrorOverlay);

    expect(screen.getByText('测试通知')).toBeInTheDocument();
    expect(screen.getByText('确认继续？')).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: '确认' }));
    expect(await p).toBe(true);
  });

  test('UpdateModal 应用阶段不可关闭；ModelEditModal 只提交 reasoningEffort 不含 contextWindow', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'app_update_resume') {
        return { phase: 'building', message: '正在编译' };
      }
      if (cmd === 'model_save_config') {
        return 'saved';
      }
      return {};
    });

    await updateStore.resumeInFlight();
    const model: ModelMetaItem = {
      id: 'glm-5.3',
      name: 'GLM 5.3',
      credits: '1x',
      max_input_tokens: 1_048_576,
      max_output_tokens: 32768,
      supports_reasoning: true,
      can_disable_thinking: true,
      supported_efforts: ['none', 'low', 'medium', 'high'],
      default_effort: 'medium',
      description: 'test',
      tags: ['双端'],
      badges: [],
      efforts_source: 'api',
      availability: 'available',
    };

    const onSaved = vi.fn();
    render(UpdateModal);
    render(ModelEditModal, { props: { model, onClose: vi.fn(), onSaved } });

    expect(screen.getByText('正在编译应用...')).toBeInTheDocument();
    await fireEvent.keyDown(window, { key: 'Escape' });
    await tick();
    expect(updateStore.modalOpen).toBe(true);

    const select = screen.getByLabelText(/思考强度/);
    await fireEvent.change(select, { target: { value: 'high' } });
    await fireEvent.click(screen.getByRole('button', { name: '保存模型配置' }));
    await Promise.resolve();

    expect(mockInvoke).toHaveBeenCalledWith('model_save_config', {
      modelId: 'glm-5.3',
      reasoningEffort: 'high',
    });
    const saveCall = mockInvoke.mock.calls.find((c) => c[0] === 'model_save_config');
    expect(saveCall?.[1]).not.toHaveProperty('contextWindow');
    expect(onSaved).toHaveBeenCalled();
  });

  test('ConfirmModal 与下层弹窗同时存在时，Escape 只关闭最顶层确认框而不误关底层弹窗', async () => {
    const onCloseModel = vi.fn();
    const model: ModelMetaItem = {
      id: 'glm-5.3',
      name: 'GLM 5.3',
      credits: '1x',
      max_input_tokens: 1_048_576,
      max_output_tokens: 32768,
      supports_reasoning: true,
      can_disable_thinking: true,
      supported_efforts: ['medium'],
      default_effort: 'medium',
      description: 'test',
      tags: ['双端'],
      badges: [],
      efforts_source: 'api',
      availability: 'available',
    };

    const confirmPromise = confirm.ask({ title: '删除确认', message: '确认？' });
    render(ModelEditModal, { props: { model, onClose: onCloseModel, onSaved: vi.fn() } });
    render(ConfirmModal);
    await tick();

    await fireEvent.keyDown(window, { key: 'Escape' });
    await tick();

    expect(await confirmPromise).toBe(false);
    expect(confirm.state.open).toBe(false);
    expect(onCloseModel).not.toHaveBeenCalled();
  });
});
