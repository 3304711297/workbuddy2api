import fs from 'node:fs';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';

const mockInvoke = vi.fn();

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  openExternal: vi.fn().mockResolvedValue(true),
  copyToClipboard: vi.fn().mockResolvedValue(true),
}));

import { updateStore } from '../../src/lib/stores/update.svelte.ts';
import { FAILURE_HINTS } from '../../src/lib/domain/update';

describe('updateStore', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    updateStore.resetForTest();
  });

  afterEach(() => {
    updateStore.stopPolling();
    vi.useRealTimers();
  });

  test('FAILURE_HINTS 覆盖 Rust update.rs 与 windows.ps1 的全部失败分类', () => {
    const ps1 = fs.readFileSync(
      path.resolve(process.cwd(), 'scripts/app-update/windows.ps1'),
      'utf-8'
    );
    const kinds = [...ps1.matchAll(/Throw-Failure\s+'([^']+)'/g)].map((m) => m[1]);
    expect(kinds.length).toBeGreaterThanOrEqual(8);
    for (const k of kinds) {
      expect(FAILURE_HINTS[k]).toBeTruthy();
    }
    expect(FAILURE_HINTS['updater-gone']).toBeTruthy();
  });

  test('check 默认 force=false；手动检查传入 force=true；本地领先时展示 backend message', async () => {
    mockInvoke.mockResolvedValue({
      supported: true,
      branch: 'main',
      current_sha: '1234567890',
      update_available: false,
      dirty: false,
      commits: [],
      update_root: 'D:/repo',
      fetched_at: 0,
      message: '分支 main · 1234567（本地领先远端 7b08a3f，无需更新）',
    });

    await updateStore.check({ silent: true });
    expect(mockInvoke).toHaveBeenLastCalledWith('check_app_update', { force: false });

    await updateStore.check({ silent: false, force: true });
    expect(mockInvoke).toHaveBeenLastCalledWith('check_app_update', { force: true });
    expect(updateStore.modalOpen).toBe(true);
    expect(updateStore.statusState.title).toBe('当前已是最新版本');
    expect(updateStore.statusState.detail).toContain('本地领先远端');
  });

  test('resumeInFlight 先询问 app_update_resume，存活时才打开弹窗并在 done/failed 时恢复关闭能力', async () => {
    mockInvoke.mockResolvedValueOnce(null);
    await updateStore.resumeInFlight();
    expect(mockInvoke).toHaveBeenCalledWith('app_update_resume', {});
    expect(updateStore.modalOpen).toBe(false);

    mockInvoke.mockResolvedValueOnce({ phase: 'building', message: '正在编译应用' });
    await updateStore.resumeInFlight();
    expect(updateStore.modalOpen).toBe(true);
    expect(updateStore.view).toBe('applying');
    expect(updateStore.canCloseModal).toBe(false);

    mockInvoke.mockResolvedValueOnce({ phase: 'done', message: '完成' });
    await vi.advanceTimersByTimeAsync(1000);
    expect(updateStore.canCloseModal).toBe(true);
    expect(updateStore.applyingState.title).toBe('更新完成');
  });

  test('check 失败时更新入口 title 标记检查失败，不与未检查混淆', async () => {
    mockInvoke.mockRejectedValueOnce(new Error('network down'));
    await updateStore.check({ silent: true });
    expect(updateStore.entryTitle).toContain('检查失败');
    expect(updateStore.entryDotVisible).toBe(false);
  });
});
