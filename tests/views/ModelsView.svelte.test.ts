import { beforeEach, describe, expect, test, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/svelte';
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

import ModelsView from '../../src/views/ModelsView.svelte';
import { app } from '../../src/lib/stores/app.svelte.ts';
import { settings } from '../../src/lib/stores/settings.svelte.ts';

describe('ModelsView', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockCopy.mockClear();
    settings.resetForTest();
    app.resetForTest();
  });

  test('支持模型 ID 复制、需授权标签筛选键盘可达、不提交 contextWindow 且 Hermes 为只读引导', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'models_fetch_all') {
        return [
          {
            id: 'glm-5.3-flash',
            name: 'GLM 5.3 Flash',
            credits: '0x',
            max_input_tokens: 1_048_576,
            max_output_tokens: 32768,
            supports_reasoning: true,
            can_disable_thinking: true,
            supported_efforts: ['none', 'low', 'medium', 'high'],
            default_effort: 'medium',
            description: 'fast',
            tags: ['双端', 'craft'],
            badges: [],
            efforts_source: 'api',
            availability: 'available',
          },
          {
            id: 'claude-opus-4.5',
            name: 'Claude Opus 4.5',
            credits: '3x',
            max_input_tokens: 200_000,
            max_output_tokens: 16384,
            supports_reasoning: true,
            can_disable_thinking: false,
            supported_efforts: ['low', 'medium', 'high'],
            default_effort: 'high',
            description: 'pro',
            tags: ['CodeBuddy'],
            badges: [],
            efforts_source: 'api',
            availability: 'unavailable',
          },
        ];
      }
      if (cmd === 'agent_detect') {
        return {
          hermes_installed: true,
          hermes_configured: true,
          hermes_config_path: 'C:/Users/demo/.hermes/config.yaml',
          hermes_proxy_base_url: 'http://127.0.0.1:8787/v1',
          zcode_installed: true,
          zcode_provider_registered: false,
          zcode_service_online: true,
          zcode_cli_path: 'zcode',
          zcode_v2_path: '',
        };
      }
      if (cmd === 'hermes_endpoint_guide') {
        return {
          installed: true,
          config_path: 'C:/Users/demo/.hermes/config.yaml',
          current_provider: 'custom',
          current_model: 'glm-5.3-flash',
          current_base_url: 'http://127.0.0.1:8787/v1',
          current_api_key_configured: true,
          target_base_url: 'http://127.0.0.1:8787/v1',
          target_api_key: 'local',
          target_model: 'glm-5.3-flash',
          yaml_snippet: 'model:\n  base_url: http://127.0.0.1:8787/v1\n  api_key: local',
          steps: ['打开配置文件', '保存并重启'],
        };
      }
      return {};
    });

    render(ModelsView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    // 不渲染内部技术标签 craft
    expect(screen.queryByText('craft')).not.toBeInTheDocument();

    // 验证行内默认思考强度展示为「默认 (跟随客户端)」，打开弹窗显示「默认（跟随客户端下发值）」与「🚫 关闭思考」并透传 null
    const defaultRowBtn = screen.getAllByRole('button', { name: '默认 (跟随客户端)' })[0];
    await fireEvent.click(defaultRowBtn);
    await tick();
    expect(screen.getByRole('option', { name: '默认（跟随客户端下发值）' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '🚫 关闭思考' })).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: '保存模型配置' }));
    await Promise.resolve();
    expect(mockInvoke).toHaveBeenCalledWith('model_save_config', {
      modelId: 'glm-5.3-flash',
      reasoningEffort: null,
    });
    await tick();

    // 点击模型 ID 原生 button 触发 copyToClipboard
    const copyBtn = document.querySelector('button.model-id-copy[data-copy-model="glm-5.3-flash"]') as HTMLButtonElement;
    expect(copyBtn).not.toBeNull();
    await fireEvent.click(copyBtn);
    expect(mockCopy).toHaveBeenCalledWith('glm-5.3-flash');

    // 打开标签筛选菜单并用键盘 Enter 选中「需授权」
    const tagTrigger = document.getElementById('btn-tag-filter')!;
    await fireEvent.click(tagTrigger);
    const needAuthItem = document.querySelector('[role="button"][data-tag="需授权"]') as HTMLElement;
    expect(needAuthItem).not.toBeNull();
    expect(needAuthItem.getAttribute('tabindex')).toBe('0');
    await fireEvent.keyDown(needAuthItem, { key: 'Enter' });
    await tick();

    expect(screen.queryByText('glm-5.3-flash')).not.toBeInTheDocument();
    expect(screen.getByText('claude-opus-4.5')).toBeInTheDocument();

    // 切换到 Agent 接入子视图：Hermes 严格只读手动引导，无一键配置或移除按钮
    await fireEvent.click(screen.getByRole('tab', { name: 'Agent 接入' }));
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getByText(/Hermes Agent/)).toBeInTheDocument();
    expect(screen.getByText(/Codex CLI/)).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /一键配置 Hermes/ })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /移除 Hermes/ })).not.toBeInTheDocument();

    // 切回模型矩阵：点击标签筛选按钮后焦点仍在按钮上时，按 Escape 应关闭菜单
    await fireEvent.click(screen.getByRole('tab', { name: '模型矩阵' }));
    await tick();
    const trigger = document.getElementById('btn-tag-filter')!;
    trigger.focus();
    await fireEvent.click(trigger);
    await tick();
    expect(document.querySelector('.tag-menu')).not.toBeNull();
    await fireEvent.keyDown(trigger, { key: 'Escape' });
    await tick();
    expect(document.querySelector('.tag-menu')).toBeNull();
  });

  test('models_fetch_all 渲染 国内版/国际版/双端 标签并区分国际版与双端样式', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'models_fetch_all') {
        return [
          {
            id: 'deepseek-v4.1-flash',
            name: 'DS Flash',
            credits: '0.1x',
            max_input_tokens: 1_000_000,
            max_output_tokens: 32768,
            supports_reasoning: true,
            can_disable_thinking: true,
            supported_efforts: ['low', 'high'],
            default_effort: 'high',
            description: 'dual',
            tags: ['双端'],
            badges: [],
            efforts_source: 'upstream',
            availability: 'available',
          },
          {
            id: 'deepseek-v4-pro',
            name: 'DS Pro CN',
            credits: '0.5x',
            max_input_tokens: 200_000,
            max_output_tokens: 16384,
            supports_reasoning: true,
            can_disable_thinking: true,
            supported_efforts: ['high'],
            default_effort: 'high',
            description: 'cn',
            tags: ['国内版'],
            badges: [],
            efforts_source: 'upstream',
            availability: 'available',
          },
          {
            id: 'gpt-6.3-astra',
            name: 'GPT Astra',
            credits: '1.0x',
            max_input_tokens: 400_000,
            max_output_tokens: 32768,
            supports_reasoning: true,
            can_disable_thinking: true,
            supported_efforts: ['high'],
            default_effort: 'high',
            description: 'intl',
            tags: ['国际版'],
            badges: [],
            efforts_source: 'upstream',
            availability: 'available',
          },
        ];
      }
      return {};
    });

    render(ModelsView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    expect(screen.getByText('双端')).toHaveClass('badge-ok');
    expect(screen.getByText('国际版')).toHaveClass('badge-accent');
    expect(screen.getByText('国内版')).toHaveClass('badge');

    const tagTrigger = document.getElementById('btn-tag-filter')!;
    await fireEvent.click(tagTrigger);
    const intlItem = document.querySelector('[role="button"][data-tag="国际版"]') as HTMLElement;
    expect(intlItem).not.toBeNull();
    await fireEvent.click(intlItem);
    await tick();

    expect(screen.getByText('gpt-6.3-astra')).toBeInTheDocument();
    expect(screen.queryByText('deepseek-v4-pro')).not.toBeInTheDocument();
    expect(screen.queryByText('deepseek-v4.1-flash')).not.toBeInTheDocument();
  });

  test('双端模型国内版与国际版计费倍率不同时并列展示两端倍率', async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === 'models_fetch_all') {
        return [
          {
            id: 'claude-sonnet-4.6',
            name: 'Claude Sonnet 4.6',
            credits: '0.8x',
            credits_cn: '0.8x',
            credits_intl: '1.6x',
            max_input_tokens: 200_000,
            max_output_tokens: 16384,
            supports_reasoning: true,
            can_disable_thinking: true,
            supported_efforts: ['high'],
            default_effort: 'high',
            description: 'dual diff credits',
            tags: ['双端'],
            tags_cn: ['国内版'],
            tags_intl: ['国际版'],
            badges: [],
            efforts_source: 'upstream',
            availability: 'available',
          },
        ];
      }
      return {};
    });

    render(ModelsView);
    await Promise.resolve();
    await Promise.resolve();
    await tick();

    const rows = document.querySelectorAll('.credits-region-row');
    expect(rows).toHaveLength(2);
    expect(rows[0].textContent).toContain('国内');
    expect(rows[0].textContent).toContain('0.8x');
    expect(rows[1].textContent).toContain('国际');
    expect(rows[1].textContent).toContain('1.6x');
  });
});
