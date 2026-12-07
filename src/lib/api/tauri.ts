import { openExternal as openExternalUrl } from '../domain/open-external';

interface TauriGlobal {
  core?: {
    invoke?: <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
  };
  shell?: {
    open?: (url: string) => Promise<void>;
  };
  event?: {
    listen?: <T>(name: string, cb: (event: { payload: T }) => void) => Promise<() => void>;
  };
  window?: {
    getCurrent?: () => {
      setBackgroundColor?: (color: { red: number; green: number; blue: number; alpha: number }) => Promise<void>;
    };
  };
}

function getTauri(): TauriGlobal | undefined {
  return (globalThis as unknown as { window?: { __TAURI__?: TauriGlobal } }).window?.__TAURI__;
}

export function isTauriEnv(): boolean {
  return typeof getTauri()?.core?.invoke === 'function';
}

export async function invokeTauri<T = unknown>(
  cmd: string,
  args: Record<string, unknown> = {}
): Promise<T> {
  const invoke = getTauri()?.core?.invoke;
  if (typeof invoke === 'function') {
    return await invoke<T>(cmd, args);
  }
  // 仅打印命令名：args 可能携带 api_key 等明文密钥，降级/dev 环境下不得落进控制台
  console.warn(`[Mock Invoke] ${cmd}`);
  throw new Error('未运行在 Tauri 运行时环境中');
}

export async function listenTauriEvent<T = unknown>(
  name: string,
  handler: (payload: T) => void
): Promise<() => void> {
  const listen = getTauri()?.event?.listen;
  if (typeof listen !== 'function') return () => {};
  try {
    return await listen<T>(name, (ev) => handler(ev.payload));
  } catch {
    return () => {};
  }
}

const NATIVE_BG = {
  dark: { red: 9, green: 11, blue: 15, alpha: 255 },
  light: { red: 246, green: 247, blue: 245, alpha: 255 },
};

export async function setWindowBackgroundColor(theme: 'dark' | 'light'): Promise<void> {
  try {
    const fn = getTauri()?.window?.getCurrent?.()?.setBackgroundColor;
    if (typeof fn === 'function') {
      await fn(NATIVE_BG[theme] ?? NATIVE_BG.dark);
    }
  } catch {
    // 静默降级：原生背景同步失败不得阻断主题切换
  }
}

export async function copyToClipboard(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    try {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      ta.remove();
      return ok;
    } catch {
      return false;
    }
  }
}

export { openExternalUrl as openExternal };
