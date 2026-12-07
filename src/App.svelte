<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import ConfirmModal from './components/ConfirmModal.svelte';
  import ErrorOverlay from './components/ErrorOverlay.svelte';
  import LeftRail from './components/LeftRail.svelte';
  import OAuthDrawer from './components/OAuthDrawer.svelte';
  import ToastStack from './components/ToastStack.svelte';
  import TopCommandBar from './components/TopCommandBar.svelte';
  import UpdateModal from './components/UpdateModal.svelte';
  import { app } from './lib/stores/app.svelte.ts';
  import { settings } from './lib/stores/settings.svelte.ts';
  import { updateStore } from './lib/stores/update.svelte.ts';
  import AccountsView from './views/AccountsView.svelte';
  import ModelsView from './views/ModelsView.svelte';
  import ObservabilityView from './views/ObservabilityView.svelte';
  import OverviewView from './views/OverviewView.svelte';
  import SettingsView from './views/SettingsView.svelte';

  let accountsRefreshTick = $state(0);

  onMount(() => {
    settings.initTheme();
    void app.boot();
  });

  onDestroy(() => {
    app.stopPolling();
    updateStore.stopPolling();
  });
</script>

<div class="app-shell">
  <LeftRail />
  <div class="app-main">
    <TopCommandBar />
    <main class="app-body">
      {#if app.workspace === 'overview'}
        <OverviewView />
      {:else if app.workspace === 'accounts'}
        <AccountsView refreshTick={accountsRefreshTick} />
      {:else if app.workspace === 'models'}
        <ModelsView />
      {:else if app.workspace === 'observability'}
        <ObservabilityView />
      {:else}
        <SettingsView />
      {/if}
    </main>
  </div>
</div>

<OAuthDrawer
  onAuthorized={() => {
    accountsRefreshTick += 1;
    void app.checkHealth();
  }}
/>
<ToastStack />
<ConfirmModal />
<UpdateModal />
<ErrorOverlay />
