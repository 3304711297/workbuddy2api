import { beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/svelte';

const mockInvoke = vi.fn();
const mockCopy = vi.fn().mockResolvedValue(true);

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  isTauriEnv: () => false,
  listenTauriEvent: vi.fn().mockResolvedValue(() => {}),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
  copyToClipboard: (...args: unknown[]) => mockCopy(...args),
  openExternal: vi.fn().mockResolvedValue(true),
}));

import LeftRail from '../../src/components/LeftRail.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { updateStore } from '../../src/lib/stores/update.svelte.ts';

describe('LeftRail', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockCopy.mockClear();
    sessionStorage.clear();
    localStorage.clear();
    settings.resetForTest();
    updateStore.resetForTest();
    app.resetForTest();
  });

  test('切换工作区写入 sessionStorage["workbuddy2api.tab"] 且映射旧版 tab 值', async () => {
    render(LeftRail);

    await fireEvent.click(screen.getByRole('button', { name: /账号与配额/ }));
    expect(app.workspace).toBe('accounts');
    expect(sessionStorage.getItem('workbuddy2api.tab')).toBe('accounts');

    await fireEvent.click(screen.getByRole('button', { name: /观测与调试/ }));
    expect(app.workspace).toBe('observability');
    expect(sessionStorage.getItem('workbuddy2api.tab')).toBe('usage');

    for (const [legacy, expectedWs, subCheck] of [
      ['oauth', 'accounts', () => expect(app.oauthDrawerOpen).toBe(true)],
      ['logs', 'observability', () => expect(app.observabilitySub).toBe('logs')],
      ['usage', 'observability', () => expect(app.observabilitySub).toBe('usage')],
      ['debug', 'observability', () => expect(app.observabilitySub).toBe('debug')],
      ['agents', 'models', () => expect(app.modelsSub).toBe('agents')],
    ] as const) {
      sessionStorage.setItem('workbuddy2api.tab', legacy);
      app.restoreWorkspaceFromStorage();
      expect(app.workspace).toBe(expectedWs);
      subCheck();
    }
  });

  test('支持切换深/浅主题、复制构建指纹并强制触发更新检查', async () => {
    mockInvoke.mockResolvedValue({
      supported: true,
      branch: 'main',
      current_sha: 'abcdef1234',
      update_available: false,
      dirty: false,
      commits: [],
      update_root: 'D:/repo',
      fetched_at: 0,
    });

    render(LeftRail);

    await fireEvent.click(screen.getByRole('button', { name: '浅色' }));
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(localStorage.getItem('workbuddy2api.theme')).toBe('light');

    const verBadge = document.getElementById('app-ver');
    expect(verBadge).not.toBeNull();
    await fireEvent.click(verBadge!);
    expect(mockCopy).toHaveBeenCalledTimes(1);

    await fireEvent.click(screen.getByRole('button', { name: /检查更新/ }));
    expect(mockInvoke).toHaveBeenCalledWith('check_app_update', { force: true });
  });
});
