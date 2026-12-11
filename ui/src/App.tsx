import { useShallow } from 'zustand/react/shallow';
import { useI18n } from './lib/i18n';
import { useAppStore } from './store/appStore';
import { useLiveStore } from './store/liveStore';
import { useAppBootstrap } from './hooks/useAppBootstrap';
import { useDaemonEvents } from './hooks/useDaemonEvents';
import { Sidebar } from './components/Sidebar';
import { EulaGate } from './components/EulaGate';
import { QrLoginModal } from './components/QrLoginModal';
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
  const { config, session, receivedDir } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      session: s.session,
      receivedDir: s.receivedDir,
    })),
  );
  const { activeTransferIds, transferState } = useLiveStore(
    useShallow((s) => ({
      activeTransferIds: s.activeTransferIds,
      transferState: s.transferState,
    })),
  );
  const { saveConfig, sendFiles, cancelTransfers, openReceivedDir } = useAppStore.getState();

  if (!config) return null;

  return (
    <FilesView
      session={session}
      receivedDir={receivedDir}
      activeTransferIds={activeTransferIds}
      transferState={transferState}
      onSendFiles={(paths) => void sendFiles(paths)}
      onCancelTransfers={cancelTransfers}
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
    session,
    connecting,
    reconnectPrompt,
    versionInfo,
    mismatchDismissed,
    restartingDaemon,
  } = useAppStore(
    useShallow((s) => ({
      session: s.session,
      connecting: s.connecting,
      reconnectPrompt: s.reconnectPrompt,
      versionInfo: s.versionInfo,
      mismatchDismissed: s.mismatchDismissed,
      restartingDaemon: s.restartingDaemon,
    })),
  );
  const { setReconnectPrompt, setMismatchDismissed, reconnectRemembered, restartDaemon } =
    useAppStore.getState();
  const toasts = useLiveStore((s) => s.toasts);

  const showMismatch = Boolean(versionInfo?.version_mismatch && !mismatchDismissed);
  const showReconnect = Boolean(reconnectPrompt && !session.connected && !connecting);

  if (toasts.length === 0 && !showMismatch && !showReconnect) {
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
      {showReconnect && reconnectPrompt && (
        <div className="ln-popover px-3 py-2 text-xs flex items-center justify-between gap-2.5">
          <span className="truncate" style={{ color: 'var(--hc-text)' }}>
            {t('app.disconnectedPrompt', { name: reconnectPrompt })}
          </span>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              onClick={() => {
                setReconnectPrompt(null);
                void reconnectRemembered();
              }}
              className="ln-btn-primary px-2.5 py-1 text-[11px]"
            >
              {t('common.reconnect')}
            </button>
            <button
              type="button"
              onClick={() => setReconnectPrompt(null)}
              className="ln-btn-sec px-2 py-1 text-[11px]"
            >
              {t('common.ignore')}
            </button>
          </div>
        </div>
      )}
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
    accounts,
    activeAccount,
    session,
    devices,
    interfaces,
    wifiInterfaces,
    apps,
    appsLoading,
    relayState,
    clipboardHistory,
    qrModalOpen,
  } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      showWizard: s.showWizard,
      activeTab: s.activeTab,
      accounts: s.accounts,
      activeAccount: s.activeAccount,
      session: s.session,
      devices: s.devices,
      interfaces: s.interfaces,
      wifiInterfaces: s.wifiInterfaces,
      apps: s.apps,
      appsLoading: s.appsLoading,
      relayState: s.relayState,
      clipboardHistory: s.clipboardHistory,
      qrModalOpen: s.qrModalOpen,
    })),
  );
  const {
    setShowWizard,
    setActiveTab,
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
    selectDevice,
    setAddDeviceOpen,
  } = useAppStore.getState();

  if (!config) {
    return (
      <div className="h-full w-full flex items-center justify-center text-xs" style={{ color: 'var(--hc-text-muted)', background: 'var(--hc-shell)' }}>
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
    <div className="h-full w-full flex overflow-hidden relative" style={{ background: 'var(--hc-shell-bg)' }}>
      <Sidebar
        activeTab={activeTab}
        onSelectTab={setActiveTab}
        session={session}
        devices={devices}
        onSelectDevice={(id) => void selectDevice(id)}
        onAddDevice={() => {
          setActiveTab('dashboard');
          setAddDeviceOpen(true);
        }}
        accounts={accounts}
        activeAccount={activeAccount}
        relayState={relayState}
        onSwitchAccount={switchAccount}
        onRefreshCert={refreshCert}
        onRemoveAccount={removeAccount}
        onOpenQrLogin={() => setQrModalOpen(true)}
        onQuickScan={() => {
          setActiveTab('dashboard');
          if (!session.connected) void scan();
        }}
        onQuickMirror={() => void openDesktop()}
        onOpenRelay={() => void openRelay()}
      />

      {activeTab === 'dashboard' && <DashboardView />}

      {activeTab === 'apps' && (
        <AppsView
          session={session}
          apps={apps}
          loading={appsLoading}
          relayState={relayState}
          onRefreshApps={() => void refreshApps()}
          onOpenDesktop={() => void openDesktop()}
          onOpenApp={(pkg) => void openApp(pkg)}
          onOpenRelay={() => void openRelay()}
        />
      )}

      {activeTab === 'files' && <FilesTab />}

      {activeTab === 'clipboard' && (
        <ClipboardView
          session={session}
          history={clipboardHistory}
          onToggle={toggleClipboard}
          onSendText={sendClipboardText}
        />
      )}

      {activeTab === 'camera' && (
        <CameraView
          session={session}
          config={config}
          onUpdateConfig={(next) => void saveConfig(next)}
          onOpenCamera={openCamera}
        />
      )}

      {activeTab === 'settings' && <SettingsView />}

      {activeTab === 'logs' && <LogsTab />}

      <QrLoginModal
        open={qrModalOpen}
        onClose={() => setQrModalOpen(false)}
        onError={(m) => notify('error', m)}
      />

      <ToastStack />
    </div>
  );
}
