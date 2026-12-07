import { describe, expect, test, vi } from 'vitest';
import { invokeTauri } from '../../src/lib/api/tauri';

describe('Tauri IPC 桥接与 camelCase 载荷契约', () => {
  test('原样透传 usage_events / snapshot_replay / model_save_config 的 camelCase 键名', async () => {
    const invoke = vi.fn().mockResolvedValue({});
    (window as unknown as { __TAURI__: unknown }).__TAURI__ = {
      core: { invoke },
    };

    await invokeTauri('usage_events', { page: 2, pageSize: 50, sinceMs: 123456 });
    expect(invoke).toHaveBeenNthCalledWith(1, 'usage_events', {
      page: 2,
      pageSize: 50,
      sinceMs: 123456,
    });

    await invokeTauri('snapshot_replay', { id: 's1', port: 8787, apiKey: 'sk-test' });
    expect(invoke).toHaveBeenNthCalledWith(2, 'snapshot_replay', {
      id: 's1',
      port: 8787,
      apiKey: 'sk-test',
    });

    await invokeTauri('model_save_config', { modelId: 'glm-5.3', reasoningEffort: 'high' });
    expect(invoke).toHaveBeenNthCalledWith(3, 'model_save_config', {
      modelId: 'glm-5.3',
      reasoningEffort: 'high',
    });
  });

  test('非 Tauri 环境调用抛错且 console 日志绝不打印携带密钥的参数对象', async () => {
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => {});

    await expect(
      invokeTauri('save_app_settings', { settings: { api_key: 'SECRET-TOKEN-DO-NOT-LOG' } })
    ).rejects.toThrow('Tauri');

    const dumped = [...warnSpy.mock.calls, ...logSpy.mock.calls].flat().join(' ');
    expect(dumped).toContain('save_app_settings');
    expect(dumped).not.toContain('SECRET-TOKEN-DO-NOT-LOG');
  });
});
