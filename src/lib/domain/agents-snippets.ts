export function effectiveApiKey(apiKey: string): string {
  return (apiKey || '').trim() || 'local';
}

export function buildOverviewSnippets(port: number, apiKey: string) {
  const p = port || 8787;
  const key = effectiveApiKey(apiKey);
  const claudeCode = [
    '# Linux / macOS / Git Bash',
    `export ANTHROPIC_BASE_URL="http://127.0.0.1:${p}"`,
    `export ANTHROPIC_API_KEY="${key}"`,
    'claude --model deepseek-v4.1-flash',
    '',
    '# PowerShell',
    `$env:ANTHROPIC_BASE_URL="http://127.0.0.1:${p}"; $env:ANTHROPIC_API_KEY="${key}"; claude --model deepseek-v4.1-flash`,
  ].join('\n');

  const pythonOpenAi = [
    'from openai import OpenAI',
    '',
    'client = OpenAI(',
    `    base_url="http://127.0.0.1:${p}/v1",`,
    `    api_key="${key}"`,
    ')',
    '',
    'response = client.chat.completions.create(',
    '    model="glm-5.3-flash",',
    '    messages=[{"role": "user", "content": "你好，请写一段快速排序。"}],',
    ')',
    'print(response.choices[0].message.content)',
  ].join('\n');

  return { claudeCode, pythonOpenAi };
}

export function buildClaudeSnippet(port: number, apiKey: string) {
  const baseUrl = `http://127.0.0.1:${port || 8787}`;
  const key = effectiveApiKey(apiKey);
  return {
    baseUrl,
    apiKey: key,
    endpoint: `${baseUrl}/v1/messages`,
    model: 'deepseek-v4.1-flash',
    bashCmd: `export ANTHROPIC_BASE_URL="${baseUrl}"\nexport ANTHROPIC_API_KEY="${key}"\nclaude --model deepseek-v4.1-flash`,
    psCmd: `$env:ANTHROPIC_BASE_URL="${baseUrl}"; $env:ANTHROPIC_API_KEY="${key}"; claude --model deepseek-v4.1-flash`,
  };
}

export function buildCodexSnippet(port: number, apiKey: string) {
  const baseUrl = `http://127.0.0.1:${port || 8787}/v1`;
  const key = effectiveApiKey(apiKey);
  const tomlSnippet = [
    '# ~/.codex/config.toml',
    'model = "deepseek-v4.1-flash"',
    'model_provider = "workbuddy"',
    '',
    '[model_providers.workbuddy]',
    `base_url = "${baseUrl}"`,
    'env_key = "WORKBUDDY_API_KEY"',
    'wire_api = "responses"',
  ].join('\n');
  return {
    baseUrl,
    endpoint: `${baseUrl}/responses`,
    envKey: 'WORKBUDDY_API_KEY',
    apiKey: key,
    model: 'deepseek-v4.1-flash',
    tomlSnippet,
    bashCmd: `export WORKBUDDY_API_KEY="${key}"\ncodex`,
    psCmd: `$env:WORKBUDDY_API_KEY="${key}"; codex`,
  };
}

/** 用函数替换确保含 $& / $$ 的密钥不会触发正则展开。 */
export function patchHermesYamlApiKey(yamlSnippet: string, apiKey: string): string {
  const key = effectiveApiKey(apiKey);
  return (yamlSnippet || '')
    .replace(/api_key:\s*['"]?local['"]?/gi, () => `api_key: '${key}'`)
    .replace(/"local"/g, () => (key === 'local' ? '"local"' : `"${key}"`));
}
