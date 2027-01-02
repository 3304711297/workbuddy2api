import { invokeTauri, setWindowBackgroundColor } from '../api/tauri';
import type { AppConfig, ModelListMode } from '../api/types';
import { createSeq } from '../domain/guards';
import { toast } from './toast.svelte.ts';

export type ThemeMode = 'dark' | 'light';

const THEME_STORAGE_KEY = 'workbuddy2api.theme';
const LEGACY_THEME_STORAGE_KEY = 'codebuddy2openai.theme';

export const DEFAULT_CONFIG: Readonly<AppConfig> = Object.freeze({
  close_action: 'hide_to_tray',
  auto_start_proxy: false,
  auto_checkin_on_start: false,
  start_on_boot: false,
  show_debug_console: false,
  port: 8787,
  desensitize: true,
  rotate_mode: 'off',
  rotate_count: 1,
  model_list_mode: 'all',
  api_key: '',
  log_level: 'info',
  log_payloads: false,
  listen_host: '127.0.0.1',
  snapshots: true,
  snapshots_keep: 200,
  device_token_intl: false,
  session_heartbeat: false,
  deepseek_pad_system: false,
  pinned_accounts: {},
  daily_token_limit: 0,
  reserve_credits: 0,
});

const MODEL_LIST_MODE_NOTES: Record<ModelListMode, string> = {
  all: '向 /v1/models 与客户端 Discover models 返回全部已知模型；需自备授权的模型会在模型列表打标签区分。',
  available:
    '只改变 /v1/models 接口返回列表（供客户端 Discover models 自动拉取时过滤）；对未启用 discover_models 或手动填写模型名的客户端不生效（也管不到客户端已缓存的旧模型名）。',
};

let cfg = $state<AppConfig>({ ...DEFAULT_CONFIG });
let theme = $state<ThemeMode>('dark');
let lanIp = $state<string | null>(null);
let loaded = $state(false);

let portTouched = false;
let desensitizeTouched = false;
let saveChain: Promise<boolean> = Promise.resolve(true);
let configGen = 0;
const loadSeq = createSeq();
const lanIpSeq = createSeq();

function readStoredTheme(): ThemeMode | null {
  if (typeof localStorage === 'undefined') return null;
  try {
    const raw =
      localStorage.getItem(THEME_STORAGE_KEY) || localStorage.getItem(LEGACY_THEME_STORAGE_KEY);
    if (raw === 'light' || raw === 'dark') return raw;
  } catch {
    // 隐私模式或禁用存储时回退系统偏好
  }
  return null;
}

function detectSystemTheme(): ThemeMode {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    try {
      if (window.matchMedia('(prefers-color-scheme: light)').matches) {
        return 'light';
      }
    } catch {
      // ignore matchMedia errors
    }
  }
  return 'dark';
}

function applyThemeToDom(next: ThemeMode): void {
  if (typeof document !== 'undefined') {
    document.documentElement.dataset.theme = next;
  }
}

export const settings = {
  DEFAULT_CONFIG,

  get cfg(): AppConfig {
    return cfg;
  },

  get theme(): ThemeMode {
    return theme;
  },

  get lanIp(): string | null {
    return lanIp;
  },

  get loaded(): boolean {
    return loaded;
  },

  markPortTouched(): void {
    portTouched = true;
  },

  markDesensitizeTouched(): void {
    desensitizeTouched = true;
  },

  initTheme(): void {
    const resolved = readStoredTheme() ?? detectSystemTheme();
    this.setTheme(resolved, false);
  },

  setTheme(next: ThemeMode, persist = true): void {
    theme = next;
    applyThemeToDom(next);
    if (persist && typeof localStorage !== 'undefined') {
      try {
        localStorage.setItem(THEME_STORAGE_KEY, next);
      } catch {
        // ignore storage quota errors
      }
    }
    void setWindowBackgroundColor(next).catch(() => {});
  },

  buildSettingsPayload(
    patch: Partial<AppConfig> = {},
    base: Partial<AppConfig> = cfg
  ): AppConfig {
    return {
      ...DEFAULT_CONFIG,
      ...base,
      ...patch,
    };
  },

  async refreshLanIp(): Promise<string | null> {
    const seq = lanIpSeq.next();
    try {
      const ip = await invokeTauri<string | null>('lan_ipv4', {});
      if (lanIpSeq.isCurrent(seq)) {
        lanIp = ip && String(ip).trim() ? String(ip).trim() : null;
      }
    } catch {
      if (lanIpSeq.isCurrent(seq)) {
        lanIp = null;
      }
    }
    return lanIp;
  },

  async load(): Promise<AppConfig | null> {
    const startGen = configGen;
    const seq = loadSeq.next();
    try {
      const disk = await invokeTauri<Partial<AppConfig>>('get_app_settings', {});
      if (startGen !== configGen || !loadSeq.isCurrent(seq)) {
        return cfg;
      }
      const merged = this.buildSettingsPayload({}, disk ?? {});
      if (portTouched) {
        merged.port = cfg.port;
      }
      if (desensitizeTouched) {
        merged.desensitize = cfg.desensitize;
      }
      cfg = merged;
      loaded = true;

      if (merged.listen_host === '0.0.0.0') {
        await this.refreshLanIp();
      } else {
        lanIpSeq.invalidate();
        lanIp = null;
      }
      return cfg;
    } catch {
      return null;
    }
  },

  persist(patch: Partial<AppConfig> = {}): Promise<boolean> {
    const run = async (): Promise<boolean> => {
      let disk: Partial<AppConfig>;
      try {
        disk = await invokeTauri<Partial<AppConfig>>('get_app_settings', {});
      } catch (err) {
        toast.push(`读取磁盘配置失败，已中止保存: ${String(err)}`, 'error');
        return false;
      }

      const payload = this.buildSettingsPayload(patch, disk ?? {});
      try {
        await invokeTauri('save_app_settings', { settings: payload });
      } catch (err) {
        toast.push(`保存设置失败: ${String(err)}`, 'error');
        return false;
      }

      configGen += 1;
      loadSeq.invalidate();
      cfg = payload;
      loaded = true;
      portTouched = false;
      desensitizeTouched = false;

      if (payload.listen_host === '0.0.0.0') {
        await this.refreshLanIp();
      } else {
        lanIpSeq.invalidate();
        lanIp = null;
      }
      return true;
    };

    const next = saveChain.then(run, run);
    saveChain = next.catch(() => false);
    return next;
  },

  generateApiKey(): string {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  },

  getModelListModeNote(mode?: string): string {
    if (mode === 'available') return MODEL_LIST_MODE_NOTES.available;
    return MODEL_LIST_MODE_NOTES.all;
  },

  resetForTest(): void {
    cfg = { ...DEFAULT_CONFIG };
    theme = 'dark';
    lanIp = null;
    loaded = false;
    portTouched = false;
    desensitizeTouched = false;
    configGen = 0;
    loadSeq.invalidate();
    lanIpSeq.invalidate();
    saveChain = Promise.resolve(true);
    applyThemeToDom('dark');
  },
};
