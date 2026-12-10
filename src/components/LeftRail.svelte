<script lang="ts">
  import { copyToClipboard } from '../lib/api/tauri';
  import { app, type Workspace } from '../lib/stores/app.svelte.ts';
  import { settings } from '../lib/stores/settings.svelte.ts';
  import { toast } from '../lib/stores/toast.svelte.ts';
  import { updateStore } from '../lib/stores/update.svelte.ts';

  interface NavItem {
    id: Workspace;
    label: string;
  }

  interface NavGroup {
    label: string;
    items: NavItem[];
  }

  const NAV_GROUPS: NavGroup[] = [
    {
      label: '工作台',
      items: [
        { id: 'overview', label: '总览' },
        { id: 'accounts', label: '账号与配额' },
      ],
    },
    {
      label: '开发与接入',
      items: [{ id: 'models', label: '模型与接入' }],
    },
    {
      label: '观测与系统',
      items: [
        { id: 'observability', label: '观测与调试' },
        { id: 'settings', label: '系统设置' },
      ],
    },
  ];

  const appVersion = typeof __APP_VERSION__ !== 'undefined' ? __APP_VERSION__ : '0.4.0';
  const gitHash = typeof __GIT_HASH__ !== 'undefined' ? __GIT_HASH__ : '';
  const buildFingerprint =
    typeof __BUILD_FINGERPRINT__ !== 'undefined'
      ? __BUILD_FINGERPRINT__
      : `v${appVersion}${gitHash ? ` ${gitHash}` : ''}`;
  const shortVersion = gitHash ? `v${appVersion} · ${gitHash.slice(0, 7)}` : `v${appVersion}`;

  async function copyVersionFingerprint() {
    const ok = await copyToClipboard(buildFingerprint);
    if (ok) {
      toast.push(`已复制版本指纹: ${buildFingerprint}`, 'info');
    }
  }
</script>

<aside class="left-rail" aria-label="主导航">
  <div class="rail-brand">
    <div class="rail-brand-title">
      <span class="rail-logo" aria-hidden="true">W</span>
      <span>WorkBuddy2API</span>
    </div>
    <button
      id="app-ver"
      type="button"
      class="ver-badge"
      title={`点击复制版本指纹（${buildFingerprint}）`}
      onclick={() => void copyVersionFingerprint()}
    >
      {shortVersion}
    </button>
  </div>

  <nav class="rail-nav" aria-label="工作区切换">
    {#each NAV_GROUPS as group}
      <div class="rail-group">
        <div class="rail-group-label">{group.label}</div>
        {#each group.items as item}
          <button
            type="button"
            class="rail-nav-item"
            class:active={app.workspace === item.id}
            aria-current={app.workspace === item.id ? 'page' : undefined}
            onclick={() => app.setWorkspace(item.id)}
          >
            <span>{item.label}</span>
          </button>
        {/each}
      </div>
    {/each}
  </nav>

  <div class="rail-footer">
    <div class="theme-segmented" role="group" aria-label="界面主题">
      <button
        type="button"
        class="theme-seg-btn"
        class:active={settings.theme === 'dark'}
        aria-pressed={settings.theme === 'dark'}
        onclick={() => settings.setTheme('dark')}
      >
        深色
      </button>
      <button
        type="button"
        class="theme-seg-btn"
        class:active={settings.theme === 'light'}
        aria-pressed={settings.theme === 'light'}
        onclick={() => settings.setTheme('light')}
      >
        浅色
      </button>
    </div>

    <button
      id="btn-check-update"
      type="button"
      class="update-entry-btn"
      title={updateStore.entryTitle}
      onclick={() => void updateStore.openModal()}
    >
      {#if updateStore.entryDotVisible}
        <span class="update-dot" aria-hidden="true"></span>
      {/if}
      <span>{updateStore.entryText}</span>
    </button>
  </div>
</aside>
