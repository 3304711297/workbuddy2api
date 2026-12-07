export interface OpenExternalOptions {
  onBlocked?: (message: string) => void;
}

/**
 * 仅允许打开 http/https 链接，拦截 javascript:/file:/data: 等协议，
 * 并通过 noopener,noreferrer 阻断反向窗口操纵。
 */
export async function openExternal(
  url: string,
  options: OpenExternalOptions = {}
): Promise<boolean> {
  if (!url) {
    return false;
  }

  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    options.onBlocked?.('链接格式无效，已阻止打开');
    return false;
  }

  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    options.onBlocked?.(`已阻止打开非 http(s) 链接（${parsed.protocol}），请勿信任该来源`);
    return false;
  }

  try {
    const tauriShellOpen = (
      globalThis as unknown as {
        window?: { __TAURI__?: { shell?: { open?: (target: string) => Promise<void> } } };
      }
    ).window?.__TAURI__?.shell?.open;
    if (typeof tauriShellOpen === 'function') {
      await tauriShellOpen(parsed.href);
      return true;
    }
  } catch (e) {
    console.warn('Tauri shell.open failed:', e);
  }

  window.open(parsed.href, '_blank', 'noopener,noreferrer');
  return true;
}
