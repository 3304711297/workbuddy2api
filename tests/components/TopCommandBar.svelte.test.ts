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

import TopCommandBar from '../../src/components/TopCommandBar.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';

describe('TopCommandBar', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    settings.resetForTest();
    app.resetForTest();
  });

  afterEach(() => {
    app.stopPolling();
    vi.useRealTimers();
  });

  test('离线时仅启用启动按钮；proxy_start 在途及 600ms 健康探测收口前禁用全部/启动按钮', async () => {
    let resolveStart!: (val: string) => void;
    let resolveHealth!: (val: unknown) => void;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_start') {
        return new Promise<string>((r) => {
          resolveStart = r;
        });
      }
      if (cmd === 'proxy_health') {
        return new Promise((r) => {
          resolveHealth = r;
        });
      }
      if (cmd === 'accounts_list') return [];
      return {};
    });

    render(TopCommandBar);

    const startBtn = screen.getByRole('button', { name: '启动服务' });
    const stopBtn = screen.getByRole('button', { name: '停止' });
    const restartBtn = screen.getByRole('button', { name: '重启' });

    expect(startBtn).toBeEnabled();
    expect(stopBtn).toBeDisabled();
    expect(restartBtn).toBeDisabled();

    await fireEvent.click(startBtn);
    await tick();
    expect(startBtn).toBeDisabled();
    expect(stopBtn).toBeDisabled();
    expect(restartBtn).toBeDisabled();

    resolveStart('started');
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(startBtn).toBeDisabled();

    await vi.advanceTimersByTimeAsync(600);
    resolveHealth({ status: 'ok', runtime_mode: 'Direct Proxy' });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(startBtn).toBeDisabled();
    expect(stopBtn).toBeEnabled();
    expect(restartBtn).toBeEnabled();
  });
});
