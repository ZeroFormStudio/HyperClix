import { useMemo } from 'react';
import { useShallow } from 'zustand/react/shallow';
import { useI18n } from './lib/i18n';
import { emptyRelayState, useAppStore } from './store/appStore';
import { useLiveStore } from './store/liveStore';
import { useAppBootstrap } from './hooks/useAppBootstrap';
import { useDaemonEvents } from './hooks/useDaemonEvents';
import { Sidebar } from './components/Sidebar';
import { EulaGate } from './components/EulaGate';
import { QrLoginModal } from './components/QrLoginModal';
import { ActiveCallBanner } from './components/ActiveCallBanner';
import { OnboardingWizard } from './views/OnboardingWizard';
import { DashboardView } from './views/DashboardView';
import { AppsView } from './views/AppsView';
import { FilesView } from './views/FilesView';
import { ClipboardView } from './views/ClipboardView';
import { CameraView } from './views/CameraView';
import { SettingsView } from './views/SettingsView';
import { LogsView } from './views/LogsView';
import { ViewerWindow } from './views/ViewerWindow';

export function App() {
  const params = new URLSearchParams(window.location.search);
  const viewMode = params.get('view');
  const streamId = params.get('streamId');

  if (viewMode === 'viewer' && streamId) {
    return <ViewerWindow streamId={streamId} />;
  }

  return <MainApp />;
}

function FilesTab() {
  const { config, sessions, selectedDeviceId, receivedDir } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      sessions: s.sessions,
      selectedDeviceId: s.selectedDeviceId,
      receivedDir: s.receivedDir,
    })),
  );
  const transfers = useLiveStore((s) => s.transfers);
  const dismissTransfer = useLiveStore((s) => s.dismissTransfer);
  const { saveConfig, sendFiles, cancelTransfer, openReceivedDir, selectDevice } =
    useAppStore.getState();

  const sessionList = useMemo(() => Object.values(sessions), [sessions]);
  const transferList = useMemo(
    () =>
      Object.values(transfers).sort((a, b) => {
        if (a.active !== b.active) return a.active ? -1 : 1;
        return b.updatedAtMs - a.updatedAtMs;
      }),
    [transfers],
  );

  if (!config) return null;

  return (
    <FilesView
      sessions={sessionList}
      selectedDeviceId={selectedDeviceId}
      onSelectDevice={selectDevice}
      receivedDir={receivedDir}
      transfers={transferList}
      onSendFiles={(deviceId, paths) => void sendFiles(deviceId, paths)}
      onCancelTransfer={cancelTransfer}
      onDismissTransfer={dismissTransfer}
      onOpenReceivedDir={openReceivedDir}
      onChangeReceivedDir={(path) => {
        void saveConfig({ ...config, received_dir: path });
      }}
    />
  );
}

function LogsTab() {
  const { logs, logLevel } = useLiveStore(
    useShallow((s) => ({ logs: s.logs, logLevel: s.logLevel })),
  );
  const { clearLogs, changeLogLevel } = useLiveStore.getState();

  return (
    <LogsView
      logs={logs}
      logLevel={logLevel}
      onChangeLogLevel={changeLogLevel}
      onClear={clearLogs}
    />
  );
}

function ToastStack() {
  const { t } = useI18n();
  const {
    sessions,
    connectingTargets,
    reconnectPrompts,
    versionInfo,
    mismatchDismissed,
    restartingDaemon,
  } = useAppStore(
    useShallow((s) => ({
      sessions: s.sessions,
      connectingTargets: s.connectingTargets,
      reconnectPrompts: s.reconnectPrompts,
      versionInfo: s.versionInfo,
      mismatchDismissed: s.mismatchDismissed,
      restartingDaemon: s.restartingDaemon,
    })),
  );
  const { dismissReconnectPrompt, setMismatchDismissed, connectSavedDevice, restartDaemon } =
    useAppStore.getState();
  const toasts = useLiveStore((s) => s.toasts);

  const showMismatch = Boolean(versionInfo?.version_mismatch && !mismatchDismissed);
  const prompts = Object.values(reconnectPrompts).filter(
    (saved) => !sessions[saved.device_id] && !connectingTargets[`saved:${saved.device_id}`],
  );

  if (toasts.length === 0 && !showMismatch && prompts.length === 0) {
    return null;
  }

  return (
    <div className="fixed bottom-4 right-4 z-50 flex flex-col gap-2 max-w-sm">
      {showMismatch && versionInfo && (
        <div className="ln-popover px-3 py-2 text-xs flex items-center justify-between gap-2.5">
          <span style={{ color: 'var(--hc-warning)' }}>
            {t('app.versionMismatchBanner', {
              ui: versionInfo.ui_version,
              daemon: versionInfo.daemon_version
                ? `v${versionInfo.daemon_version}`
                : t('settings.daemonUnknown'),
            })}
          </span>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              disabled={restartingDaemon}
              onClick={() => void restartDaemon()}
              className="ln-btn-primary px-2.5 py-1 text-[11px]"
            >
              {restartingDaemon ? t('app.restartingDaemon') : t('app.restartDaemon')}
            </button>
            <button
              type="button"
              onClick={() => setMismatchDismissed(true)}
              className="ln-btn-sec px-2 py-1 text-[11px]"
            >
              {t('common.ignore')}
            </button>
          </div>
        </div>
      )}
      {prompts.map((saved) => (
        <div
          key={saved.device_id}
          className="ln-popover px-3 py-2 text-xs flex items-center justify-between gap-2.5"
        >
          <span className="truncate" style={{ color: 'var(--hc-text)' }}>
            {t('app.disconnectedPrompt', { name: saved.name || saved.device_id })}
          </span>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              onClick={() => {
                dismissReconnectPrompt(saved.device_id);
                void connectSavedDevice(saved);
              }}
              className="ln-btn-primary px-2.5 py-1 text-[11px]"
            >
              {t('common.reconnect')}
            </button>
            <button
              type="button"
              onClick={() => dismissReconnectPrompt(saved.device_id)}
              className="ln-btn-sec px-2 py-1 text-[11px]"
            >
              {t('common.ignore')}
            </button>
          </div>
        </div>
      ))}
      {toasts.map((tItem) => (
        <div
          key={tItem.id}
          className="ln-popover px-3 py-2 text-xs"
          style={{
            color: tItem.kind === 'error' ? 'var(--hc-danger)' : 'var(--hc-text)',
          }}
        >
          {tItem.text}
        </div>
      ))}
    </div>
  );
}

function MainApp() {
  const { t } = useI18n();
  useAppBootstrap();
  useDaemonEvents();

  const { notify } = useLiveStore.getState();
  const {
    config,
    showWizard,
    activeTab,
    dashboardMode,
    accounts,
    activeAccount,
    sessions,
    selectedDeviceId,
    interfaces,
    wifiInterfaces,
    appsByDevice,
    appsLoadingByDevice,
    relayByDevice,
    clipboardHistory,
    qrModalOpen,
  } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      showWizard: s.showWizard,
      activeTab: s.activeTab,
      dashboardMode: s.dashboardMode,
      accounts: s.accounts,
      activeAccount: s.activeAccount,
      sessions: s.sessions,
      selectedDeviceId: s.selectedDeviceId,
      interfaces: s.interfaces,
      wifiInterfaces: s.wifiInterfaces,
      appsByDevice: s.appsByDevice,
      appsLoadingByDevice: s.appsLoadingByDevice,
      relayByDevice: s.relayByDevice,
      clipboardHistory: s.clipboardHistory,
      qrModalOpen: s.qrModalOpen,
    })),
  );
  const {
    setShowWizard,
    setActiveTab,
    setDashboardMode,
    selectDevice,
    setSelectedWifi,
    setSelectedLanIp,
    setQrModalOpen,
    saveConfig,
    scan,
    openDesktop,
    openApp,
    refreshApps,
    openRelay,
    toggleClipboard,
    sendClipboardText,
    openCamera,
    switchAccount,
    refreshCert,
    removeAccount,
  } = useAppStore.getState();

  const sessionList = useMemo(() => Object.values(sessions), [sessions]);
  const activeSession = selectedDeviceId ? sessions[selectedDeviceId] ?? null : null;
  const activeApps = selectedDeviceId ? appsByDevice[selectedDeviceId] ?? [] : [];
  const activeAppsLoading = selectedDeviceId
    ? Boolean(appsLoadingByDevice[selectedDeviceId])
    : false;
  const activeRelay = selectedDeviceId
    ? relayByDevice[selectedDeviceId] ?? emptyRelayState(selectedDeviceId)
    : emptyRelayState();

  if (!config) {
    return (
      <div
        className="h-full w-full flex items-center justify-center text-xs"
        style={{ color: 'var(--hc-text-muted)', background: 'var(--hc-shell)' }}
      >
        {t('app.connectingService')}
      </div>
    );
  }

  if (!config.eula_accepted) {
    return (
      <EulaGate
        onAccept={(language) =>
          void saveConfig({ ...config, eula_accepted: true, language })
        }
      />
    );
  }

  if (showWizard) {
    return (
      <OnboardingWizard
        config={config}
        accounts={accounts}
        activeAccount={activeAccount}
        interfaces={interfaces}
        wifiInterfaces={wifiInterfaces}
        onConfigChange={async (next) => {
          await saveConfig(next);
          if (next.preferred_lan_ip) setSelectedLanIp(next.preferred_lan_ip);
          if (next.preferred_wifi_iface) setSelectedWifi(next.preferred_wifi_iface);
        }}
        onComplete={async () => {
          await saveConfig({ ...config, onboarding_completed: true });
          setShowWizard(false);
        }}
        onError={(m) => notify('error', m)}
      />
    );
  }

  return (
    <div
      className="h-full w-full flex overflow-hidden relative"
      style={{ background: 'var(--hc-shell-bg)' }}
    >
      <Sidebar
        activeTab={activeTab}
        dashboardMode={dashboardMode}
        onSelectTab={setActiveTab}
        sessions={sessionList}
        selectedDeviceId={selectedDeviceId}
        accounts={accounts}
        activeAccount={activeAccount}
        relayByDevice={relayByDevice}
        onSelectDevice={selectDevice}
        onAddDevice={() => {
          setActiveTab('dashboard');
          setDashboardMode('connect');
        }}
        onSwitchAccount={switchAccount}
        onRefreshCert={refreshCert}
        onRemoveAccount={removeAccount}
        onOpenQrLogin={() => setQrModalOpen(true)}
        onQuickScan={() => {
          setActiveTab('dashboard');
          setDashboardMode('connect');
          void scan();
        }}
        onQuickMirror={() => {
          if (selectedDeviceId) void openDesktop(selectedDeviceId);
        }}
        onOpenRelay={(deviceId) => void openRelay(deviceId)}
      />

      {activeTab === 'dashboard' && <DashboardView />}

      {activeTab === 'apps' && (
        <AppsView
          sessions={sessionList}
          selectedSession={activeSession}
          onSelectDevice={selectDevice}
          apps={activeApps}
          loading={activeAppsLoading}
          relayState={activeRelay}
          onRefreshApps={() => {
            if (selectedDeviceId) void refreshApps(selectedDeviceId);
          }}
          onOpenDesktop={() => {
            if (selectedDeviceId) void openDesktop(selectedDeviceId);
          }}
          onOpenApp={(pkg) => {
            if (selectedDeviceId) void openApp(selectedDeviceId, pkg);
          }}
          onOpenRelay={() => {
            if (selectedDeviceId) void openRelay(selectedDeviceId);
          }}
        />
      )}

      {activeTab === 'files' && <FilesTab />}

      {activeTab === 'clipboard' && (
        <ClipboardView
          sessions={sessionList}
          selectedDeviceId={selectedDeviceId}
          history={clipboardHistory}
          onToggle={toggleClipboard}
          onSendText={sendClipboardText}
        />
      )}

      {activeTab === 'camera' && (
        <CameraView
          sessions={sessionList}
          selectedSession={activeSession}
          onSelectDevice={selectDevice}
          config={config}
          onUpdateConfig={(next) => void saveConfig(next)}
          onOpenCamera={(camId, w, h) => {
            if (selectedDeviceId) openCamera(selectedDeviceId, camId, w, h);
          }}
        />
      )}

      {activeTab === 'settings' && <SettingsView />}

      {activeTab === 'logs' && <LogsTab />}

      <QrLoginModal
        open={qrModalOpen}
        onClose={() => setQrModalOpen(false)}
        onError={(m) => notify('error', m)}
      />

      <ActiveCallBanner />
      <ToastStack />
    </div>
  );
}
