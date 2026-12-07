import { beforeEach, describe, expect, test, vi } from 'vitest';
import { errorOverlay } from '../../src/lib/stores/error.svelte.ts';

describe('errorOverlay store', () => {
  beforeEach(() => {
    errorOverlay.dismiss();
  });

  test('模块加载即监听 window error 并截断超过 2000 字符的展示内容（控制台保留全量）', () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const longMsg = 'X'.repeat(2500);

    window.dispatchEvent(new ErrorEvent('error', { message: longMsg, filename: 'app.ts', lineno: 10 }));

    expect(errorOverlay.current).not.toBeNull();
    expect(errorOverlay.current!.message.length).toBeLessThan(2100);
    expect(errorOverlay.current!.message).toContain('内容过长已截断');
    expect(errSpy).toHaveBeenCalled();
    expect(String(errSpy.mock.calls[0][1])).toContain(longMsg);
  });

  test('捕获 unhandledrejection 并支持 dismiss 忽略', () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    const ev = new Event('unhandledrejection') as PromiseRejectionEvent;
    Object.defineProperty(ev, 'reason', { value: new Error('async boom') });
    window.dispatchEvent(ev);

    expect(errorOverlay.current?.message).toContain('async boom');
    errorOverlay.dismiss();
    expect(errorOverlay.current).toBeNull();
  });
});
