import { describe, expect, test, vi } from 'vitest';
import { openExternal } from '../../src/lib/domain/open-external';

describe('openExternal', () => {
  test('拒绝空串与非法 URL 格式', async () => {
    const blocked = vi.fn();
    expect(await openExternal('', { onBlocked: blocked })).toBe(false);
    expect(await openExternal('not a url', { onBlocked: blocked })).toBe(false);
    expect(blocked).toHaveBeenCalledTimes(1);
  });

  test('拒绝 javascript: / file: / data: 等危险协议且不触发打开', async () => {
    const shellOpen = vi.fn();
    const winOpen = vi.fn();
    (window as unknown as { __TAURI__: unknown }).__TAURI__ = {
      shell: { open: shellOpen },
    };
    window.open = winOpen;

    for (const bad of [
      'javascript:alert(1)',
      'file:///C:/Windows/System32/calc.exe',
      'data:text/html,<script>alert(1)</script>',
    ]) {
      const blocked = vi.fn();
      expect(await openExternal(bad, { onBlocked: blocked })).toBe(false);
      expect(blocked).toHaveBeenCalledTimes(1);
    }
    expect(shellOpen).not.toHaveBeenCalled();
    expect(winOpen).not.toHaveBeenCalled();
  });

  test('放行 https: 并优先调用 Tauri shell.open', async () => {
    const shellOpen = vi.fn().mockResolvedValue(undefined);
    (window as unknown as { __TAURI__: unknown }).__TAURI__ = {
      shell: { open: shellOpen },
    };
    expect(await openExternal('https://copilot.tencent.com/login')).toBe(true);
    expect(shellOpen).toHaveBeenCalledWith('https://copilot.tencent.com/login');
  });

  test('非 Tauri 环境回退 window.open 且携带 noopener,noreferrer', async () => {
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
    const winOpen = vi.fn();
    window.open = winOpen;

    expect(await openExternal('http://127.0.0.1:8787/health')).toBe(true);
    expect(winOpen).toHaveBeenCalledWith(
      'http://127.0.0.1:8787/health',
      '_blank',
      'noopener,noreferrer'
    );
  });
});
