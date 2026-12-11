import { useState } from 'react';
import { X } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { formatLinkKind } from '../lib/api';
import { mergeDiscoveredDevices } from '../lib/deviceDiscovery';
import { useI18n } from '../lib/i18n';
import { WindowControls } from '../components/WindowControls';
import { useAppStore } from '../store/appStore';
import { ConnectionSetupCards } from './dashboard/ConnectionSetupCards';
import { NearbyDiscoveryCard } from './dashboard/NearbyDiscoveryCard';
import { ConnectedSessionCard } from './dashboard/ConnectedSessionCard';
import { QuickFeatureCards } from './dashboard/QuickFeatureCards';

export function DashboardView() {
  const { t } = useI18n();
  const [networkOpen, setNetworkOpen] = useState(false);
  const {
    config,
    debugMode,
    activeAccount,
    session,
    interfaces,
    wifiInterfaces,
    selectedWifi,
    selectedLanIp,
    bleDevices,
    lanDevices,
    scanning,
    connecting,
    receivedDir,
    relayState,
    clipboardHistory,
    addDeviceOpen,
  } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      debugMode: s.debugMode,
      activeAccount: s.activeAccount,
      session: s.session,
      addDeviceOpen: s.addDeviceOpen,
      interfaces: s.interfaces,
      wifiInterfaces: s.wifiInterfaces,
      selectedWifi: s.selectedWifi,
      selectedLanIp: s.selectedLanIp,
      bleDevices: s.bleDevices,
      lanDevices: s.lanDevices,
      scanning: s.scanning,
      connecting: s.connecting,
      receivedDir: s.receivedDir,
      relayState: s.relayState,
      clipboardHistory: s.clipboardHistory,
    })),
  );
  const {
    selectWifi,
    selectLanIp,
    scan,
    connectDevice,
    connectBleP2p,
    connectBleLan,
    connectLan,
    cancelConnect,
    reconnectRemembered,
    connectRemembered,
    forgetRememberedDevice,
    upgradeP2p,
    disconnect,
    openDesktop,
    openRelay,
    toggleClipboard,
    sendFiles,
    openReceivedDir,
    setQrModalOpen,
    setAddDeviceOpen,
  } = useAppStore.getState();

  if (!config) return null;

  // Disconnected state, or pairing an extra device on top of a live one.
  if (!session.connected || addDeviceOpen) {
    const discovered = mergeDiscoveredDevices(lanDevices, bleDevices);
    const rememberedDevices =
      activeAccount === null
        ? []
        : (config.last_devices ?? []).filter(
            (device) => device.account_id === activeAccount.id,
          );
    const isPcProfile = activeAccount?.device_type === 4;

    return (
      <section className="ln-inset flex-1 flex flex-col min-w-0">
        <div
          data-tauri-drag-region
          className="h-[42px] px-5 flex items-center justify-between shrink-0"
          style={{ borderBottom: '1px solid var(--hc-border)' }}
        >
          <div className="flex items-center gap-2">
            <span className="text-[13px] font-medium tracking-[-0.015em]">{t('dashboard.title')}</span>
            {debugMode && (
              <span
                className="text-[10px] font-mono px-1.5 py-0.5 rounded"
                style={{
                  background: 'var(--hc-warning-bg)',
                  color: 'var(--hc-warning)',
                }}
              >
                DEBUG
              </span>
            )}
          </div>
          <div className="flex items-center gap-2">
            {addDeviceOpen && (
              <button
                type="button"
                onClick={() => setAddDeviceOpen(false)}
                className="ln-btn-sec px-2.5 py-1 text-xs"
              >
                {t('common.cancel')}
              </button>
            )}
            <button
              type="button"
              onClick={() => setNetworkOpen((v) => !v)}
              className="ln-btn-sec px-2.5 py-1 text-xs font-mono"
            >
              {networkOpen
                ? t('dashboard.hideNetwork')
                : selectedWifi || selectedLanIp || t('dashboard.networkOptions')}
            </button>
            <WindowControls />
          </div>
        </div>

        <div className="p-6 flex-1 overflow-y-auto space-y-4">
          <ConnectionSetupCards
            debugMode={debugMode}
            activeAccount={activeAccount}
            rememberedDevices={rememberedDevices}
            isPcProfile={isPcProfile}
            networkOpen={networkOpen}
            interfaces={interfaces}
            wifiInterfaces={wifiInterfaces}
            selectedWifi={selectedWifi}
            selectedLanIp={selectedLanIp}
            connecting={connecting}
            onSelectWifi={selectWifi}
            onSelectLanIp={selectLanIp}
            onConnectBleP2p={(address, name) => void connectBleP2p(address, name)}
            onConnectBleLan={(address, name) => void connectBleLan(address, name)}
            onConnectLan={(ip, port, name, localIp) => void connectLan(ip, port, name, localIp)}
            onReconnectAll={() => void reconnectRemembered()}
            onConnectRemembered={(device) => void connectRemembered(device)}
            onForgetRemembered={forgetRememberedDevice}
            onOpenQrLogin={() => setQrModalOpen(true)}
          />

          <NearbyDiscoveryCard
            discovered={discovered}
            scanning={scanning}
            connecting={connecting}
            hasActiveAccount={Boolean(activeAccount)}
            debugMode={debugMode}
            isPcProfile={isPcProfile}
            selectedWifi={selectedWifi}
            onScan={() => void scan()}
            onCancelConnect={() => void cancelConnect()}
            onConnectDevice={(dev) => void connectDevice(dev)}
            onConnectBleLan={(address, name) => void connectBleLan(address, name)}
            onConnectBleP2p={(address, name) => void connectBleP2p(address, name)}
          />
        </div>
      </section>
    );
  }

  // Connected state: crisp, zero-fluff Linear overview
  const canUpgradeP2p =
    session.link_kind === 'Lan' &&
    activeAccount?.device_type === 4 &&
    Boolean(selectedWifi);

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-2.5 text-xs min-w-0">
          <span
            className="w-2 h-2 rounded-full shrink-0"
            style={{ background: 'var(--hc-success)' }}
          />
          <span className="text-[13px] font-medium truncate">
            {session.peer_name || t('common.connectedPhone')}
          </span>
          <span
            className="px-2 py-0.5 rounded-full text-[11px] tabular shrink-0"
            style={{
              background: 'var(--hc-success-bg)',
              color: 'var(--hc-success)',
              border: '1px solid var(--hc-success-border)',
            }}
          >
            {formatLinkKind(session.link_kind, t)}
            {session.peer_ip ? ` · ${session.peer_ip}` : ''}
          </span>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          {canUpgradeP2p &&
            (connecting ? (
              <button
                type="button"
                onClick={() => void cancelConnect()}
                className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
              >
                <X size={11} />
                <span>{t('dashboard.cancelUpgrade')}</span>
              </button>
            ) : (
              <button
                type="button"
                disabled={connecting}
                onClick={() => void upgradeP2p()}
                className="ln-btn-sec px-2.5 py-1 text-xs"
              >
                {t('dashboard.upgradeP2p')}
              </button>
            ))}
          <button
            type="button"
            onClick={disconnect}
            className="ln-btn-sec px-2.5 py-1 text-xs"
          >
            {t('common.disconnect')}
          </button>
          <WindowControls />
        </div>
      </div>

      <div className="p-6 flex-1 overflow-y-auto flex flex-col gap-4">
        <ConnectedSessionCard
          session={session}
          activeAccount={activeAccount}
          relayState={relayState}
          onOpenDesktop={() => void openDesktop()}
          onOpenRelay={() => void openRelay()}
        />

        <QuickFeatureCards
          receivedDir={receivedDir}
          peerName={session.peer_name}
          clipboardEnabled={session.clipboard_enabled}
          latestClipboard={clipboardHistory[0] ?? null}
          onSendFiles={(paths) => void sendFiles(paths)}
          onOpenReceivedDir={openReceivedDir}
          onToggleClipboard={toggleClipboard}
        />
      </div>
    </section>
  );
}
