import fs from 'node:fs';
import path from 'node:path';
import { beforeEach, describe, expect, test, vi } from 'vitest';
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

import SettingsView from '../../src/views/SettingsView.svelte';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { toast } from '../../src/lib/stores/toast.svelte.ts';

describe('SettingsView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    toast.clear();
    settings.resetForTest();
  });

  test('端口越界拒绝保存；无 API Key 阻止 LAN；使用 CSPRNG 生成 Key；文案契约完整', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    // 无效端口拒绝
    const portInput = document.getElementById('input-port') as HTMLInputElement;
    await fireEvent.input(portInput, { target: { value: '99999' } });
    await fireEvent.change(portInput, { target: { value: '99999' } });
    expect(mockInvoke).not.toHaveBeenCalledWith('save_app_settings', expect.anything());
    expect(settings.cfg.port).toBe(8787);

    // 未设 API Key 时阻止开启 LAN
    const lanToggle = document.getElementById('chk-lan-access') as HTMLInputElement;
    await fireEvent.click(lanToggle);
    expect(mockInvoke).not.toHaveBeenCalledWith('save_app_settings', expect.anything());
    expect(toast.list.some((t) => t.type === 'warning' || t.type === 'error')).toBe(true);

    // 生成 API Key 为 32 位十六进制，且 settings 模块源码不用 Math.random
    await fireEvent.click(screen.getByRole('button', { name: '生成随机密钥' }));
    await Promise.resolve();
    await Promise.resolve();
    expect(settings.cfg.api_key).toMatch(/^[0-9a-f]{32}$/);

    const storeSrc = fs.readFileSync(
      path.resolve(process.cwd(), 'src/lib/stores/settings.svelte.ts'),
      'utf-8'
    );
    expect(storeSrc).not.toContain('Math.random()');

    // 高级运行时提示包含环境变量与重启
    const advHint = document.getElementById('runtime-advanced-hint');
    expect(advHint?.textContent).toContain('环境变量');
    expect(advHint?.textContent).toContain('重启');

    // 模型清单模式说明不含「需重启」且边界准确
    const modeSelect = document.getElementById('select-model-list-mode') as HTMLSelectElement;
    await fireEvent.change(modeSelect, { target: { value: 'available' } });
    const noteEl = document.getElementById('model-list-mode-note');
    expect(noteEl?.textContent).not.toContain('需重启');
    expect(noteEl?.textContent).toMatch(/Discover models|discover_models/);
  });
});
