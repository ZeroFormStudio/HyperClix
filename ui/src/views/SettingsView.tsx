import { useMemo } from 'react';
import { useShallow } from 'zustand/react/shallow';
import { WindowControls } from '../components/WindowControls';
import {
  resolveLanInterface,
  resolveWifiInterface,
  useAppStore,
} from '../store/appStore';
import { useLiveStore } from '../store/liveStore';
import { useI18n } from '../lib/i18n';
import { GeneralSettingsSection } from './settings/GeneralSettingsSection';
import { TransferSettingsSection } from './settings/TransferSettingsSection';
import { MediaSettingsSection } from './settings/MediaSettingsSection';
import { SystemSettingsSection } from './settings/SystemSettingsSection';

export function SettingsView() {
  const { t } = useI18n();
  const { notify } = useLiveStore.getState();
  const {
    config,
    backgroundBlurSupported,
    sessions,
    appsByDevice,
    receivedDir,
    interfaces,
    wifiInterfaces,
    versionInfo,
    restartingDaemon,
  } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      backgroundBlurSupported: s.backgroundBlurSupported,
      sessions: s.sessions,
      appsByDevice: s.appsByDevice,
      receivedDir: s.receivedDir,
      interfaces: s.interfaces,
      wifiInterfaces: s.wifiInterfaces,
      versionInfo: s.versionInfo,
      restartingDaemon: s.restartingDaemon,
    })),
  );
  const {
    restartDaemon,
    selectLanIp,
    selectWifi,
    patchConfig,
    setAppWindowSize,
    resetAppWindowSizes,
    resetViewerPositions,
    setShowWizard,
  } = useAppStore.getState();

  const selectedLanIp = useMemo(
    () =>
      resolveLanInterface(interfaces, config?.preferred_lan_iface, config?.preferred_lan_ip)
        ?.address ?? '',
    [interfaces, config?.preferred_lan_iface, config?.preferred_lan_ip],
  );
  const selectedWifi = useMemo(
    () => resolveWifiInterface(wifiInterfaces, config?.preferred_wifi_iface),
    [wifiInterfaces, config?.preferred_wifi_iface],
  );

  if (!config) return null;

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <span className="text-[13px] font-medium tracking-[-0.015em]">{t('nav.settings')}</span>
        <WindowControls />
      </div>

      <div className="p-6 flex-1 overflow-y-auto space-y-3 text-xs">
        <GeneralSettingsSection
          config={config}
          backgroundBlurSupported={backgroundBlurSupported}
          onPatchConfig={(updater) => void patchConfig(updater)}
        />

        <TransferSettingsSection
          config={config}
          receivedDir={receivedDir}
          interfaces={interfaces}
          wifiInterfaces={wifiInterfaces}
          selectedLanIp={selectedLanIp}
          selectedWifi={selectedWifi}
          onSelectLanIp={selectLanIp}
          onSelectWifi={selectWifi}
          onPatchConfig={(updater) => void patchConfig(updater)}
        />

        <MediaSettingsSection
          config={config}
          onPatchConfig={(updater) => void patchConfig(updater)}
          onResetViewerPositions={() => void resetViewerPositions()}
        />

        <SystemSettingsSection
          config={config}
          sessions={sessions}
          appsByDevice={appsByDevice}
          versionInfo={versionInfo}
          restartingDaemon={restartingDaemon}
          onRestartDaemon={() => void restartDaemon()}
          onSetAppWindowSize={(pkg, w, h) => void setAppWindowSize(pkg, w, h)}
          onResetAppWindowSizes={() => void resetAppWindowSizes()}
          onRerunWizard={() => setShowWizard(true)}
          onError={(m) => notify('error', m)}
        />
      </div>
    </section>
  );
}
