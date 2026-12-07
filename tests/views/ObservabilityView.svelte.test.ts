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

import ObservabilityView from '../../src/views/ObservabilityView.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { confirm } from '../../src/lib/stores/confirm.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';
import { toast } from '../../src/lib/stores/toast.svelte.ts';

describe('ObservabilityView', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    mockInvoke.mockReset();
    toast.clear();
    settings.resetForTest();
    app.resetForTest();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  test('① 用量范围切换与 camelCase 载荷；② 陈旧 seq 响应丢弃；③ 日志滚动测量；④ 快照失败不误提示与 apiKey 重放', async () => {
    let resolveStaleSummary!: (v: unknown) => void;
    let summaryCalls = 0;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'usage_summary') {
        summaryCalls += 1;
        if (summaryCalls === 1) {
          return {
            today: { requests: 10, ok: 9, failed: 1, input_tokens: 100, output_tokens: 50 },
            overall: { requests: 10, ok: 9, failed: 1, input_tokens: 100, output_tokens: 50, avg_latency_ms: 300, tps: 20, tps_samples: 5 },
            hourly: [{ ts: Date.now() - 1000, requests: 10, ok: 9, failed: 1, input_tokens: 100, output_tokens: 50 }],
          };
        }
        if (summaryCalls === 2) {
          return new Promise((r) => {
            resolveStaleSummary = r;
          });
        }
        return {
          today: { requests: 22, ok: 22, failed: 0, input_tokens: 200, output_tokens: 100 },
          overall: { requests: 22, ok: 22, failed: 0, input_tokens: 200, output_tokens: 100, avg_latency_ms: 210, tps: 30, tps_samples: 8 },
          hourly: [{ ts: Date.now() - 1000, requests: 22, ok: 22, failed: 0, input_tokens: 200, output_tokens: 100 }],
        };
      }
      if (cmd === 'usage_events') {
        return { items: [], total: 0, page: 1, page_size: 50, total_pages: 1, analysis: { models: [] } };
      }
      if (cmd === 'proxy_get_logs') {
        return 'line 1\nline 2\n';
      }
      if (cmd === 'snapshots_list') {
        return {
          snapshots: [{ id: 'snap-1', ts: Date.now(), endpoint: '/v1/chat/completions', model: 'glm-5.3', ok: true, latency_ms: 120, req: { hello: 1 }, resp: { ok: 1 } }],
          total: 1,
        };
      }
      if (cmd === 'snapshot_replay') {
        return { status: 200, excerpt: 'ok', latency_ms: 95 };
      }
      return {};
    });

    app.setWorkspace('observability', 'usage');
    render(ObservabilityView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 检查 usage_events 参数为 camelCase
    const eventsCall = mockInvoke.mock.calls.find((c) => c[0] === 'usage_events');
    expect(eventsCall?.[1]).toHaveProperty('pageSize', 50);
    expect(eventsCall?.[1]).toHaveProperty('sinceMs');

    // 连续切换 range，陈旧响应不应覆盖新响应
    const range7d = screen.getByRole('button', { name: '近 7 天' });
    const range30d = screen.getByRole('button', { name: '近 30 天' });
    await fireEvent.click(range7d);
    await fireEvent.click(range30d);
    await Promise.resolve();
    await Promise.resolve();
    resolveStaleSummary({
      today: { requests: 999, ok: 999, failed: 0, input_tokens: 0, output_tokens: 0 },
      overall: { requests: 999, ok: 999, failed: 0, input_tokens: 0, output_tokens: 0, avg_latency_ms: 1, tps: 1, tps_samples: 1 },
      hourly: [{ ts: Date.now() - 1000, requests: 999, ok: 999, failed: 0, input_tokens: 0, output_tokens: 0 }],
    });
    await Promise.resolve();
    await tick();
    expect(screen.queryByText('999')).not.toBeInTheDocument();

    // 切到实时日志并验证上滑关闭自动滚动、取消清空不调 proxy_clear_logs
    await fireEvent.click(screen.getByRole('tab', { name: '实时日志' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const pre = document.getElementById('log-output') as HTMLElement;
    Object.defineProperty(pre, 'scrollHeight', { value: 500, configurable: true });
    Object.defineProperty(pre, 'clientHeight', { value: 200, configurable: true });
    pre.scrollTop = 100;
    await fireEvent.scroll(pre);
    const autoBtn = document.getElementById('btn-toggle-autoscroll') as HTMLButtonElement;
    expect(autoBtn.getAttribute('aria-pressed')).toBe('false');
    await fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(pre.scrollTop).toBe(100);

    const askSpy = vi.spyOn(confirm, 'ask').mockResolvedValueOnce(false);
    await fireEvent.click(screen.getByRole('button', { name: '清空日志' }));
    await Promise.resolve();
    expect(askSpy).toHaveBeenCalled();
    expect(mockInvoke).not.toHaveBeenCalledWith('proxy_clear_logs', expect.anything());
    askSpy.mockRestore();

    // 切到快照调试，验证 snapshot_replay 使用 camelCase apiKey，失败不提示「快照已刷新」
    await fireEvent.click(screen.getByRole('tab', { name: '快照调试' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const confirmSpy = vi.spyOn(confirm, 'ask').mockResolvedValueOnce(true);
    settings.cfg.api_key = 'sk-test';
    await fireEvent.click(screen.getByRole('button', { name: /基于快照重放/ }));
    await Promise.resolve();
    await Promise.resolve();
    expect(mockInvoke).toHaveBeenCalledWith('snapshot_replay', {
      id: 'snap-1',
      port: 8787,
      apiKey: 'sk-test',
    });
    confirmSpy.mockRestore();

    toast.clear();
    mockInvoke.mockRejectedValueOnce(new Error('snapshots fail'));
    await fireEvent.click(document.getElementById('btn-refresh-debug')!);
    await Promise.resolve();
    await Promise.resolve();
    expect(toast.list.some((t) => t.message.includes('快照已刷新'))).toBe(false);
  });

  test('日志贴底保持自动跟随且用量图空数据分支不渲染残留时间条', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'usage_summary') {
        return {
          today: { requests: 0, ok: 0, failed: 0, input_tokens: 0, output_tokens: 0 },
          overall: { requests: 0, ok: 0, failed: 0, input_tokens: 0, output_tokens: 0, avg_latency_ms: 0, tps: 0, tps_samples: 0 },
          hourly: [],
        };
      }
      if (cmd === 'usage_events') {
        return { items: [], total: 0, page: 1, page_size: 50, total_pages: 1, analysis: { models: [] } };
      }
      if (cmd === 'proxy_get_logs') {
        return 'tail-line-1\ntail-line-2\n';
      }
      return {};
    });

    app.setWorkspace('observability', 'usage');
    render(ObservabilityView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const svg = document.querySelector('svg.usage-svg');
    expect(svg?.textContent).toContain('暂无数据');
    expect(svg?.querySelectorAll('rect').length).toBe(0);

    await fireEvent.click(screen.getByRole('tab', { name: '实时日志' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const pre = document.getElementById('log-output') as HTMLElement;
    Object.defineProperty(pre, 'scrollHeight', { value: 600, configurable: true });
    Object.defineProperty(pre, 'clientHeight', { value: 200, configurable: true });
    pre.scrollTop = 400; // 贴底（600 - 400 - 200 = 0 < 8）
    await fireEvent.scroll(pre);
    expect(document.getElementById('btn-toggle-autoscroll')?.getAttribute('aria-pressed')).toBe('true');

    await fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(pre.scrollTop).toBe(600);
  });

  test('清空日志与清空快照必须作废在途查询，防止旧响应重新填回已清空数据', async () => {
    let resolveStaleLogs!: (v: string) => void;
    let resolveStaleSnaps!: (v: unknown) => void;
    let logsCalls = 0;
    let snapsCalls = 0;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'usage_summary') {
        return {
          today: { requests: 0, ok: 0, failed: 0, input_tokens: 0, output_tokens: 0 },
          overall: { requests: 0, ok: 0, failed: 0, input_tokens: 0, output_tokens: 0, avg_latency_ms: 0, tps: 0, tps_samples: 0 },
          hourly: [],
        };
      }
      if (cmd === 'usage_events') {
        return { items: [], total: 0, page: 1, page_size: 50, total_pages: 1, analysis: { models: [] } };
      }
      if (cmd === 'proxy_get_logs') {
        logsCalls += 1;
        if (logsCalls === 1) return 'initial-log\n';
        return new Promise<string>((r) => {
          resolveStaleLogs = r;
        });
      }
      if (cmd === 'proxy_clear_logs') return 'ok';
      if (cmd === 'snapshots_list') {
        snapsCalls += 1;
        if (snapsCalls === 1) {
          return {
            snapshots: [{ id: 'snap-1', ts: Date.now(), endpoint: '/v1/chat/completions', model: 'glm-5.3', ok: true, latency_ms: 50, req: {}, resp: {} }],
            total: 1,
          };
        }
        return new Promise((r) => {
          resolveStaleSnaps = r;
        });
      }
      if (cmd === 'snapshots_clear') return 'ok';
      return {};
    });

    app.setWorkspace('observability', 'logs');
    render(ObservabilityView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 触发在途 fetchLogs，并在返回前确认清空日志
    await fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    const confirmSpy = vi.spyOn(confirm, 'ask').mockResolvedValue(true);
    await fireEvent.click(screen.getByRole('button', { name: '清空日志' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    resolveStaleLogs('stale-pre-clear-log\n');
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(document.getElementById('log-output')?.textContent).not.toContain('stale-pre-clear-log');

    // 切到快照调试：触发在途 loadSnapshots 后立即清空快照
    await fireEvent.click(screen.getByRole('tab', { name: '快照调试' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    await fireEvent.click(document.getElementById('btn-refresh-debug')!);
    await fireEvent.click(screen.getByRole('button', { name: '清空快照' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    resolveStaleSnaps({
      snapshots: [{ id: 'snap-stale', ts: Date.now(), endpoint: '/v1/chat/completions', model: 'glm-5.3', ok: true, latency_ms: 50, req: {}, resp: {} }],
      total: 1,
    });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    confirmSpy.mockRestore();
    expect(screen.queryByText(/snap-stale/)).not.toBeInTheDocument();
  });
});
