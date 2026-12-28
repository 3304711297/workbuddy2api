import { invokeTauri, isTauriEnv, listenTauriEvent } from '../api/tauri';
import type { AccountItem } from '../api/types';
import { createSeq } from '../domain/guards';
import { checkin } from './checkin.svelte.ts';
import { settings } from './settings.svelte.ts';
import { toast } from './toast.svelte.ts';
import { updateStore } from './update.svelte.ts';

export type Workspace = 'overview' | 'accounts' | 'models' | 'observability' | 'settings';
export type ModelsSub = 'matrix' | 'agents';
export type ObservabilitySub = 'usage' | 'logs' | 'debug';
export type SettingsSub = 'network' | 'security' | 'models' | 'logging';

const TAB_STORAGE_KEY = 'workbuddy2api.tab';
const ACTIVE_PORT_STORAGE_KEY = 'workbuddy2api.active_port';
const AUTO_CHECKIN_DATE_KEY = 'workbuddy2api.auto_checkin_date';
const HEALTH_POLL_INTERVAL_MS = 5000;
const POST_ACTION_HEALTH_DELAY_MS = 600;
const POST_ACTION_RETRY_DELAY_MS = 500;
const POST_ACTION_MAX_RETRIES = 6;
const STALE_SWITCH_TOAST = '检测到旧版内核，已切换到当前版本';

interface HealthPayload {
  status?: string;
  mode?: string;
  runtime_mode?: string;
  kernel?: string;
  version?: string;
  build_sha?: string;
}

interface KernelIdentity {
  kernel: string;
  version: string;
  build_sha: string;
}

let workspace = $state<Workspace>('overview');
let modelsSub = $state<ModelsSub>('matrix');
let observabilitySub = $state<ObservabilitySub>('usage');
let settingsSub = $state<SettingsSub>('network');
let oauthDrawerOpen = $state(false);

let running = $state(false);
let activePort = $state<number | null>(null);
let lifecyclePending = $state(false);
let awaitingPostActionHealth = $state(false);
let activeAccountName = $state('');
let lastHealthTime = $state('');
let runtimeModeLabel = $state('—');

const healthSeq = createSeq();
const accountNameSeq = createSeq();
const statusListeners = new Set<(nextRunning: boolean) => void>();

let healthPollTimer: ReturnType<typeof setInterval> | null = null;
let postActionHealthTimer: ReturnType<typeof setTimeout> | null = null;
let postActionGen = 0;
let bootAutoStartTimer: ReturnType<typeof setTimeout> | null = null;
let bootUpdateCheckTimer: ReturnType<typeof setTimeout> | null = null;
let unlistenProxyStatus: (() => void) | null = null;
let visibilityListener: (() => void) | null = null;
let pollInFlight = false;
let autoCheckinArmed = false;
let autoCheckinStarted = false;
let kernelIdentity: KernelIdentity | null = null;
let staleSwitchAttempted = false;
let staleSwitchToastPending = false;
let switchingStale = false;

function localDateKey(d: Date = new Date()): string {
  const p = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

function readAutoCheckinDate(): string | null {
  if (typeof localStorage === 'undefined') return null;
  try {
    return localStorage.getItem(AUTO_CHECKIN_DATE_KEY);
  } catch {
    return null;
  }
}

function markAutoCheckinDone(): void {
  if (typeof localStorage === 'undefined') return;
  try {
    localStorage.setItem(AUTO_CHECKIN_DATE_KEY, localDateKey());
  } catch {
    // 忽略存储失败：仅影响次日去重，不影响本次签到
  }
}

async function runAutoCheckinIfArmed(): Promise<void> {
  if (!autoCheckinArmed || autoCheckinStarted || !running || checkin.pending) return;
  if (!settings.cfg.auto_checkin_on_start || readAutoCheckinDate() === localDateKey()) {
    autoCheckinArmed = false;
    return;
  }
  // 未登录（0 账号）时静默跳过：不发 claim_all 请求，避免后端 503 弹出错误 Toast
  try {
    const accounts = await invokeTauri<AccountItem[]>('accounts_list', {});
    if (!Array.isArray(accounts) || accounts.length === 0) {
      autoCheckinStarted = true;
      return;
    }
  } catch {
    // 瞬时读取失败时不锁死 autoCheckinStarted，允许后续健康检查重试
    return;
  }
  if (!autoCheckinArmed || autoCheckinStarted || !running || checkin.pending) return;
  autoCheckinStarted = true;
  const port = activePort ?? (settings.cfg.port || 8787);
  const res = await checkin.claimAll(port, { auto: true });
  if (!res) return;
  // 至少有一个账号完成了签到状态处理才记为「今日已自动签到」；全部失败时允许下次启动重试
  const handled = (res.claimed ?? 0) + (res.already_claimed ?? 0) + (res.event_ended ?? 0);
  if (handled > 0) {
    markAutoCheckinDone();
  }
}

function setRunningState(next: boolean): void {
  if (running === next) return;
  running = next;
  if (!next) {
    activeAccountName = '';
    accountNameSeq.invalidate();
  }
  for (const listener of [...statusListeners]) {
    try {
      listener(next);
    } catch {
      // 忽略订阅者内部异常，防止影响其它状态更新
    }
  }
}

function formatNowTime(): string {
  const d = new Date();
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const ss = String(d.getSeconds()).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

function clearPostActionTimer(): void {
  if (postActionHealthTimer !== null) {
    clearTimeout(postActionHealthTimer);
    postActionHealthTimer = null;
  }
}

function clearBootTimers(): void {
  if (bootAutoStartTimer !== null) {
    clearTimeout(bootAutoStartTimer);
    bootAutoStartTimer = null;
  }
  if (bootUpdateCheckTimer !== null) {
    clearTimeout(bootUpdateCheckTimer);
    bootUpdateCheckTimer = null;
  }
}

function serializeCurrentTab(): string {
  if (workspace === 'overview') return 'overview';
  if (workspace === 'models') return modelsSub === 'agents' ? 'agents' : 'models';
  if (workspace === 'observability') return observabilitySub;
  return workspace;
}

function persistTabToStorage(): void {
  if (typeof sessionStorage === 'undefined') return;
  try {
    sessionStorage.setItem(TAB_STORAGE_KEY, serializeCurrentTab());
  } catch {
    // ignore sessionStorage failures
  }
}

async function refreshActiveAccountName(): Promise<void> {
  const seq = accountNameSeq.next();
  try {
    const accounts = await invokeTauri<AccountItem[]>('accounts_list', {});
    if (!accountNameSeq.isCurrent(seq) || !running) return;
    const active = Array.isArray(accounts) ? accounts.find((a) => a.is_active) : undefined;
    activeAccountName = active ? active.nickname || active.phone_number || active.uid : '';
  } catch {
    // 账号刷新失败不破坏健康状态
  }
}

function readStoredActivePort(): number | null {
  if (typeof localStorage === 'undefined') return null;
  try {
    const raw = localStorage.getItem(ACTIVE_PORT_STORAGE_KEY);
    if (!raw) return null;
    const n = Number(raw);
    return Number.isInteger(n) && n >= 1024 && n <= 65535 ? n : null;
  } catch {
    return null;
  }
}

function writeStoredActivePort(port: number | null): void {
  if (typeof localStorage === 'undefined') return;
  try {
    if (port === null) {
      localStorage.removeItem(ACTIVE_PORT_STORAGE_KEY);
    } else {
      localStorage.setItem(ACTIVE_PORT_STORAGE_KEY, String(port));
    }
  } catch {
    // ignore storage failures
  }
}

function parseHealthyStatus(res: { status?: string } | null | undefined): boolean {
  return Boolean(res) && res?.status === 'ok';
}

function isValidKernelIdentity(v: unknown): v is KernelIdentity {
  if (!v || typeof v !== 'object') return false;
  const o = v as Record<string, unknown>;
  return (
    typeof o.kernel === 'string' &&
    o.kernel.length > 0 &&
    typeof o.version === 'string' &&
    o.version.length > 0 &&
    typeof o.build_sha === 'string' &&
    o.build_sha.length > 0
  );
}

async function loadKernelIdentity(): Promise<KernelIdentity | null> {
  if (kernelIdentity) return kernelIdentity;
  try {
    const res = await invokeTauri<unknown>('proxy_kernel_identity', {});
    if (isValidKernelIdentity(res)) {
      kernelIdentity = res;
    }
  } catch {
    // 拿不到当前构建身份时不做陈旧判定（宁可漏判，不误判为陈旧）
  }
  return kernelIdentity;
}

function isStaleKernel(res: HealthPayload, expected: KernelIdentity | null): boolean {
  if (!expected) return false;
  return (
    res.kernel !== expected.kernel ||
    res.version !== expected.version ||
    res.build_sha !== expected.build_sha
  );
}

function applyHealthyResult(res: HealthPayload, listeningPort: number): true {
  awaitingPostActionHealth = false;
  activePort = listeningPort;
  writeStoredActivePort(listeningPort);
  setRunningState(true);
  runtimeModeLabel = res?.runtime_mode || res?.mode || 'Direct Proxy';
  lastHealthTime = formatNowTime();
  if (staleSwitchToastPending) {
    staleSwitchToastPending = false;
    toast.push(STALE_SWITCH_TOAST, 'success');
  }
  void refreshActiveAccountName();
  void runAutoCheckinIfArmed();
  return true;
}

/// 端口有响应但身份缺失/不匹配：判定为陈旧后端，绝不谎报「运行中」。
/// 每个 GUI 会话只自动清理并切换一次，避免异常情况下反复重启。
function handleStaleKernel(listeningPort: number): false {
  setRunningState(false);
  runtimeModeLabel = '—';
  if (!staleSwitchAttempted && !lifecyclePending) {
    activePort = null;
    writeStoredActivePort(null);
    staleSwitchAttempted = true;
    void switchStaleBackend(listeningPort);
    return false;
  }
  // 自动切换后仍命中陈旧身份：立刻解锁等待状态并如实报错，不再静默卡死
  if (staleSwitchAttempted && staleSwitchToastPending) {
    staleSwitchToastPending = false;
    awaitingPostActionHealth = false;
    clearPostActionTimer();
    postActionGen += 1;
    toast.push('检测到旧版内核，自动切换后版本仍不一致，请确认配套边车二进制后重启服务', 'error');
  }
  return false;
}

async function switchStaleBackend(stalePort: number): Promise<void> {
  clearPostActionTimer();
  postActionGen += 1;
  const gen = postActionGen;
  healthSeq.invalidate();
  lifecyclePending = true;
  awaitingPostActionHealth = true;
  staleSwitchToastPending = true;
  switchingStale = true;
  let handoffToPostAction = false;
  const configuredPort = settings.cfg.port || 8787;
  try {
    if (stalePort !== configuredPort) {
      try {
        await invokeTauri('proxy_stop', { port: stalePort });
      } catch {
        // 旧端口清理失败不阻断：随后 proxy_start 的报错会如实呈现
      }
    }
    if (gen !== postActionGen) return;
    const msg = await invokeTauri<string>('proxy_start', {
      port: settings.cfg.port,
      desensitize: settings.cfg.desensitize,
    });
    if (gen !== postActionGen) return;
    const raw = String(msg ?? '');
    if (raw.includes('already-running')) {
      postActionGen += 1;
      toast.push('检测到旧版内核，但自动切换未生效，请手动重启反代服务', 'error');
      return;
    }
    const startedMatch = raw.match(/started\(port\s+(\d+)\)/);
    const startedPort = startedMatch ? Number(startedMatch[1]) : configuredPort;
    if (Number.isInteger(startedPort)) {
      activePort = startedPort;
      writeStoredActivePort(startedPort);
    }
    handoffToPostAction = true;
    schedulePostActionHealth(POST_ACTION_HEALTH_DELAY_MS, POST_ACTION_MAX_RETRIES);
  } catch (err) {
    if (gen === postActionGen) {
      toast.push(`检测到旧版内核，自动切换失败: ${String(err)}`, 'error');
    }
  } finally {
    switchingStale = false;
    lifecyclePending = false;
    if (!handoffToPostAction) {
      awaitingPostActionHealth = false;
      staleSwitchToastPending = false;
    }
  }
}

async function runHealthCheck(preserveAwaitingOnFailure = false): Promise<boolean> {
  const seq = healthSeq.next();
  const configuredPort = settings.cfg.port || 8787;
  try {
    const res = await invokeTauri<HealthPayload>('proxy_health', { port: configuredPort });
    if (!healthSeq.isCurrent(seq)) return running;

    if (parseHealthyStatus(res)) {
      const expected = await loadKernelIdentity();
      if (!healthSeq.isCurrent(seq)) return running;
      if (isStaleKernel(res, expected)) {
        return handleStaleKernel(configuredPort);
      }
      return applyHealthyResult(res, configuredPort);
    }
  } catch {
    if (!healthSeq.isCurrent(seq)) return running;
  }

  // 配置端口未就绪时，回查此前已确认在线（或持久化保留）的运行端口，避免改端口未重启/WebView重建后误判离线
  const fallbackPort = activePort ?? readStoredActivePort();
  if (fallbackPort !== null && fallbackPort !== configuredPort) {
    try {
      const fallbackRes = await invokeTauri<HealthPayload>('proxy_health', { port: fallbackPort });
      if (!healthSeq.isCurrent(seq)) return running;

      if (parseHealthyStatus(fallbackRes)) {
        const expected = await loadKernelIdentity();
        if (!healthSeq.isCurrent(seq)) return running;
        if (isStaleKernel(fallbackRes, expected)) {
          return handleStaleKernel(fallbackPort);
        }
        return applyHealthyResult(fallbackRes, fallbackPort);
      }
    } catch {
      if (!healthSeq.isCurrent(seq)) return running;
    }
  }

  if (!preserveAwaitingOnFailure) {
    awaitingPostActionHealth = false;
  }
  activePort = null;
  setRunningState(false);
  runtimeModeLabel = '—';
  return false;
}

function schedulePostActionHealth(delayMs: number, retriesLeft: number): void {
  clearPostActionTimer();
  const gen = postActionGen;
  postActionHealthTimer = setTimeout(() => {
    postActionHealthTimer = null;
    if (gen !== postActionGen) return;
    void runHealthCheck(retriesLeft > 0).then((ok) => {
      if (gen !== postActionGen) return;
      if (ok) {
        awaitingPostActionHealth = false;
        return;
      }
      if (retriesLeft > 0) {
        schedulePostActionHealth(POST_ACTION_RETRY_DELAY_MS, retriesLeft - 1);
      } else {
        awaitingPostActionHealth = false;
      }
    });
  }, delayMs);
}

export const app = {
  get workspace(): Workspace {
    return workspace;
  },

  get modelsSub(): ModelsSub {
    return modelsSub;
  },

  get observabilitySub(): ObservabilitySub {
    return observabilitySub;
  },

  get settingsSub(): SettingsSub {
    return settingsSub;
  },

  get oauthDrawerOpen(): boolean {
    return oauthDrawerOpen;
  },

  get running(): boolean {
    return running;
  },

  get lifecyclePending(): boolean {
    return lifecyclePending;
  },

  get awaitingPostActionHealth(): boolean {
    return awaitingPostActionHealth;
  },

  get activeAccountName(): string {
    return activeAccountName;
  },

  get lastHealthTime(): string {
    return lastHealthTime;
  },

  get runtimeModeLabel(): string {
    return runtimeModeLabel;
  },

  get canStart(): boolean {
    return !running && !lifecyclePending && !awaitingPostActionHealth;
  },

  get canStop(): boolean {
    return running && !lifecyclePending;
  },

  get canRestart(): boolean {
    return running && !lifecyclePending;
  },

  get activePort(): number | null {
    return activePort;
  },

  get effectivePort(): number {
    return activePort ?? (settings.cfg.port || 8787);
  },

  get portPendingRestart(): boolean {
    return running && activePort !== null && activePort !== (settings.cfg.port || 8787);
  },

  onServiceStatusChange(fn: (nextRunning: boolean) => void): () => void {
    statusListeners.add(fn);
    return () => {
      statusListeners.delete(fn);
    };
  },

  setOAuthDrawerOpen(open: boolean): void {
    oauthDrawerOpen = open;
    if (open && workspace !== 'accounts') {
      workspace = 'accounts';
      persistTabToStorage();
    }
  },

  setWorkspace(ws: Workspace, sub?: ModelsSub | ObservabilitySub | SettingsSub): void {
    workspace = ws;
    if (ws === 'models' && (sub === 'matrix' || sub === 'agents')) {
      modelsSub = sub;
    } else if (ws === 'observability' && (sub === 'usage' || sub === 'logs' || sub === 'debug')) {
      observabilitySub = sub;
    } else if (ws === 'settings' && (sub === 'network' || sub === 'security' || sub === 'models' || sub === 'logging')) {
      settingsSub = sub;
    }
    if (ws !== 'accounts') {
      oauthDrawerOpen = false;
    }
    persistTabToStorage();
  },

  restoreWorkspaceFromStorage(): void {
    if (typeof sessionStorage === 'undefined') return;
    let raw: string | null = null;
    try {
      raw = sessionStorage.getItem(TAB_STORAGE_KEY);
    } catch {
      raw = null;
    }
    if (!raw) return;

    oauthDrawerOpen = false;
    switch (raw) {
      case 'overview':
      case 'dashboard':
        workspace = 'overview';
        break;
      case 'accounts':
        workspace = 'accounts';
        break;
      case 'oauth':
        workspace = 'accounts';
        oauthDrawerOpen = true;
        break;
      case 'models':
      case 'matrix':
        workspace = 'models';
        modelsSub = 'matrix';
        break;
      case 'agents':
        workspace = 'models';
        modelsSub = 'agents';
        break;
      case 'observability':
      case 'usage':
        workspace = 'observability';
        observabilitySub = 'usage';
        break;
      case 'logs':
        workspace = 'observability';
        observabilitySub = 'logs';
        break;
      case 'debug':
        workspace = 'observability';
        observabilitySub = 'debug';
        break;
      case 'settings':
        workspace = 'settings';
        break;
      default:
        workspace = 'overview';
    }
  },

  async checkHealth(): Promise<boolean> {
    return runHealthCheck(false);
  },

  async startProxy(): Promise<void> {
    if (lifecyclePending || running) return;
    clearPostActionTimer();
    postActionGen += 1;
    healthSeq.invalidate();
    staleSwitchToastPending = false;
    lifecyclePending = true;
    awaitingPostActionHealth = true;

    try {
      const msg = await invokeTauri<string>('proxy_start', {
        port: settings.cfg.port,
        desensitize: settings.cfg.desensitize,
      });
      lifecyclePending = false;
      const raw = String(msg ?? '');
      const alreadyRunning = raw.includes('already-running');
      const configuredPort = settings.cfg.port || 8787;
      if (!alreadyRunning) {
        const startedMatch = raw.match(/started\(port\s+(\d+)\)/);
        const startedPort = startedMatch ? Number(startedMatch[1]) : configuredPort;
        if (Number.isInteger(startedPort)) {
          activePort = startedPort;
          writeStoredActivePort(startedPort);
        }
        toast.push(`反代服务已启动 (:${settings.cfg.port})`, 'success');
      } else {
        // 新版 Rust 会随 ProxyHandle 返回真实运行端口；仅当回显端口与请求端口一致时，才用已知/持久化端口兜底
        const portMatch = raw.match(/already-running\(port\s+(\d+)\)/);
        const reportedPort = portMatch ? Number(portMatch[1]) : null;
        const authoritativePort =
          reportedPort !== null && Number.isInteger(reportedPort) && reportedPort !== configuredPort
            ? reportedPort
            : null;
        const knownPort = authoritativePort ?? activePort ?? readStoredActivePort();
        if (knownPort !== null && knownPort !== configuredPort) {
          activePort = knownPort;
          writeStoredActivePort(knownPort);
          toast.push(
            `反代服务仍在旧端口 :${knownPort} 运行，请点击「重启」或「停止」后再切换至 :${configuredPort}`,
            'info'
          );
        } else {
          toast.push('反代服务已在运行', 'info');
        }
      }
      schedulePostActionHealth(POST_ACTION_HEALTH_DELAY_MS, POST_ACTION_MAX_RETRIES);
    } catch (err) {
      lifecyclePending = false;
      awaitingPostActionHealth = false;
      postActionGen += 1;
      toast.push(`启动反代服务失败: ${String(err)}`, 'error');
    }
  },

  async stopProxy(): Promise<void> {
    if (lifecyclePending) return;
    clearPostActionTimer();
    postActionGen += 1;
    healthSeq.invalidate();
    staleSwitchToastPending = false;
    lifecyclePending = true;

    try {
      const stopPort = activePort ?? readStoredActivePort() ?? (settings.cfg.port || 8787);
      await invokeTauri('proxy_stop', { port: stopPort });
      healthSeq.invalidate();
      accountNameSeq.invalidate();
      awaitingPostActionHealth = false;
      activePort = null;
      writeStoredActivePort(null);
      setRunningState(false);
      runtimeModeLabel = '—';
      toast.push('反代服务已停止', 'info');
    } catch (err) {
      toast.push(`停止反代服务失败: ${String(err)}`, 'error');
    } finally {
      lifecyclePending = false;
    }
  },

  async restartProxy(): Promise<void> {
    if (lifecyclePending || !running) return;
    clearPostActionTimer();
    postActionGen += 1;
    healthSeq.invalidate();
    staleSwitchToastPending = false;
    lifecyclePending = true;
    awaitingPostActionHealth = true;

    try {
      const stopPort = activePort ?? readStoredActivePort();
      const msg = await invokeTauri<string>('proxy_restart', {
        port: settings.cfg.port,
        desensitize: settings.cfg.desensitize,
        stopPort: stopPort ?? undefined,
      });
      const raw = String(msg ?? '');
      if (raw.includes('already-running')) {
        // Rust 在此分支同样回显请求端口；保留先前已确认的 activePort / 持久化端口供健康检查回查
        activePort = activePort ?? readStoredActivePort();
        lifecyclePending = false;
        awaitingPostActionHealth = false;
        postActionGen += 1;
        toast.push('旧反代进程未能停止，重启未生效（可先点击「停止」后再启动）', 'error');
        return;
      }
      activePort = null;
      writeStoredActivePort(null);
      lifecyclePending = false;
      toast.push('正在重启反代服务...', 'info');
      schedulePostActionHealth(POST_ACTION_HEALTH_DELAY_MS, POST_ACTION_MAX_RETRIES);
    } catch (err) {
      lifecyclePending = false;
      awaitingPostActionHealth = false;
      postActionGen += 1;
      toast.push(`重启反代服务失败: ${String(err)}`, 'error');
    }
  },

  startPolling(): void {
    const startTimer = () => {
      if (healthPollTimer !== null) return;
      healthPollTimer = setInterval(() => {
        if (pollInFlight || lifecyclePending || awaitingPostActionHealth) return;
        pollInFlight = true;
        void this.checkHealth().finally(() => {
          pollInFlight = false;
        });
      }, HEALTH_POLL_INTERVAL_MS);
    };

    if (typeof document !== 'undefined' && typeof document.hidden === 'boolean' && !visibilityListener) {
      visibilityListener = () => {
        if (document.hidden) {
          if (healthPollTimer !== null) {
            clearInterval(healthPollTimer);
            healthPollTimer = null;
          }
        } else {
          if (!lifecyclePending && !awaitingPostActionHealth) {
            void this.checkHealth();
          }
          startTimer();
        }
      };
      document.addEventListener('visibilitychange', visibilityListener);
    }

    if (typeof document === 'undefined' || !document.hidden) {
      startTimer();
    }
  },

  stopPolling(): void {
    clearBootTimers();
    clearPostActionTimer();
    postActionGen += 1;
    if (healthPollTimer !== null) {
      clearInterval(healthPollTimer);
      healthPollTimer = null;
    }
    if (visibilityListener && typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', visibilityListener);
      visibilityListener = null;
    }
    pollInFlight = false;
    if (unlistenProxyStatus) {
      unlistenProxyStatus();
      unlistenProxyStatus = null;
    }
  },

  async boot(): Promise<void> {
    this.restoreWorkspaceFromStorage();

    if (isTauriEnv() && !unlistenProxyStatus) {
      try {
        unlistenProxyStatus = await listenTauriEvent<{ running?: boolean }>(
          'proxy-status-changed',
          (payload) => {
            if (payload && typeof payload.running === 'boolean') {
              if (payload.running) {
                if (!lifecyclePending && !awaitingPostActionHealth) {
                  if (running) {
                    void this.checkHealth();
                  } else {
                    postActionGen += 1;
                    awaitingPostActionHealth = true;
                    schedulePostActionHealth(POST_ACTION_HEALTH_DELAY_MS, POST_ACTION_MAX_RETRIES);
                  }
                }
              } else {
                // switchStaleBackend 调用 proxy_stop 清理旧端口时会收到 running:false，
                // 不得递增 postActionGen 打断自身的 proxy_start 切换序列。
                if (switchingStale) {
                  setRunningState(false);
                  runtimeModeLabel = '—';
                  return;
                }
                postActionGen += 1;
                clearPostActionTimer();
                healthSeq.invalidate();
                awaitingPostActionHealth = false;
                activePort = null;
                writeStoredActivePort(null);
                setRunningState(false);
                runtimeModeLabel = '—';
              }
            }
          }
        );
      } catch {
        unlistenProxyStatus = null;
      }
    }

    const [isInitialStartup] = await Promise.all([
      invokeTauri<boolean>('claim_initial_startup', {}).catch(() => false),
      settings.load(),
    ]);

    if (
      isInitialStartup &&
      settings.cfg.auto_checkin_on_start &&
      readAutoCheckinDate() !== localDateKey()
    ) {
      autoCheckinArmed = true;
    }

    await this.checkHealth();
    await updateStore.resumeInFlight();

    if (isInitialStartup) {
      if (settings.cfg.auto_start_proxy && !running && !lifecyclePending) {
        bootAutoStartTimer = setTimeout(() => {
          bootAutoStartTimer = null;
          if (!running && !lifecyclePending) {
            void this.startProxy();
          }
        }, 800);
      }

      bootUpdateCheckTimer = setTimeout(() => {
        bootUpdateCheckTimer = null;
        void updateStore.check({ silent: true });
      }, 1500);
    }

    this.startPolling();
  },

  resetForTest(): void {
    this.stopPolling();
    healthSeq.invalidate();
    accountNameSeq.invalidate();
    statusListeners.clear();
    workspace = 'overview';
    modelsSub = 'matrix';
    observabilitySub = 'usage';
    settingsSub = 'network';
    oauthDrawerOpen = false;
    running = false;
    activePort = null;
    writeStoredActivePort(null);
    lifecyclePending = false;
    awaitingPostActionHealth = false;
    activeAccountName = '';
    lastHealthTime = '';
    runtimeModeLabel = '—';
    autoCheckinArmed = false;
    autoCheckinStarted = false;
    kernelIdentity = null;
    staleSwitchAttempted = false;
    staleSwitchToastPending = false;
    switchingStale = false;
  },
};
