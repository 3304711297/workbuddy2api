#!/usr/bin/env node
/**
 * Zero-dependency OpenAI/Anthropic compatible model capability probe script.
 * Inspired by baiyea/workbuddy2api-ui (`scripts/probe_model_capabilities.py`, MIT).
 *
 * Usage:
 *   node scripts/probe-model-capabilities.mjs --model glm-5.3 [--base http://127.0.0.1:8787] [--key-env WORKBUDDY2API_KEY]
 */

import { parseArgs } from 'node:util';

const { values } = parseArgs({
  options: {
    base: { type: 'string', default: 'http://127.0.0.1:8787' },
    model: { type: 'string' },
    'key-env': { type: 'string', default: 'WORKBUDDY2API_KEY' },
    timeout: { type: 'string', default: '30000' },
  },
});

if (!values.model) {
  console.error('Usage: node scripts/probe-model-capabilities.mjs --model <model-id> [--base url] [--key-env ENV]');
  process.exit(2);
}

const base = values.base.replace(/\/+$/, '');
const apiKey = (process.env[values['key-env']] || '').trim();
const timeoutMs = Math.max(3000, Number(values.timeout) || 30000);
const headers = { 'Content-Type': 'application/json' };
if (apiKey) headers.Authorization = `Bearer ${apiKey}`;

async function postJson(path, body) {
  const t0 = Date.now();
  const resp = await fetch(`${base}${path}`, {
    method: 'POST',
    headers,
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await resp.text();
  return { status: resp.status, ok: resp.ok, ms: Date.now() - t0, text };
}

async function runProbe(name, body, check) {
  try {
    const res = await postJson('/v1/chat/completions', { model: values.model, max_tokens: 256, ...body });
    const pass = res.ok && check(res.text);
    return { probe: name, ok: pass, status: res.status, ms: res.ms, detail: pass ? 'ok' : res.text.slice(0, 160) };
  } catch (err) {
    return { probe: name, ok: false, status: 0, ms: 0, detail: String(err) };
  }
}

const results = [];
results.push(await runProbe(
  'text',
  { stream: false, messages: [{ role: 'user', content: 'Reply with exactly: OK' }] },
  (t) => t.includes('choices') && t.length > 10
));
results.push(await runProbe(
  'stream',
  { stream: true, messages: [{ role: 'user', content: 'Reply with OK' }] },
  (t) => t.includes('data:') && !t.includes('upstream_stream_interrupted')
));
results.push(await runProbe(
  'tools',
  {
    stream: false,
    messages: [{ role: 'user', content: 'Call ping tool with value 1.' }],
    tools: [{
      type: 'function',
      function: {
        name: 'ping',
        description: 'Return pong',
        parameters: { type: 'object', properties: { value: { type: 'number' } }, required: ['value'] },
      },
    }],
  },
  (t) => t.includes('tool_calls') && t.includes('ping')
));
results.push(await runProbe(
  'schema',
  {
    stream: false,
    messages: [{ role: 'user', content: 'Return JSON object {"ok": true}.' }],
    response_format: { type: 'json_object' },
  },
  (t) => {
    try {
      const content = JSON.parse(t).choices?.[0]?.message?.content || '';
      return JSON.parse(content).ok === true;
    } catch {
      return false;
    }
  }
));

console.log(JSON.stringify({ base, model: values.model, results }, null, 2));
if (results.some((r) => !r.ok)) process.exitCode = 1;
