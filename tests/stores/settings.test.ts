import fs from 'node:fs';
import path from 'node:path';
import { beforeEach, describe, expect, test, vi } from 'vitest';

const mockInvoke = vi.fn();

vi.mock('../../src/lib/api/tauri', () => ({
  invokeTauri: (...args: unknown[]) => mockInvoke(...args),
  setWindowBackgroundColor: vi.fn().mockResolvedValue(undefined),
}));

import { settings } from '../../src/lib/stores/settings.svelte.ts';

describe('settings store 串行保存链与 dirty-merge', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    settings.resetForTest();
  });

  test('buildSettingsPayload 覆盖 Rust AppConfig 全部字段', () => {
    const libRs = fs.readFileSync(
      path.resolve(process.cwd(), 'src-tauri/src/lib.rs'),
      'utf-8'
    );
    const start = libRs.indexOf('pub struct AppConfig {');
    expect(start).toBeGreaterThan(-1);
    const block = libRs.slice(start, libRs.indexOf('}', start));
    const fields = [...block.matchAll(/pub\s+([a-z_][a-z0-9_]*)\s*:/g)].map((m) => m[1]);
    expect(fields.length).toBeGreaterThanOrEqual(14);

    const payload = settings.buildSettingsPayload({ port: 9123 });
    for (const f of fields) {
      expect(payload).toHaveProperty(f);
    }
    expect(payload.port).toBe(9123);
  });

  test('persist 写盘前先读磁盘真源，读盘失败时中止且绝不调 save_app_settings', async () => {
    mockInvoke.mockRejectedValueOnce(new Error('disk unreadable'));

    const ok = await settings.persist({ api_key: 'sk-new' });
    expect(ok).toBe(false);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
    expect(mockInvoke).toHaveBeenCalledWith('get_app_settings', {});
  });

  test('dirty-merge 支持显式清空 api_key，其余未改动字段以磁盘真源为准', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') {
        return {
          ...settings.DEFAULT_CONFIG,
          port: 9001,
          api_key: 'old-secret',
          rotate_mode: 'failover',
          rotate_count: 5,
        };
      }
      return '设置已成功保存';
    });

    const ok = await settings.persist({ api_key: '' });
    expect(ok).toBe(true);
    expect(mockInvoke).toHaveBeenNthCalledWith(2, 'save_app_settings', {
      settings: expect.objectContaining({
        port: 9001,
        api_key: '',
        rotate_mode: 'failover',
        rotate_count: 5,
      }),
    });
  });

  test('saveChain 串行化并发 persist 调用（最大并发严格为 1，无 Lost Update）', async () => {
    let activeSaves = 0;
    let maxActiveSaves = 0;
    let diskState = { ...settings.DEFAULT_CONFIG };

    mockInvoke.mockImplementation(async (cmd: string, args?: { settings?: typeof diskState }) => {
      if (cmd === 'get_app_settings') {
        await new Promise((r) => setTimeout(r, 8));
        return { ...diskState };
      }
      if (cmd === 'save_app_settings') {
        activeSaves += 1;
        maxActiveSaves = Math.max(maxActiveSaves, activeSaves);
        await new Promise((r) => setTimeout(r, 12));
        diskState = { ...(args?.settings ?? diskState) };
        activeSaves -= 1;
        return '设置已成功保存';
      }
      return null;
    });

    const results = await Promise.all([
      settings.persist({ port: 8801 }),
      settings.persist({ log_level: 'debug' }),
      settings.persist({ api_key: 'sk-parallel' }),
      settings.persist({ listen_host: '0.0.0.0' }),
    ]);

    expect(results).toEqual([true, true, true, true]);
    expect(maxActiveSaves).toBe(1);
    expect(diskState.port).toBe(8801);
    expect(diskState.log_level).toBe('debug');
    expect(diskState.api_key).toBe('sk-parallel');
    expect(diskState.listen_host).toBe('0.0.0.0');
  });

  test('load() 与 persist() 并发重叠时，早发后到的旧 load() 不得覆盖新保存的内存配置', async () => {
    let resolveSlowLoad!: (v: Partial<typeof settings.DEFAULT_CONFIG>) => void;
    let getCalls = 0;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_app_settings') {
        getCalls += 1;
        if (getCalls === 1) {
          return new Promise((r) => {
            resolveSlowLoad = r;
          });
        }
        return { ...settings.DEFAULT_CONFIG };
      }
      if (cmd === 'save_app_settings') return '设置已成功保存';
      return null;
    });

    const slowLoad = settings.load();
    await Promise.resolve();

    const saved = await settings.persist({ port: 9123, api_key: 'sk-fresh' });
    expect(saved).toBe(true);
    expect(settings.cfg.port).toBe(9123);
    expect(settings.cfg.api_key).toBe('sk-fresh');

    resolveSlowLoad({ ...settings.DEFAULT_CONFIG, port: 8787, api_key: 'sk-stale' });
    await slowLoad;

    expect(settings.cfg.port).toBe(9123);
    expect(settings.cfg.api_key).toBe('sk-fresh');
  });

  test('generateApiKey 生成 32 位十六进制随机串', () => {
    const key = settings.generateApiKey();
    expect(key).toMatch(/^[0-9a-f]{32}$/);
  });

  test('getModelListModeNote 准确界定客户端 discover_models 边界且未知值回退 all', () => {
    const avail = settings.getModelListModeNote('available');
    expect(avail).toMatch(/Discover models|discover_models/);
    expect(avail).toMatch(/不生效|管不到|只改变/);
    expect(avail).not.toMatch(/选此项即可让客户端.*隐藏/);
    expect(settings.getModelListModeNote('unknown_mode')).toBe(
      settings.getModelListModeNote('all')
    );
  });
});
