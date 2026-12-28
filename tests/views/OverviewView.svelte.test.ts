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

const CN_ACCOUNT = {
  uid: 'uid-cn',
  nickname: '国内主号',
  token_expires_at: Math.floor(Date.now() / 1000) + 3600,
  token_expired: false,
  is_active: true,
  last_updated: Date.now(),
  domain: 'www.codebuddy.cn',
  is_intl: false,
};

const INTL_ACCOUNT = {
  uid: 'uid-intl',
  nickname: '国际主号',
  token_expires_at: Math.floor(Date.now() / 1000) + 3600,
  token_expired: false,
  is_active: false,
  last_updated: Date.now(),
  domain: 'www.workbuddy.ai',
  is_intl: true,
};

async function flush() {
  await Promise.resolve();
  await Promise.resolve();
  await tick();
}

async function openPickerAndSelect(modelId: string) {
  const trigger = screen.getByRole('button', { name: /探测模型/ });
  await fireEvent.click(trigger);
  await flush();
  const listbox = screen.getByRole('listbox', { name: /选择要探测的模型/ });
  const opt = within(listbox).getByRole('option', { name: new RegExp(modelId) });
  await fireEvent.click(opt);
  await flush();
}

describe('OverviewView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockCopy.mockClear();
    settings.resetForTest();
    app.resetForTest();
  });

  test('默认不选择任何模型且模型下拉不展开；手动展开选择后才允许探测，协议徽章与端口联动', async () => {
    mockInvoke.mockImplementation(async (cmd: string, args?: { region?: string }) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT, INTL_ACCOUNT];
      if (cmd === 'proxy_rate_limit') {
        return {
          server: {
            protocols: ['OpenAI Chat', 'Anthropic Messages', 'OpenAI Responses'],
            maxBodyMb: 32,
          },
        };
      }
      if (cmd === 'models_fetch_all') {
        if (args?.region === 'cn') {
          return [{ id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] }];
        }
        return [{ id: 'deepseek-v4.1-flash-sg', name: 'DS SG', credits: '0.1x', availability: 'available', tags: ['WorkBuddy'] }];
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: true,
          model: 'glm-5.3-flash',
          response: 'pong',
          latency_ms: 420,
          ttft_ms: 135,
          protocol: 'messages',
          region: 'cn',
          account_uid: 'uid-cn',
          account_label: '国内主号',
        };
      }
      return null;
    });

    settings.cfg.port = 9123;
    await app.checkHealth();
    render(OverviewView);
    await flush();

    const statusSection = screen.getByRole('region', { name: '网关运行状态' });
    expect(screen.queryByText('OpenAI 兼容')).not.toBeInTheDocument();
    expect(within(statusSection).getByText('OpenAI Chat')).toBeInTheDocument();
    expect(within(statusSection).getByText('Anthropic Messages')).toBeInTheDocument();
    expect(within(statusSection).getByText('OpenAI Responses')).toBeInTheDocument();
    expect(screen.getByText('http://127.0.0.1:9123/v1')).toBeInTheDocument();

    // 默认未展开、未选中任何模型、未擅自拉取模型列表、探测按钮禁用
    expect(screen.queryByRole('listbox', { name: /选择要探测的模型/ })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: /探测模型/ })).toHaveTextContent('选择模型');
    expect(screen.getByRole('button', { name: /测试连通性/ })).toBeDisabled();
    expect(mockInvoke).not.toHaveBeenCalledWith('models_fetch_all', expect.anything());

    // 手动展开选择国内模型后再发起探测
    await openPickerAndSelect('glm-5.3-flash');
    expect(mockInvoke).toHaveBeenCalledWith('models_fetch_all', { region: 'cn' });
    expect(screen.getByRole('button', { name: /测试连通性/ })).not.toBeDisabled();

    const protoSelect = screen.getByLabelText(/测试协议/);
    await fireEvent.change(protoSelect, { target: { value: 'messages' } });
    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith('proxy_test_chat', {
      port: 9123,
      model: 'glm-5.3-flash',
      protocol: 'messages',
      region: 'cn',
    });
    const probeSection = screen.getByRole('region', { name: '实时连通性探测' });
    expect(within(probeSection).getByText(/135/)).toBeInTheDocument();
    expect(within(probeSection).getByText('国内 CN')).toBeInTheDocument();
    expect(within(probeSection).getByText('账号 国内主号')).toBeInTheDocument();
  });

  test('切换国际版/国内版会清空已选模型，按区域加载模型并区分连通性结果', async () => {
    mockInvoke.mockImplementation(async (cmd: string, args?: { region?: string; model?: string }) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT, INTL_ACCOUNT];
      if (cmd === 'proxy_rate_limit') return { server: { protocols: ['OpenAI Chat'] } };
      if (cmd === 'models_fetch_all') {
        if (args?.region === 'intl') {
          return [{ id: 'gpt-6.3-astra', name: 'Astra', credits: '1.0x', availability: 'available', tags: ['WorkBuddy'] }];
        }
        return [{ id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] }];
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: true,
          model: args?.model ?? '',
          response: 'PONG-INTL',
          latency_ms: 510,
          ttft_ms: 210,
          protocol: 'chat',
          region: 'intl',
          account_uid: 'uid-intl',
          account_label: '国际主号',
        };
      }
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await flush();

    await openPickerAndSelect('glm-5.3-flash');
    expect(screen.getByRole('button', { name: /探测模型/ })).toHaveTextContent('glm-5.3-flash');

    // 切换到国际版：已选国内模型必须清空，下拉关闭，按钮回到禁用
    await fireEvent.click(screen.getByRole('button', { name: /国际版 Global/ }));
    await flush();
    expect(screen.queryByRole('listbox', { name: /选择要探测的模型/ })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: /探测模型/ })).toHaveTextContent('选择模型');
    expect(screen.getByRole('button', { name: /测试连通性/ })).toBeDisabled();

    // 手动展开应拉取 intl 模型列表
    await openPickerAndSelect('gpt-6.3-astra');
    expect(mockInvoke).toHaveBeenCalledWith('models_fetch_all', { region: 'intl' });

    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith('proxy_test_chat', {
      port: 8787,
      model: 'gpt-6.3-astra',
      protocol: 'chat',
      region: 'intl',
    });
    expect(screen.getByText('国际 Global')).toBeInTheDocument();
    expect(screen.getByText(/国际主号/)).toBeInTheDocument();
    expect(screen.getByText('PONG-INTL')).toBeInTheDocument();
  });

  test('目标区域没有可用账号时禁用探测并给出明确提示', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT];
      if (cmd === 'proxy_rate_limit') return { server: { protocols: ['OpenAI Chat'] } };
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await flush();

    await fireEvent.click(screen.getByRole('button', { name: /国际版 Global/ }));
    await flush();

    const btn = screen.getByRole('button', { name: /测试连通性/ });
    expect(btn).toBeDisabled();
    expect(btn).toHaveAttribute('title', expect.stringContaining('国际版'));
    expect(screen.getByText(/当前没有可用的国际版账号/)).toBeInTheDocument();
  });

  test('服务停止后，在途 proxy_rate_limit 与 proxy_test_chat 迟到响应不得回写界面', async () => {
    let resolveRl!: (v: unknown) => void;
    let resolveTest!: (v: unknown) => void;

    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT];
      if (cmd === 'proxy_stop') return 'stopped';
      if (cmd === 'models_fetch_all') {
        return [{ id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] }];
      }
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
    await flush();

    await openPickerAndSelect('glm-5.3-flash');
    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await app.stopProxy();
    await flush();

    resolveRl({ server: { protocols: ['StaleProtocol'] } });
    resolveTest({
      success: true,
      model: 'glm-5.3-flash',
      response: 'stale-pong',
      latency_ms: 99,
      ttft_ms: 12,
      protocol: 'chat',
      region: 'cn',
    });
    await flush();

    expect(screen.queryByText('StaleProtocol')).not.toBeInTheDocument();
    expect(screen.queryByText('stale-pong')).not.toBeInTheDocument();
  });

  test('P1-6 & P2-2: proxy_rate_limit 失败显示可操作错误；空文本 2xx 失败连通性测试不渲染空白输出框', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT];
      if (cmd === 'proxy_rate_limit') throw new Error('401 invalid api key');
      if (cmd === 'models_fetch_all') {
        return [{ id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] }];
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: false,
          model: 'glm-5.3-flash',
          response: '',
          error: null,
          latency_ms: 88,
          ttft_ms: null,
          protocol: 'chat',
          region: 'cn',
        };
      }
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await flush();

    expect(screen.queryByText('正在同步协议列表...')).not.toBeInTheDocument();
    expect(screen.getByText(/协议同步失败/)).toBeInTheDocument();

    await openPickerAndSelect('glm-5.3-flash');
    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await flush();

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
      if (cmd === 'accounts_list') return [CN_ACCOUNT];
      if (cmd === 'proxy_rate_limit') {
        return { server: { protocols: ['OpenAI Chat'], maxBodyMb: 16 } };
      }
      if (cmd === 'models_fetch_all') {
        return [{ id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] }];
      }
      if (cmd === 'proxy_test_chat') {
        return {
          success: true,
          model: 'glm-5.3-flash',
          response: 'ok',
          latency_ms: 42,
          ttft_ms: 10,
          protocol: 'chat',
          region: 'cn',
        };
      }
      return null;
    });

    settings.cfg.port = 8787;
    await app.checkHealth();
    settings.cfg.port = 9123;

    render(OverviewView);
    await flush();

    expect(mockInvoke).toHaveBeenCalledWith('proxy_rate_limit', { port: 8787 });
    expect(screen.getByText('http://127.0.0.1:8787/v1')).toBeInTheDocument();
    expect(screen.getByText(/重启后生效.*9123/)).toBeInTheDocument();

    await openPickerAndSelect('glm-5.3-flash');
    await fireEvent.click(screen.getByRole('button', { name: /测试连通性/ }));
    await flush();
    expect(mockInvoke).toHaveBeenCalledWith('proxy_test_chat', {
      port: 8787,
      model: 'glm-5.3-flash',
      protocol: 'chat',
      region: 'cn',
    });
  });

  test('下拉菜单支持搜索过滤、Escape 关闭与清空已选模型', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'proxy_health') return { status: 'ok', runtime_mode: 'Direct Proxy' };
      if (cmd === 'accounts_list') return [CN_ACCOUNT];
      if (cmd === 'proxy_rate_limit') return { server: { protocols: ['OpenAI Chat'] } };
      if (cmd === 'models_fetch_all') {
        return [
          { id: 'glm-5.3-flash', name: 'GLM', credits: '0.06x', availability: 'available', tags: ['CodeBuddy'] },
          { id: 'deepseek-v4.1-flash', name: 'DeepSeek', credits: '0.1x', availability: 'available', tags: ['CodeBuddy'] },
        ];
      }
      return null;
    });

    await app.checkHealth();
    render(OverviewView);
    await flush();

    const trigger = screen.getByRole('button', { name: /探测模型/ });
    await fireEvent.click(trigger);
    await flush();

    const search = screen.getByLabelText(/搜索探测模型/);
    await fireEvent.input(search, { target: { value: 'deepseek' } });
    await flush();

    const listbox = screen.getByRole('listbox', { name: /选择要探测的模型/ });
    expect(within(listbox).queryByRole('option', { name: /glm-5.3-flash/ })).not.toBeInTheDocument();
    expect(within(listbox).getByRole('option', { name: /deepseek-v4.1-flash/ })).toBeInTheDocument();

    // Escape 关闭
    await fireEvent.keyDown(search, { key: 'Escape' });
    await flush();
    expect(screen.queryByRole('listbox', { name: /选择要探测的模型/ })).not.toBeInTheDocument();

    // 选中后再清空
    await openPickerAndSelect('deepseek-v4.1-flash');
    expect(trigger).toHaveTextContent('deepseek-v4.1-flash');
    await fireEvent.click(screen.getByRole('button', { name: /清空已选模型/ }));
    await flush();
    expect(trigger).toHaveTextContent('选择模型');
    expect(screen.getByRole('button', { name: /测试连通性/ })).toBeDisabled();
  });
});
