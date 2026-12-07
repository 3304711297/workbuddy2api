import { invokeTauri } from '../api/tauri';
import type { AppUpdateInfo, AppUpdateState } from '../api/types';
import { buildCommitChangelog, totalItems, type CommitGroup } from '../domain/commit-changelog';
import { createSeq } from '../domain/guards';
import { ACTIVE_RESUME_PHASES, FAILURE_HINTS } from '../domain/update';

export type UpdateModalView = 'status' | 'available' | 'applying';

export interface UpdateStatusState {
  tone: 'info' | 'ok' | 'warn' | 'err';
  title: string;
  detail: string;
  releaseUrl?: string | null;
}

export interface UpdateApplyingState {
  phase: string;
  title: string;
  message: string;
  log: string;
  hint: string;
  finished: boolean;
  success: boolean;
}

const PHASE_TITLES: Record<string, string> = {
  'handoff-ready': '正在交接更新进程...',
  preparing: '正在准备更新...',
  fetching: '正在拉取远端更新...',
  merging: '正在合并提交...',
  deps: '正在同步依赖...',
  frontend: '正在构建前端资源...',
  building: '正在编译应用...',
  verifying: '正在校验构建产物...',
  restarting: '正在重启新版应用...',
  'rolling-back': '正在自动回滚...',
};

const INITIAL_STATUS_STATE: UpdateStatusState = {
  tone: 'info',
  title: '准备检查更新',
  detail: '',
  releaseUrl: null,
};

const INITIAL_APPLYING_STATE: UpdateApplyingState = {
  phase: 'preparing',
  title: '正在更新...',
  message: '正在准备更新...',
  log: '',
  hint: '',
  finished: false,
  success: false,
};

let modalOpen = $state(false);
let view = $state<UpdateModalView>('status');
let entryDotVisible = $state(false);
let entryText = $state('检查更新');
let entryTitle = $state('检查更新');
let info = $state<AppUpdateInfo | null>(null);
let statusState = $state<UpdateStatusState>({ ...INITIAL_STATUS_STATE });
let applyingState = $state<UpdateApplyingState>({ ...INITIAL_APPLYING_STATE });

const checkSeq = createSeq();
const pollSeq = createSeq();
let pollTimer: ReturnType<typeof setTimeout> | null = null;

function clearPollTimer(): void {
  if (pollTimer !== null) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
}

function stopPolling(): void {
  pollSeq.invalidate();
  clearPollTimer();
}

function applyPhaseState(state: AppUpdateState): void {
  const phase = state.phase || 'preparing';
  applyingState.phase = phase;

  if (phase === 'done') {
    applyingState.title = '更新完成';
    applyingState.message = state.message || '应用已成功更新';
    applyingState.hint = '';
    applyingState.finished = true;
    applyingState.success = true;
    stopPolling();
    return;
  }

  if (phase === 'failed' || phase === 'rolled-back') {
    const kind = state.failure_kind || 'unknown';
    applyingState.title = phase === 'rolled-back' ? '更新失败（已自动回滚）' : '更新失败';
    applyingState.message = state.message || '更新未能完成';
    applyingState.hint = FAILURE_HINTS[kind] ?? FAILURE_HINTS.unknown;
    if (state.detail) {
      applyingState.log = state.detail;
    }
    applyingState.finished = true;
    applyingState.success = false;
    stopPolling();
    return;
  }

  applyingState.title = PHASE_TITLES[phase] ?? '正在更新...';
  applyingState.message = state.message || applyingState.title;
  applyingState.hint = '';
  applyingState.finished = false;
  applyingState.success = false;
}

function scheduleNextPoll(gen: number): void {
  clearPollTimer();
  pollTimer = setTimeout(() => {
    void pollOnce(gen);
  }, 1000);
}

async function pollOnce(gen: number): Promise<void> {
  if (!pollSeq.isCurrent(gen)) return;

  try {
    const state = await invokeTauri<AppUpdateState | null>('app_update_state', {});
    if (!pollSeq.isCurrent(gen)) return;

    if (state) {
      applyPhaseState(state);
    }
    if (pollSeq.isCurrent(gen) && !applyingState.finished) {
      scheduleNextPoll(gen);
    }
  } catch {
    if (pollSeq.isCurrent(gen) && !applyingState.finished) {
      scheduleNextPoll(gen);
    }
  }
}

function startPolling(): void {
  const gen = pollSeq.next();
  scheduleNextPoll(gen);
}

export const updateStore = {
  get modalOpen(): boolean {
    return modalOpen;
  },

  get view(): UpdateModalView {
    return view;
  },

  get canCloseModal(): boolean {
    return !(view === 'applying' && !applyingState.finished);
  },

  get entryDotVisible(): boolean {
    return entryDotVisible;
  },

  get entryText(): string {
    return entryText;
  },

  get entryTitle(): string {
    return entryTitle;
  },

  get info(): AppUpdateInfo | null {
    return info;
  },

  get statusState(): UpdateStatusState {
    return statusState;
  },

  get applyingState(): UpdateApplyingState {
    return applyingState;
  },

  get changelogGroups(): CommitGroup[] {
    return buildCommitChangelog(info?.commits ?? []);
  },

  get remainingChangelogCount(): number {
    const shown = totalItems(this.changelogGroups);
    const total = info?.commits?.length ?? 0;
    return Math.max(0, total - shown);
  },

  async check(options: { silent?: boolean; force?: boolean } = {}): Promise<AppUpdateInfo | null> {
    const silent = options.silent ?? true;
    const force = options.force ?? false;
    const seq = checkSeq.next();

    if (!silent) {
      modalOpen = true;
      if (this.canCloseModal) {
        view = 'status';
        statusState = {
          tone: 'info',
          title: '正在检查更新...',
          detail: '正在连接远端获取版本信息，请稍候。',
          releaseUrl: null,
        };
      }
    }

    try {
      const res = await invokeTauri<AppUpdateInfo>('check_app_update', { force });
      if (!checkSeq.isCurrent(seq)) return res;

      info = res;

      if (res.update_available) {
        entryDotVisible = true;
        entryText = res.behind ? `有新版本 (${res.behind})` : '有新版本';
        entryTitle = res.latest_version
          ? `发现新版本 v${res.latest_version}`
          : `发现新版本${res.behind ? `（落后 ${res.behind} 个提交）` : ''}`;

        if (!silent) {
          modalOpen = true;
          if (res.supported) {
            view = 'available';
          } else {
            view = 'status';
            statusState = {
              tone: 'warn',
              title: res.latest_version ? `发现新版本 v${res.latest_version}` : '发现新版本',
              detail: res.message || res.reason || '当前安装方式请前往发布页下载更新包。',
              releaseUrl: res.release_url ?? null,
            };
          }
        }
        return res;
      }

      entryDotVisible = false;
      entryText = '检查更新';

      if (res.error) {
        entryTitle = `检查失败：${res.error}（点击重试）`;
        if (!silent) {
          modalOpen = true;
          view = 'status';
          statusState = {
            tone: 'err',
            title: '检查更新失败',
            detail: res.error,
            releaseUrl: res.release_url ?? null,
          };
        }
        return res;
      }

      if (!res.supported) {
        entryTitle = res.reason || '当前安装方式不支持自动检查源码更新';
        if (!silent) {
          modalOpen = true;
          view = 'status';
          statusState = {
            tone: 'warn',
            title: '当前版本无法一键自更新',
            detail: res.message || res.reason || '当前副本不是源码检出，请前往 Releases 获取安装包。',
            releaseUrl: res.release_url ?? null,
          };
        }
        return res;
      }

      const shortSha = (res.current_sha || '').slice(0, 7);
      entryTitle = shortSha ? `已是最新版本 (${shortSha})` : '已是最新版本';
      if (!silent) {
        modalOpen = true;
        view = 'status';
        statusState = {
          tone: 'ok',
          title: '当前已是最新版本',
          detail: res.message || `分支 ${res.branch || 'main'}${shortSha ? ` · ${shortSha}` : ''}`,
          releaseUrl: null,
        };
      }
      return res;
    } catch (err) {
      if (!checkSeq.isCurrent(seq)) return null;
      entryDotVisible = false;
      entryText = '检查更新';
      entryTitle = `检查失败：${String(err)}（点击重试）`;

      if (!silent) {
        modalOpen = true;
        view = 'status';
        statusState = {
          tone: 'err',
          title: '检查更新失败',
          detail: String(err),
          releaseUrl: null,
        };
      }
      return null;
    }
  },

  async openModal(): Promise<void> {
    if (!this.canCloseModal) {
      modalOpen = true;
      view = 'applying';
      return;
    }
    if (info && info.supported && info.update_available) {
      modalOpen = true;
      view = 'available';
      return;
    }
    await this.check({ silent: false, force: true });
  },

  async startApply(): Promise<void> {
    stopPolling();
    modalOpen = true;
    view = 'applying';
    applyingState = {
      ...INITIAL_APPLYING_STATE,
      title: '正在启动更新...',
      message: '正在启动更新脚本，期间请勿手动强制结束后台编译进程...',
    };

    try {
      const logPath = await invokeTauri<string>('apply_app_update', {});
      if (logPath) {
        applyingState.log = `日志文件：${logPath}`;
      }
      startPolling();
    } catch (err) {
      applyingState.title = '无法启动更新';
      applyingState.message = String(err);
      applyingState.hint = FAILURE_HINTS.unknown;
      applyingState.finished = true;
      applyingState.success = false;
    }
  },

  async resumeInFlight(): Promise<void> {
    try {
      const state = await invokeTauri<AppUpdateState | null>('app_update_resume', {});
      if (!state || !ACTIVE_RESUME_PHASES.has(state.phase)) {
        return;
      }

      modalOpen = true;
      view = 'applying';
      applyingState = { ...INITIAL_APPLYING_STATE };
      applyPhaseState(state);
      if (!applyingState.finished) {
        startPolling();
      }
    } catch {
      // 无可恢复状态时静默忽略
    }
  },

  closeModal(): void {
    if (!this.canCloseModal) return;
    modalOpen = false;
  },

  stopPolling,

  resetForTest(): void {
    checkSeq.invalidate();
    stopPolling();
    modalOpen = false;
    view = 'status';
    entryDotVisible = false;
    entryText = '检查更新';
    entryTitle = '检查更新';
    info = null;
    statusState = { ...INITIAL_STATUS_STATE };
    applyingState = { ...INITIAL_APPLYING_STATE };
  },
};
