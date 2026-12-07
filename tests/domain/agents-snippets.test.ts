import { describe, expect, test } from 'vitest';
import {
  buildClaudeSnippet,
  buildCodexSnippet,
  buildOverviewSnippets,
  patchHermesYamlApiKey,
} from '../../src/lib/domain/agents-snippets';

describe('agents-snippets 生成与密钥防展开', () => {
  test('含 $& / $$ 的 API Key 原样写入片段，不被 String.replace 展开', () => {
    const trickyKey = 'sk-$&-$$-literal';
    const overview = buildOverviewSnippets(9090, trickyKey);
    expect(overview.claudeCode).toContain('http://127.0.0.1:9090');
    expect(overview.claudeCode).toContain(`export ANTHROPIC_API_KEY="${trickyKey}"`);
    expect(overview.pythonOpenAi).toContain('http://127.0.0.1:9090/v1');
    expect(overview.pythonOpenAi).toContain(`api_key="${trickyKey}"`);

    const yaml = patchHermesYamlApiKey("provider: custom\napi_key: 'local'\nkey: \"local\"", trickyKey);
    expect(yaml).toContain(`api_key: '${trickyKey}'`);
    expect(yaml).toContain(`key: "${trickyKey}"`);
  });

  test('Codex CLI 引导包含 wire_api = "responses"、~/.codex/config.toml 与 /v1/responses', () => {
    const codex = buildCodexSnippet(8787, '');
    expect(codex.endpoint).toBe('http://127.0.0.1:8787/v1/responses');
    expect(codex.tomlSnippet).toContain('# ~/.codex/config.toml');
    expect(codex.tomlSnippet).toContain('wire_api = "responses"');
    expect(codex.apiKey).toBe('local');
  });

  test('Claude Code 引导包含 ANTHROPIC_BASE_URL 与 /v1/messages', () => {
    const claude = buildClaudeSnippet(8888, 'my-secret');
    expect(claude.endpoint).toBe('http://127.0.0.1:8888/v1/messages');
    expect(claude.bashCmd).toContain('export ANTHROPIC_BASE_URL="http://127.0.0.1:8888"');
    expect(claude.psCmd).toContain('$env:ANTHROPIC_API_KEY="my-secret"');
  });
});
