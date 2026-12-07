export interface ErrorOverlayEntry {
  message: string;
}

const MAX_DISPLAY_CHARS = 2000;
const TRUNCATED_SUFFIX = '...（内容过长已截断，完整信息见控制台）';

let current = $state<ErrorOverlayEntry | null>(null);
let listenersRegistered = false;

function formatReason(reason: unknown): string {
  if (reason instanceof Error) {
    return reason.stack ? `${reason.message}\n${reason.stack}` : reason.message || String(reason);
  }
  if (typeof reason === 'string') return reason;
  try {
    return JSON.stringify(reason, null, 2) ?? String(reason);
  } catch {
    return String(reason);
  }
}

function presentError(fullMessage: string): void {
  const full = String(fullMessage ?? '未知错误');
  console.error('[未捕获错误]', full);

  const display =
    full.length > MAX_DISPLAY_CHARS
      ? `${full.slice(0, MAX_DISPLAY_CHARS)}${TRUNCATED_SUFFIX}`
      : full;
  current = { message: display };
}

function ensureGlobalListeners(): void {
  if (listenersRegistered || typeof window === 'undefined') return;
  listenersRegistered = true;

  window.addEventListener('error', (event: ErrorEvent) => {
    const loc = event.filename
      ? `\n(${event.filename}:${event.lineno ?? 0}:${event.colno ?? 0})`
      : '';
    const detail =
      event.error instanceof Error
        ? `${event.message || event.error.message}\n${event.error.stack ?? ''}${loc}`
        : `${event.message || '未知脚本错误'}${loc}`;
    presentError(detail);
  });

  window.addEventListener('unhandledrejection', (event: PromiseRejectionEvent) => {
    const reasonText = formatReason(event.reason);
    presentError(`Promise 未处理异常: ${reasonText}`);
  });
}

ensureGlobalListeners();

export const errorOverlay = {
  get current(): ErrorOverlayEntry | null {
    return current;
  },

  dismiss(): void {
    current = null;
  },

  reload(): void {
    if (typeof window !== 'undefined') {
      window.location.reload();
    }
  },
};
