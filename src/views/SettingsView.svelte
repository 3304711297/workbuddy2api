<script lang="ts">
  import { copyToClipboard, invokeTauri } from '../lib/api/tauri';
  import type { CloseAction, LogLevel, ModelListMode } from '../lib/api/types';
  import { app, type SettingsSub } from '../lib/stores/app.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';

  const CREDENTIALS_DIR_HINT = '%LOCALAPPDATA%\\workbuddy2api';

  const SETTINGS_TABS: Array<{ id: SettingsSub; label: string }> = [
    { id: 'network', label: '网络与端点' },
    { id: 'security', label: '安全与鉴权' },
    { id: 'models', label: '模型与窗口' },
    { id: 'logging', label: '日志与运行时' },
  ];

  let portDraft = $state<string | number>(settings.cfg.port);
  let apiKeyDraft = $state(settings.cfg.api_key);
  let snapshotsKeepDraft = $state<string | number>(settings.cfg.snapshots_keep);

  let lastSyncedPort = settings.cfg.port;
  let lastSyncedApiKey = settings.cfg.api_key;
  let lastSyncedSnapshotsKeep = settings.cfg.snapshots_keep;

  let portDirty = false;
  let apiKeyDirty = false;
  let snapshotsKeepDirty = false;

  let portRev = 0;
  let apiKeyRev = 0;
  let startOnBootSaving = $state(false);
  let snapshotsKeepRev = 0;

  $effect(() => {
    const next = settings.cfg.port;
    if (next !== lastSyncedPort) {
      lastSyncedPort = next;
      if (!portDirty) portDraft = next;
    }
  });

  $effect(() => {
    const next = settings.cfg.api_key;
    if (next !== lastSyncedApiKey) {
      lastSyncedApiKey = next;
      if (!apiKeyDirty) apiKeyDraft = next;
    }
  });

  $effect(() => {
    const next = settings.cfg.snapshots_keep;
    if (next !== lastSyncedSnapshotsKeep) {
      lastSyncedSnapshotsKeep = next;
      if (!snapshotsKeepDirty) snapshotsKeepDraft = next;
    }
  });

  async function commitPort(e?: Event) {
    const rev = portRev;
    const inputEl = e?.currentTarget instanceof HTMLInputElement ? e.currentTarget : null;
    const rawStr = String(portDraft ?? '').trim();
    const val = rawStr ? Number(rawStr) : NaN;
    if (!Number.isInteger(val) || val < 1024 || val > 65535) {
      toast.push('监听端口必须为 1024–65535 的整数', 'error');
      portDraft = settings.cfg.port;
      lastSyncedPort = settings.cfg.port;
      portDirty = false;
      portRev += 1;
      if (inputEl) {
        inputEl.value = String(settings.cfg.port);
      }
      return;
    }
    if (val === settings.cfg.port) {
      if (portRev === rev) {
        portDirty = false;
      }
      lastSyncedPort = val;
      return;
    }
    settings.markPortTouched();
    const ok = await settings.persist({ port: val });
    if (ok) {
      lastSyncedPort = val;
      if (portRev === rev) {
        portDirty = false;
      }
      toast.push(`监听端口已保存为 ${val}（重启反代服务后生效）`, 'success');
    } else if (portRev === rev) {
      portDraft = settings.cfg.port;
      lastSyncedPort = settings.cfg.port;
      portDirty = false;
      if (inputEl) {
        inputEl.value = String(settings.cfg.port);
      }
    }
  }

  async function toggleAutoStart(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ auto_start_proxy: el.checked });
    if (ok) toast.push(el.checked ? '已开启随应用自启反代' : '已关闭随应用自启', 'success');
  }

  async function toggleAutoCheckinOnStart(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ auto_checkin_on_start: el.checked });
    if (ok) toast.push(el.checked ? '已开启启动时自动一键签到' : '已关闭启动时自动一键签到', 'success');
  }

  async function toggleStartOnBoot(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    if (startOnBootSaving) {
      el.checked = settings.cfg.start_on_boot;
      return;
    }
    startOnBootSaving = true;
    try {
      const ok = await settings.persist({ start_on_boot: el.checked });
      if (ok) {
        toast.push(el.checked ? '已开启开机自启（登录 Windows 后静默启动到托盘）' : '已关闭开机自启', 'success');
      } else {
        el.checked = settings.cfg.start_on_boot;
      }
    } finally {
      startOnBootSaving = false;
    }
  }

  async function toggleLanAccess(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    if (el.checked && !settings.cfg.api_key.trim()) {
      el.checked = false;
      toast.push('开启局域网监听前请先配置 API Key，以防局域网/VPN/虚拟网卡未授权访问', 'warning');
      return;
    }
    const nextHost = el.checked ? '0.0.0.0' : '127.0.0.1';
    const ok = await settings.persist({ listen_host: nextHost });
    if (ok) {
      toast.push(
        el.checked ? '已开启所有网卡监听 (0.0.0.0)，重启服务生效' : '已切换为仅本机回环监听 (127.0.0.1)',
        'success'
      );
    } else {
      el.checked = settings.cfg.listen_host === '0.0.0.0';
    }
  }

  async function saveApiKey() {
    const rev = apiKeyRev;
    const trimmed = apiKeyDraft.trim();
    const patch =
      !trimmed && settings.cfg.listen_host === '0.0.0.0'
        ? { api_key: '', listen_host: '127.0.0.1' }
        : { api_key: trimmed };
    const ok = await settings.persist(patch);
    if (ok) {
      lastSyncedApiKey = trimmed;
      if (apiKeyRev === rev) {
        apiKeyDirty = false;
        apiKeyDraft = trimmed;
      }
      toast.push(trimmed ? '客户端 API Key 已保存' : 'API Key 已清空', 'success');
    }
  }

  async function generateAndSaveApiKey() {
    const key = settings.generateApiKey();
    apiKeyDraft = key;
    apiKeyDirty = true;
    const rev = (apiKeyRev += 1);
    const ok = await settings.persist({ api_key: key });
    if (ok) {
      lastSyncedApiKey = key;
      if (apiKeyRev === rev) {
        apiKeyDirty = false;
      }
      toast.push('已通过加密随机数生成并保存 32 位 API Key', 'success');
    } else if (apiKeyRev === rev) {
      apiKeyDirty = false;
      lastSyncedApiKey = settings.cfg.api_key;
      apiKeyDraft = settings.cfg.api_key;
    }
  }

  async function clearApiKey() {
    apiKeyDraft = '';
    apiKeyDirty = true;
    const rev = (apiKeyRev += 1);
    const patch =
      settings.cfg.listen_host === '0.0.0.0'
        ? { api_key: '', listen_host: '127.0.0.1' }
        : { api_key: '' };
    const ok = await settings.persist(patch);
    if (ok) {
      lastSyncedApiKey = '';
      if (apiKeyRev === rev) {
        apiKeyDirty = false;
      }
      toast.push(
        patch.listen_host ? '已清空 API Key 并自动关闭 0.0.0.0 全网卡监听' : '已清空 API Key',
        'info'
      );
    } else if (apiKeyRev === rev) {
      apiKeyDirty = false;
      lastSyncedApiKey = settings.cfg.api_key;
      apiKeyDraft = settings.cfg.api_key;
    }
  }

  async function toggleDesensitize(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    settings.markDesensitizeTouched();
    const ok = await settings.persist({ desensitize: el.checked });
    if (ok) toast.push(el.checked ? '已开启敏感内容脱敏' : '已关闭脱敏', 'success');
  }

  async function toggleDeviceTokenIntl(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ device_token_intl: el.checked });
    if (ok) {
      toast.push(
        el.checked
          ? '已开启国际版发送 X-Device-Token（即时生效）'
          : '已关闭国际版发送 X-Device-Token（即时生效）',
        'success'
      );
    } else {
      el.checked = settings.cfg.device_token_intl;
    }
  }

  async function toggleSessionHeartbeat(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ session_heartbeat: el.checked });
    if (ok) {
      toast.push(
        el.checked
          ? '已开启低频会话保活心跳（即时生效）'
          : '已关闭低频会话保活心跳（即时生效）',
        'success'
      );
    } else {
      el.checked = settings.cfg.session_heartbeat;
    }
  }

  async function toggleDeepseekPadSystem(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ deepseek_pad_system: el.checked });
    if (ok) {
      toast.push(
        el.checked
          ? '已开启 DeepSeek 短 system 自动补长（即时生效）'
          : '已关闭 DeepSeek 短 system 自动补长（即时生效）',
        'success'
      );
    } else {
      el.checked = settings.cfg.deepseek_pad_system;
    }
  }

  async function commitQuotaGuard(field: 'daily_token_limit' | 'reserve_credits', raw: string) {
    const val = Math.max(0, Math.floor(Number(raw) || 0));
    const ok = await settings.persist({ [field]: val });
    if (ok) {
      toast.push(
        field === 'daily_token_limit'
          ? `每日 Token 上限已保存：${val > 0 ? val : '不限制'}（即时生效）`
          : `保留积分下限已保存：${val > 0 ? val : '不限制'}（即时生效）`,
        'success'
      );
    }
  }

  async function changeModelListMode(e: Event) {
    const el = e.currentTarget as HTMLSelectElement;
    const mode = el.value as ModelListMode;
    const ok = await settings.persist({ model_list_mode: mode });
    if (ok) toast.push('模型清单模式已保存', 'success');
  }

  async function changeCloseAction(e: Event) {
    const el = e.currentTarget as HTMLSelectElement;
    const action = el.value as CloseAction;
    const ok = await settings.persist({ close_action: action });
    if (ok) toast.push('关闭主窗口行为已保存', 'success');
  }

  async function toggleDebugConsole(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ show_debug_console: el.checked });
    if (ok) toast.push('已更新调试黑框设置', 'success');
  }

  async function changeLogLevel(e: Event) {
    const el = e.currentTarget as HTMLSelectElement;
    const level = el.value as LogLevel;
    const ok = await settings.persist({ log_level: level });
    if (ok) toast.push(`日志级别已更新为 ${level}`, 'success');
  }

  async function toggleLogPayloads(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ log_payloads: el.checked });
    if (ok) toast.push(el.checked ? '已开启完整请求/响应落盘' : '已关闭正文落盘', 'info');
  }

  async function toggleSnapshots(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const ok = await settings.persist({ snapshots: el.checked });
    if (ok) toast.push(el.checked ? '已开启请求快照' : '已关闭请求快照', 'success');
  }

  async function commitSnapshotsKeep(e?: Event) {
    const rev = snapshotsKeepRev;
    const inputEl = e?.currentTarget instanceof HTMLInputElement ? e.currentTarget : null;
    const rawStr = String(snapshotsKeepDraft ?? '').trim();
    const val = rawStr ? Number(rawStr) : NaN;
    if (!Number.isInteger(val) || val < 10 || val > 2000) {
      toast.push('快照保留条数必须为 10–2000 的整数', 'error');
      snapshotsKeepDraft = settings.cfg.snapshots_keep;
      lastSyncedSnapshotsKeep = settings.cfg.snapshots_keep;
      snapshotsKeepDirty = false;
      snapshotsKeepRev += 1;
      if (inputEl) {
        inputEl.value = String(settings.cfg.snapshots_keep);
      }
      return;
    }
    if (val === settings.cfg.snapshots_keep) {
      if (snapshotsKeepRev === rev) {
        snapshotsKeepDirty = false;
      }
      lastSyncedSnapshotsKeep = val;
      return;
    }
    const ok = await settings.persist({ snapshots_keep: val });
    if (ok) {
      lastSyncedSnapshotsKeep = val;
      if (snapshotsKeepRev === rev) {
        snapshotsKeepDirty = false;
      }
      toast.push(`快照保留上限已保存为 ${val}`, 'success');
    } else if (snapshotsKeepRev === rev) {
      snapshotsKeepDraft = settings.cfg.snapshots_keep;
      lastSyncedSnapshotsKeep = settings.cfg.snapshots_keep;
      snapshotsKeepDirty = false;
      if (inputEl) {
        inputEl.value = String(settings.cfg.snapshots_keep);
      }
    }
  }

  async function copyText(text: string, label: string) {
    const ok = await copyToClipboard(text);
    if (ok) toast.push(`已复制 ${label}`, 'info');
  }

  async function openDataDir() {
    try {
      await invokeTauri('open_logs_dir', {});
      toast.push('已打开应用数据目录', 'success');
    } catch (err) {
      toast.push(`打开目录失败: ${String(err)}`, 'error');
    }
  }
  function handleSettingsTabKeydown(e: KeyboardEvent, idx: number) {
    let nextIdx: number | null = null;
    if (e.key === 'ArrowDown' || e.key === 'ArrowRight') {
      nextIdx = (idx + 1) % SETTINGS_TABS.length;
    } else if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') {
      nextIdx = (idx - 1 + SETTINGS_TABS.length) % SETTINGS_TABS.length;
    } else if (e.key === 'Home') {
      nextIdx = 0;
    } else if (e.key === 'End') {
      nextIdx = SETTINGS_TABS.length - 1;
    }
    if (nextIdx === null) return;
    e.preventDefault();
    const nextTab = SETTINGS_TABS[nextIdx];
    app.setWorkspace('settings', nextTab.id);
    if (typeof document !== 'undefined') {
      document.getElementById(`settings-tab-${nextTab.id}`)?.focus();
    }
  }
</script>

<div class="settings-layout">
  <div class="settings-anchors" role="tablist" aria-label="设置分组导航" aria-orientation="vertical">
    {#each SETTINGS_TABS as tab, idx}
      <button
        type="button"
        role="tab"
        id={`settings-tab-${tab.id}`}
        class="settings-anchor-btn"
        class:active={app.settingsSub === tab.id}
        aria-selected={app.settingsSub === tab.id}
        tabindex={app.settingsSub === tab.id ? 0 : -1}
        aria-controls="settings-tabpanel"
        onclick={() => app.setWorkspace('settings', tab.id)}
        onkeydown={(e) => handleSettingsTabKeydown(e, idx)}
      >
        {tab.label}
      </button>
    {/each}
  </div>

  <div
    id="settings-tabpanel"
    class="workspace-stack"
    role="tabpanel"
    aria-labelledby={`settings-tab-${app.settingsSub}`}
  >
    {#if app.settingsSub === 'network'}
    <section id="settings-network" class="card">
      <div class="card-header">
        <h2 class="card-title">网络与端点</h2>
        <span class="badge badge-warn">端口与网卡变更需重启服务</span>
      </div>

      <div class="form-row">
        <label for="input-port" class="form-info">
          <div class="form-label">本地监听端口</div>
          <div class="form-hint">范围 1024–65535（默认 8787）</div>
        </label>
        <input
          id="input-port"
          type="number"
          min="1024"
          max="65535"
          class="input mono"
          style="width: 110px;"
          bind:value={portDraft}
          oninput={() => {
            portDirty = true;
            portRev += 1;
          }}
          onchange={(e) => void commitPort(e)}
        />
      </div>

      <div class="form-row">
        <label for="chk-auto-start" class="form-info">
          <div class="form-label">应用启动时自动拉起反代</div>
          <div class="form-hint">托盘重建窗口时不会重复触发自动拉起</div>
        </label>
        <label class="switch">
          <input
            id="chk-auto-start"
            type="checkbox"
            checked={settings.cfg.auto_start_proxy}
            onchange={(e) => void toggleAutoStart(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-auto-checkin" class="form-info">
          <div class="form-label">启动客户端时自动一键签到</div>
          <div class="form-hint">客户端首次启动且反代就绪后，自动为全部账号签到一次（默认关闭）</div>
        </label>
        <label class="switch">
          <input
            id="chk-auto-checkin"
            type="checkbox"
            checked={settings.cfg.auto_checkin_on_start}
            onchange={(e) => void toggleAutoCheckinOnStart(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-start-on-boot" class="form-info">
          <div class="form-label">随 Windows 开机自启</div>
          <div class="form-hint">登录 Windows 后自动静默启动 WorkBuddy2API 至托盘（写入当前用户启动项，可随时在此关闭）</div>
        </label>
        <label class="switch">
          <input
            id="chk-start-on-boot"
            type="checkbox"
            disabled={startOnBootSaving}
            checked={settings.cfg.start_on_boot}
            onchange={(e) => void toggleStartOnBoot(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div id="lan-access-field" class="form-row">
        <label for="chk-lan-access" class="form-info">
          <div class="form-label">允许其它设备接入（绑定 0.0.0.0）</div>
          <div class="form-hint">
            监听所有网卡（包括局域网、VPN 与虚拟网卡，存在暴露风险，请务必妥善保管密钥）；必须先设置 API Key 后方可开启。
            {#if settings.cfg.listen_host === '0.0.0.0' && settings.lanIp}
              当前局域网地址：<span id="lan-address" class="mono">http://{settings.lanIp}:{settings.cfg.port}/v1</span>
            {/if}
          </div>
        </label>
        <label class="switch">
          <input
            id="chk-lan-access"
            type="checkbox"
            checked={settings.cfg.listen_host === '0.0.0.0'}
            onchange={(e) => void toggleLanAccess(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>
    </section>
    {:else if app.settingsSub === 'security'}
    <section id="settings-security" class="card">
      <div class="card-header">
        <h2 class="card-title">安全与鉴权</h2>
        <span class="badge badge-warn">修改后需重启反代服务生效</span>
      </div>

      <div id="api-key-field" class="form-row" style="flex-direction: column; align-items: stretch; gap: 8px;">
        <div class="form-info">
          <div class="form-label">客户端访问 API Key（Bearer / x-api-key）</div>
          <div class="form-hint">
            留空时仅本机回环可免密调用；设置或变更后需重启反代服务生效，客户端需通过 Authorization: Bearer 或 x-api-key 传入。
          </div>
        </div>
        <div class="toolbar-group">
          <input
            id="input-api-key"
            type="text"
            class="input mono"
            style="flex: 1; min-width: 200px;"
            placeholder="留空不鉴权（推荐局域网暴露前设置随机密钥）"
            bind:value={apiKeyDraft}
            oninput={() => {
              apiKeyDirty = true;
              apiKeyRev += 1;
            }}
          />
          <button type="button" class="btn btn-primary btn-sm" onclick={() => void saveApiKey()}>
            保存密钥
          </button>
          <button id="btn-gen-api-key" type="button" class="btn btn-secondary btn-sm" onclick={() => void generateAndSaveApiKey()}>
            生成随机密钥
          </button>
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            onclick={() => void copyText(apiKeyDraft, 'API Key')}
          >
            复制
          </button>
          <button id="btn-clear-api-key" type="button" class="btn btn-ghost btn-sm text-danger" onclick={() => void clearApiKey()}>
            清空
          </button>
        </div>
      </div>

      <div class="form-row">
        <label for="chk-desensitize" class="form-info">
          <div class="form-label">发送前自动脱敏请求内容（--desensitize）</div>
          <div class="form-hint">清洗高敏感字段，降低上下文外泄风险</div>
        </label>
        <label class="switch">
          <input
            id="chk-desensitize"
            type="checkbox"
            checked={settings.cfg.desensitize}
            onchange={(e) => void toggleDesensitize(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-device-token-intl" class="form-info">
          <div class="form-label">国际版账号发送 X-Device-Token（即时生效）</div>
          <div class="form-hint">
            默认关闭：国内版始终尝试携带本机 Turing SDK 设备令牌；国际版开启后会发送当前本机令牌，可能造成国内变体错配或多账号关联。保存后即时生效，无需重启内核。
          </div>
        </label>
        <label class="switch">
          <input
            id="chk-device-token-intl"
            type="checkbox"
            checked={settings.cfg.device_token_intl}
            onchange={(e) => void toggleDeviceTokenIntl(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-session-heartbeat" class="form-info">
          <div class="form-label">低频会话保活心跳（即时生效）</div>
          <div class="form-hint">
            默认关闭：开启后按上游 <code>next_heartbeat_seconds</code>（10–3600s，实测约 1 小时）发送低频 <code>sessions/heartbeat</code>，用于缓解闲置会话 <code>12153</code> 吊销；失败退避 5 分钟且绝不标记账号失效。
          </div>
        </label>
        <label class="switch">
          <input
            id="chk-session-heartbeat"
            type="checkbox"
            checked={settings.cfg.session_heartbeat}
            onchange={(e) => void toggleSessionHeartbeat(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-deepseek-pad-system" class="form-info">
          <div class="form-label">DeepSeek 短 system 自动补长（即时生效）</div>
          <div class="form-hint">
            默认关闭：开启后仅对受 1214 短 system 乱码影响的模型（<code>deepseek-v4.1-flash</code> / <code>deepseek-v4.1-flash-sg</code> / <code>deepseek-v4-flash</code>）在开头 <code>system</code>/<code>developer</code> 块不足约 270 token 时追加一段中性指令（不改原有消息；会额外增加约 270 input tokens 且回复可能略微变短）。
          </div>
        </label>
        <label class="switch">
          <input
            id="chk-deepseek-pad-system"
            type="checkbox"
            checked={settings.cfg.deepseek_pad_system}
            onchange={(e) => void toggleDeepseekPadSystem(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="input-daily-token-limit" class="form-info">
          <div class="form-label">每日 Token 上限护栏（即时生效）</div>
          <div class="form-hint">
            设为 <code>0</code> 表示不限制；达到上限后至本地次日 0 点返回 <code>429 daily_quota_exhausted</code>，防后台任务死循环耗尽额度。
          </div>
        </label>
        <input
          id="input-daily-token-limit"
          type="number"
          min="0"
          class="input mono"
          style="width: 140px;"
          value={settings.cfg.daily_token_limit}
          onchange={(e) => void commitQuotaGuard('daily_token_limit', (e.currentTarget as HTMLInputElement).value)}
        />
      </div>

      <div class="form-row">
        <label for="input-reserve-credits" class="form-info">
          <div class="form-label">保留积分下限（即时生效）</div>
          <div class="form-hint">
            设为 <code>0</code> 表示不限制；已明确查询到的账号余额 ≤ 该值时将自动从轮换调度中排除。
          </div>
        </label>
        <input
          id="input-reserve-credits"
          type="number"
          min="0"
          class="input mono"
          style="width: 140px;"
          value={settings.cfg.reserve_credits}
          onchange={(e) => void commitQuotaGuard('reserve_credits', (e.currentTarget as HTMLInputElement).value)}
        />
      </div>
    </section>
    {:else if app.settingsSub === 'models'}
    <section id="settings-models" class="card">
      <div class="card-header">
        <h2 class="card-title">模型清单与窗口行为</h2>
        <span class="badge badge-ok">即时生效</span>
      </div>

      <div class="form-row">
        <label for="select-model-list-mode" class="form-info">
          <div class="form-label">/v1/models 清单返回模式</div>
          <div id="model-list-mode-note" class="form-hint">
            {settings.getModelListModeNote(settings.cfg.model_list_mode)}
          </div>
        </label>
        <select
          id="select-model-list-mode"
          class="select"
          value={settings.cfg.model_list_mode}
          onchange={(e) => void changeModelListMode(e)}
        >
          <option value="all">全部已知模型 (all)</option>
          <option value="available">仅当前已授权可用 (available)</option>
        </select>
      </div>

      <div class="form-row">
        <label for="select-close-action" class="form-info">
          <div class="form-label">点击窗口关闭按钮行为</div>
          <div class="form-hint">最小化到托盘将销毁 WebView 窗口以释放显存/内存，同时保持反代运行</div>
        </label>
        <select
          id="select-close-action"
          class="select"
          value={settings.cfg.close_action}
          onchange={(e) => void changeCloseAction(e)}
        >
          <option value="hide_to_tray">隐藏到系统托盘</option>
          <option value="quit">直接退出并停止服务</option>
        </select>
      </div>

      <div class="form-row">
        <label for="chk-debug-console" class="form-info">
          <div class="form-label">启动时弹出外部控制台窗口</div>
          <div class="form-hint">仅用于 Windows 下排查边车内核启动阶段问题</div>
        </label>
        <label class="switch">
          <input
            id="chk-debug-console"
            type="checkbox"
            checked={settings.cfg.show_debug_console}
            onchange={(e) => void toggleDebugConsole(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <div class="form-info">
          <div class="form-label">凭据与数据目录</div>
          <div class="form-hint mono">{CREDENTIALS_DIR_HINT}</div>
        </div>
        <div class="toolbar-group">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => void copyText(CREDENTIALS_DIR_HINT, '数据目录路径')}
          >
            复制路径
          </button>
          <button type="button" class="btn btn-secondary btn-sm" onclick={() => void openDataDir()}>
            打开目录
          </button>
        </div>
      </div>
    </section>
    {:else}
    <section id="settings-logging" class="card">
      <div class="card-header">
        <h2 class="card-title">日志、快照与高级运行时</h2>
        <span class="badge badge-warn">部分项需重启内核</span>
      </div>

      <div class="form-row">
        <label for="select-log-level" class="form-info">
          <div class="form-label">结构化日志级别</div>
          <div class="form-hint">排查链路问题可临时调高至 debug 或 trace</div>
        </label>
        <select
          id="select-log-level"
          class="select"
          value={settings.cfg.log_level}
          onchange={(e) => void changeLogLevel(e)}
        >
          <option value="info">info（常规）</option>
          <option value="debug">debug（调试）</option>
          <option value="trace">trace（详尽追踪）</option>
        </select>
      </div>

      <div class="form-row">
        <label for="chk-log-payloads" class="form-info">
          <div class="form-label">将完整请求/响应正文写入日志文件</div>
          <div class="form-hint text-warning">
            隐私警示：开启后 Prompt 与模型返回正文将落盘本地，请在排查完毕后及时关闭。
          </div>
        </label>
        <label class="switch">
          <input
            id="chk-log-payloads"
            type="checkbox"
            checked={settings.cfg.log_payloads}
            onchange={(e) => void toggleLogPayloads(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="chk-snapshots" class="form-info">
          <div class="form-label">启用请求快照录制（用于快调重放）</div>
        </label>
        <label class="switch">
          <input
            id="chk-snapshots"
            type="checkbox"
            checked={settings.cfg.snapshots}
            onchange={(e) => void toggleSnapshots(e)}
          />
          <span class="switch-track"></span>
        </label>
      </div>

      <div class="form-row">
        <label for="input-snapshots-keep" class="form-info">
          <div class="form-label">快照滚动保留上限</div>
          <div class="form-hint">有效范围 10–2000 条（默认 200）</div>
        </label>
        <input
          id="input-snapshots-keep"
          type="number"
          min="10"
          max="2000"
          class="input mono"
          style="width: 110px;"
          bind:value={snapshotsKeepDraft}
          oninput={() => {
            snapshotsKeepDirty = true;
            snapshotsKeepRev += 1;
          }}
          onchange={(e) => void commitSnapshotsKeep(e)}
        />
      </div>

      <div id="runtime-advanced-hint" class="card" style="background: var(--bg-elevated); padding: 12px;">
        <strong style="font-size: 12.5px;">高级运行时参数提示</strong>
        <p class="card-desc">
          如需覆盖上游超时、流式保活、并发流控阈值（例如 WORKBUDDY_MIN_REQ_INTERVAL 等），请在系统环境变量中配置后重启反代服务或重启应用生效。
        </p>
      </div>
    </section>
    {/if}
  </div>
</div>
