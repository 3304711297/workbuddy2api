import { beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen, within } from '@testing-library/svelte';
import { tick } from 'svelte';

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

import OverviewView from '../../src/views/OverviewView.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';

describe('OverviewView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockCopy.mockClear();
    settings.resetForTest();
    app.resetForTest();
  });

  test('协议徽章随 server.protocols 动态渲染，不硬编码“OpenAI 兼容”，端口随 settings 联动', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_rate_limit') {
        return {
          server: {
            protocols: ['OpenAI Chat', 'Anthropic Messages', 'OpenAI Responses'],
            maxBodyMb: 32,
          },
        };
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: true,
          model: 'glm-5.3-flash',
          response: 'pong',
          latency_ms: 420,
          ttft_ms: 135,
          protocol: 'messages',
        };
      }
      return null;
    });

    settings.cfg.port = 9123;
    await app.checkHealth();
    render(OverviewView);

    await tick();
    await Promise.resolve();
    await Promise.resolve();

    const statusSection = screen.getByRole('region', { name: '网关运行状态' });
    expect(screen.queryByText('OpenAI 兼容')).not.toBeInTheDocument();
    expect(within(statusSection).getByText('OpenAI Chat')).toBeInTheDocument();
    expect(within(statusSection).getByText('Anthropic Messages')).toBeInTheDocument();
    expect(within(statusSection).getByText('OpenAI Responses')).toBeInTheDocument();
    expect(screen.getByText('http://127.0.0.1:9123/v1')).toBeInTheDocument();

    const protoSelect = screen.getByLabelText(/测试协议/);
    await fireEvent.change(protoSelect, { target: { value: 'messages' } });
    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('proxy_test_chat', {
      port: 9123,
      model: 'glm-5.3-flash',
      protocol: 'messages',
    });
    expect(screen.getByText(/135/)).toBeInTheDocument();
  });

  test('服务停止后，在途 proxy_rate_limit 与 proxy_test_chat 迟到响应不得回写界面', async () => {
    let resolveRl!: (v: unknown) => void;
    let resolveTest!: (v: unknown) => void;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_stop') return 'stopped';
      if (cmd === 'proxy_rate_limit') {
        return new Promise((r) => {
          resolveRl = r;
        });
      }
      if (cmd === 'proxy_test_chat') {
        return new Promise((r) => {
          resolveTest = r;
        });
      }
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await tick();

    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await app.stopProxy();
    await tick();

    resolveRl({ server: { protocols: ['StaleProtocol'] } });
    resolveTest({
      success: true,
      model: 'glm-5.3-flash',
      response: 'stale-pong',
      latency_ms: 99,
      ttft_ms: 12,
      protocol: 'chat',
    });
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.queryByText('StaleProtocol')).not.toBeInTheDocument();
    expect(screen.queryByText('stale-pong')).not.toBeInTheDocument();
  });

  test('P1-6 & P2-2: proxy_rate_limit 失败显示可操作错误；空文本 2xx 失败连通性测试不渲染空白输出框', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_rate_limit') throw new Error('401 invalid api key');
      if (cmd === 'proxy_test_chat') {
        return {
          success: false,
          model: 'glm-5.3-flash',
          response: '',
          error: null,
          latency_ms: 88,
          ttft_ms: null,
          protocol: 'chat',
        };
      }
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.queryByText('正在同步协议列表...')).not.toBeInTheDocument();
    expect(screen.getByText(/协议同步失败/)).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getByText('探测失败')).toBeInTheDocument();
    const pre = document.querySelector('pre.code-block');
    expect(pre?.textContent?.trim().length).toBeGreaterThan(0);
  });

  test('P2-1: 运行在旧端口期间保存新端口尚未重启时，Base URL 与测试请求均使用当前监听端口并提示待重启目标', async () => {
    mockInvoke.mockImplementation(async (cmd: string, args?: { port?: number }) => {
      if (cmd === 'proxy_health') {
        if (args?.port === 8787) return { status: 'ok', runtime_mode: 'Direct Proxy' };
        throw new Error('connection refused');
      }
      if (cmd === 'accounts_list') return [];
      if (cmd === 'proxy_rate_limit') {
        return { server: { protocols: ['OpenAI Chat'], maxBodyMb: 16 } };
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: true,
          model: 'glm-5.3-flash',
          response: 'ok',
          latency_ms: 42,
          ttft_ms: 10,
          protocol: 'chat',
        };
      }
      return null;
    });

    settings.cfg.port = 8787;
    await app.checkHealth();
    // 修改目标端口为 9123（尚未重启）
    settings.cfg.port = 9123;

    render(OverviewView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(mockInvoke).toHaveBeenCalledWith('proxy_rate_limit', { port: 8787 });
    expect(screen.getByText('http://127.0.0.1:8787/v1')).toBeInTheDocument();
    expect(screen.getByText(/重启后生效.*9123/)).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();
    expect(mockInvoke).toHaveBeenCalledWith('proxy_test_chat', {
      port: 8787,
      model: 'glm-5.3-flash',
      protocol: 'chat',
    });
  });
});


