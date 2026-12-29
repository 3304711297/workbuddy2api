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
import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { toast } from '../../src/lib/stores/toast.svelte.ts';

describe('SettingsView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    toast.clear();
    settings.resetForTest();
    app.resetForTest();
  });

  test('按分类标签分页显示：点击对应标签仅渲染该分类面板；校验端口/LAN/CSPRNG/模型清单/高级提示', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    // 默认选中「网络与端点」，仅显示 #settings-network，其它分类面板不得同时堆积在同一页
    const tabNetwork = screen.getByRole('tab', { name: '网络与端点' });
    const tabSecurity = screen.getByRole('tab', { name: '安全与鉴权' });
    const tabModels = screen.getByRole('tab', { name: '模型与窗口' });
    const tabLogging = screen.getByRole('tab', { name: '日志与运行时' });

    expect(tabNetwork).toHaveAttribute('aria-selected', 'true');
    expect(document.getElementById('settings-network')).not.toBeNull();
    expect(document.getElementById('settings-security')).toBeNull();
    expect(document.getElementById('settings-models')).toBeNull();
    expect(document.getElementById('settings-logging')).toBeNull();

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

    // 切换到「安全与鉴权」：仅展示 #settings-security
    await fireEvent.click(tabSecurity);
    await tick();
    expect(tabSecurity).toHaveAttribute('aria-selected', 'true');
    expect(tabNetwork).toHaveAttribute('aria-selected', 'false');
    expect(document.getElementById('settings-security')).not.toBeNull();
    expect(document.getElementById('settings-network')).toBeNull();
    expect(document.getElementById('settings-models')).toBeNull();
    expect(document.getElementById('settings-logging')).toBeNull();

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

    // 切换到「模型与窗口」：仅展示 #settings-models
    await fireEvent.click(tabModels);
    await tick();
    expect(tabModels).toHaveAttribute('aria-selected', 'true');
    expect(document.getElementById('settings-models')).not.toBeNull();
    expect(document.getElementById('settings-security')).toBeNull();

    // 模型清单模式说明不含「需重启」且边界准确
    const modeSelect = document.getElementById('select-model-list-mode') as HTMLSelectElement;
    await fireEvent.change(modeSelect, { target: { value: 'available' } });
    const noteEl = document.getElementById('model-list-mode-note');
    expect(noteEl?.textContent).not.toContain('需重启');
    expect(noteEl?.textContent).toMatch(/Discover models|discover_models/);

    // 切换到「日志与运行时」：仅展示 #settings-logging
    await fireEvent.click(tabLogging);
    await tick();
    expect(tabLogging).toHaveAttribute('aria-selected', 'true');
    expect(document.getElementById('settings-logging')).not.toBeNull();
    expect(document.getElementById('settings-models')).toBeNull();

    // 高级运行时提示包含环境变量与重启
    const advHint = document.getElementById('runtime-advanced-hint');
    expect(advHint?.textContent).toContain('环境变量');
    expect(advHint?.textContent).toContain('重启');
  });

  test('在设置页编辑 API Key / 端口草稿未保存时切换其他开关，不应被 $effect 覆盖丢失', async () => {
    let disk = { ...settings.DEFAULT_CONFIG };
    mockInvoke.mockImplementation(async (cmd: string, args?: { settings?: typeof disk }) => {
      if (cmd === 'get_app_settings') return { ...disk };
      if (cmd === 'save_app_settings') {
        disk = { ...(args?.settings ?? disk) };
        return 'ok';
      }
      return null;
    });

    render(SettingsView);
    await tick();

    // 在网络页修改端口草稿（尚未失焦触发 onchange）
    const portInput = document.getElementById('input-port') as HTMLInputElement;
    await fireEvent.input(portInput, { target: { value: '9333' } });

    // 切到安全页并键入新 API Key 草稿（尚未点击保存密钥）
    await fireEvent.click(screen.getByRole('tab', { name: '安全与鉴权' }));
    await tick();
    const apiKeyInput = document.getElementById('input-api-key') as HTMLInputElement;
    await fireEvent.input(apiKeyInput, { target: { value: 'draft-secret-123' } });

    // 同页顺手切换下方脱敏开关，触发 settings.persist({ desensitize: false })
    const desensitizeChk = document.getElementById('chk-desensitize') as HTMLInputElement;
    await fireEvent.click(desensitizeChk);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(apiKeyInput.value).toBe('draft-secret-123');

    // 切回网络页确认未提交的端口草稿也未丢失
    await fireEvent.click(screen.getByRole('tab', { name: '网络与端点' }));
    await tick();
    expect((document.getElementById('input-port') as HTMLInputElement).value).toBe('9333');
  });

  test('P2-3: save_app_settings 在途期间继续编辑草稿，迟到的旧保存完成绝不覆盖新输入', async () => {
    let resolveSave!: (v: string) => void;
    let savedPayload: Record<string, unknown> = {};
    mockInvoke.mockImplementation(async (cmd: string, args?: { settings?: Record<string, unknown> }) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') {
        savedPayload = args?.settings ?? {};
        return new Promise<string>((r) => {
          resolveSave = r;
        });
      }
      return null;
    });

    render(SettingsView);
    await tick();

    // 切到安全页，输入 key-v1 并点「保存密钥」，此时 save_app_settings 在途挂起
    await fireEvent.click(screen.getByRole('tab', { name: '安全与鉴权' }));
    await tick();
    const apiKeyInput = document.getElementById('input-api-key') as HTMLInputElement;
    await fireEvent.input(apiKeyInput, { target: { value: 'key-v1' } });
    await fireEvent.click(screen.getByRole('button', { name: '保存密钥' }));
    await Promise.resolve();
    await Promise.resolve();
    expect(savedPayload.api_key).toBe('key-v1');

    // 在途期间用户又继续把密钥改成了 key-v2
    await fireEvent.input(apiKeyInput, { target: { value: 'key-v2-newer' } });

    // 旧 save('key-v1') 迟到完成：绝不得将输入框回写为 'key-v1' 或清掉 dirty
    resolveSave('ok');
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(apiKeyInput.value).toBe('key-v2-newer');
  });

  test('P2-5: 设置导航标签支持方向键与 Home/End 漫游切换与焦点同步', async () => {
    render(SettingsView);
    await tick();

    const tabNetwork = screen.getByRole('tab', { name: '网络与端点' });
    const tabSecurity = screen.getByRole('tab', { name: '安全与鉴权' });
    const tabLogging = screen.getByRole('tab', { name: '日志与运行时' });

    expect(tabNetwork).toHaveAttribute('tabindex', '0');
    expect(tabSecurity).toHaveAttribute('tabindex', '-1');

    tabNetwork.focus();
    await fireEvent.keyDown(tabNetwork, { key: 'ArrowDown' });
    await tick();
    expect(tabSecurity).toHaveAttribute('aria-selected', 'true');
    expect(tabSecurity).toHaveAttribute('tabindex', '0');
    expect(document.activeElement).toBe(tabSecurity);

    await fireEvent.keyDown(tabSecurity, { key: 'End' });
    await tick();
    expect(tabLogging).toHaveAttribute('aria-selected', 'true');
    expect(document.activeElement).toBe(tabLogging);
  });

  test('开启随 Windows 开机自启开关会持久化 start_on_boot 字段', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    const toggle = document.getElementById('chk-start-on-boot') as HTMLInputElement;
    expect(toggle).not.toBeNull();
    expect(toggle.checked).toBe(false);

    await fireEvent.change(toggle, { target: { checked: true } });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith(
      'save_app_settings',
      expect.objectContaining({
        settings: expect.objectContaining({ start_on_boot: true }),
      })
    );
    expect(settings.cfg.start_on_boot).toBe(true);
  });

  test('保存开机自启失败时回滚 checkbox 勾选态且不篡改内存配置', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') throw new Error('拒绝访问');
      return null;
    });

    render(SettingsView);
    await tick();

    const toggle = document.getElementById('chk-start-on-boot') as HTMLInputElement;
    expect(toggle.checked).toBe(false);

    await fireEvent.change(toggle, { target: { checked: true } });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(toggle.checked).toBe(false);
    expect(settings.cfg.start_on_boot).toBe(false);
    expect(toggle.disabled).toBe(false);
  });

  test('安全页切换 device_token_intl 会持久化且默认关闭', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    const tabSecurity = document.getElementById('settings-tab-security') as HTMLButtonElement;
    await fireEvent.click(tabSecurity);
    await tick();

    const toggle = document.getElementById('chk-device-token-intl') as HTMLInputElement;
    expect(toggle).not.toBeNull();
    expect(toggle.checked).toBe(false);

    await fireEvent.change(toggle, { target: { checked: true } });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith(
      'save_app_settings',
      expect.objectContaining({
        settings: expect.objectContaining({ device_token_intl: true }),
      })
    );
    expect(settings.cfg.device_token_intl).toBe(true);
  });

  test('安全页切换 session_heartbeat 会持久化且默认关闭', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    const tabSecurity = document.getElementById('settings-tab-security') as HTMLButtonElement;
    await fireEvent.click(tabSecurity);
    await tick();

    const toggle = document.getElementById('chk-session-heartbeat') as HTMLInputElement;
    expect(toggle).not.toBeNull();
    expect(toggle.checked).toBe(false);

    await fireEvent.change(toggle, { target: { checked: true } });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith(
      'save_app_settings',
      expect.objectContaining({
        settings: expect.objectContaining({ session_heartbeat: true }),
      })
    );
    expect(settings.cfg.session_heartbeat).toBe(true);
  });

  test('安全页切换 deepseek_pad_system 会持久化且默认关闭', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') return { ...settings.DEFAULT_CONFIG };
      if (cmd === 'save_app_settings') return 'ok';
      return null;
    });

    render(SettingsView);
    await tick();

    const tabSecurity = document.getElementById('settings-tab-security') as HTMLButtonElement;
    await fireEvent.click(tabSecurity);
    await tick();

    const toggle = document.getElementById('chk-deepseek-pad-system') as HTMLInputElement;
    expect(toggle).not.toBeNull();
    expect(toggle.checked).toBe(false);

    await fireEvent.change(toggle, { target: { checked: true } });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith(
      'save_app_settings',
      expect.objectContaining({
        settings: expect.objectContaining({ deepseek_pad_system: true }),
      })
    );
    expect(settings.cfg.deepseek_pad_system).toBe(true);
  });
});


