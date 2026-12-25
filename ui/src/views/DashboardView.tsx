import { useMemo, useState } from 'react';
import { Plus, X } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { formatLinkKind } from '../lib/api';
import { mergeDiscoveredDevices } from '../lib/deviceDiscovery';
import { useI18n } from '../lib/i18n';
import { WindowControls } from '../components/WindowControls';
import { DeviceIcon } from '../components/DevicePicker';
import {
  emptyRelayState,
  resolveLanInterface,
  resolveWifiInterface,
  useAppStore,
} from '../store/appStore';
import { ConnectionSetupCards } from './dashboard/ConnectionSetupCards';
import { NearbyDiscoveryCard } from './dashboard/NearbyDiscoveryCard';
import { ConnectedSessionCard } from './dashboard/ConnectedSessionCard';
import { CallQuickCard } from './dashboard/CallQuickCard';
import { QuickFeatureCards } from './dashboard/QuickFeatureCards';

export function DashboardView() {
  const { t } = useI18n();
  const [networkOpen, setNetworkOpen] = useState(false);
  const {
    config,
    debugMode,
    activeAccount,
    sessions,
    selectedDeviceId,
    dashboardMode,
    interfaces,
    wifiInterfaces,
    bleDevices,
    lanDevices,
    scanning,
    connectingTargets,
    receivedDir,
    relayByDevice,
    callsByDevice,
    clipboardHistory,
  } = useAppStore(
    useShallow((s) => ({
      config: s.config,
      debugMode: s.debugMode,
      activeAccount: s.activeAccount,
      sessions: s.sessions,
      selectedDeviceId: s.selectedDeviceId,
      dashboardMode: s.dashboardMode,
      interfaces: s.interfaces,
      wifiInterfaces: s.wifiInterfaces,
      bleDevices: s.bleDevices,
      lanDevices: s.lanDevices,
      scanning: s.scanning,
      connectingTargets: s.connectingTargets,
      receivedDir: s.receivedDir,
      relayByDevice: s.relayByDevice,
      callsByDevice: s.callsByDevice,
      clipboardHistory: s.clipboardHistory,
    })),
  );
  const {
    setDashboardMode,
    selectDevice,
    selectWifi,
    selectLanIp,
    scan,
    connectDevice,
    connectBleP2p,
    connectBleLan,
    connectLan,
    cancelConnect,
    connectSavedDevice,
    toggleSavedDeviceAutoConnect,
    forgetSavedDevice,
    upgradeP2p,
    disconnect,
    openDesktop,
    toggleRelay,
    openRelay,
    toggleClipboard,
    toggleCalling,
    dialNumber,
    sendFiles,
    openReceivedDir,
    setQrModalOpen,
  } = useAppStore.getState();

  const sessionList = useMemo(() => Object.values(sessions), [sessions]);
  const activeSession = selectedDeviceId ? sessions[selectedDeviceId] ?? null : null;
  const discovered = useMemo(
    () => mergeDiscoveredDevices(lanDevices, bleDevices),
    [lanDevices, bleDevices],
  );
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

  const isPcProfile = activeAccount?.device_type === 4;

  // Discovery & Saved Devices view (always reachable to connect additional devices)
  if (dashboardMode === 'connect' || !activeSession) {
    const savedDevices = activeAccount
      ? (config.known_devices ?? []).filter((d) => d.account_id === activeAccount.id)
      : [];

    return (
      <section className="ln-inset flex-1 flex flex-col min-w-0">
        <div
          data-tauri-drag-region
          className="h-[42px] px-5 flex items-center justify-between shrink-0"
          style={{ borderBottom: '1px solid var(--hc-border)' }}
        >
          <div className="flex items-center gap-2 min-w-0">
            <span className="text-[13px] font-medium tracking-[-0.015em]">
              {t('dashboard.connectTitle')}
            </span>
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
          <div className="flex items-center gap-2 shrink-0">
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
            savedDevices={savedDevices}
            sessions={sessions}
            isPcProfile={isPcProfile}
            networkOpen={networkOpen}
            interfaces={interfaces}
            wifiInterfaces={wifiInterfaces}
            selectedWifi={selectedWifi}
            selectedLanIp={selectedLanIp}
            connectingTargets={connectingTargets}
            onSelectWifi={selectWifi}
            onSelectLanIp={selectLanIp}
            onSelectConnectedDevice={(id) => {
              selectDevice(id);
              setDashboardMode('device');
            }}
            onConnectBleP2p={(address) => void connectBleP2p(address)}
            onConnectBleLan={(address) => void connectBleLan(address)}
            onConnectLan={(ip, port, localIp) => void connectLan(ip, port, localIp)}
            onConnectSavedDevice={(dev) => void connectSavedDevice(dev)}
            onToggleAutoConnect={toggleSavedDeviceAutoConnect}
            onForgetSavedDevice={forgetSavedDevice}
            onCancelConnect={(key) => void cancelConnect(key)}
            onOpenQrLogin={() => setQrModalOpen(true)}
          />

          <NearbyDiscoveryCard
            discovered={discovered}
            sessions={sessionList}
            scanning={scanning}
            connectingTargets={connectingTargets}
            hasActiveAccount={Boolean(activeAccount)}
            debugMode={debugMode}
            isPcProfile={isPcProfile}
            selectedWifi={selectedWifi}
            onScan={() => void scan()}
            onCancelConnect={(key) => void cancelConnect(key)}
            onSelectConnectedDevice={(id) => {
              selectDevice(id);
              setDashboardMode('device');
            }}
            onConnectDevice={(dev) => void connectDevice(dev)}
            onConnectBleLan={(address) => void connectBleLan(address)}
            onConnectBleP2p={(address) => void connectBleP2p(address)}
          />
        </div>
      </section>
    );
  }

  // Focused device overview
  const devId = activeSession.device_id;
  const relayState = relayByDevice[devId] ?? emptyRelayState(devId);
  const activeCall = callsByDevice[devId] ?? null;
  const upgrading = Boolean(connectingTargets[`upgrade:${devId}`]);
  const canUpgradeP2p =
    activeSession.link_kind === 'Lan' && isPcProfile && Boolean(selectedWifi);
  const latestDeviceClipboard =
    clipboardHistory.find(
      (entry) => entry.device_id === devId || entry.device_id === null,
    ) ?? null;

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-2 text-xs min-w-0">
          <span
            className="w-2 h-2 rounded-full shrink-0"
            style={{ background: 'var(--hc-success)' }}
          />
          <DeviceIcon deviceType={activeSession.device_type} size={14} className="opacity-70 shrink-0" />
          <span className="text-[13px] font-medium truncate">
            {activeSession.display_name || activeSession.device_id}
          </span>
          <span
            className="px-2 py-0.5 rounded-full text-[11px] tabular shrink-0"
            style={{
              background: 'var(--hc-success-bg)',
              color: 'var(--hc-success)',
              border: '1px solid var(--hc-success-border)',
            }}
          >
            {formatLinkKind(activeSession.link_kind, t)}
            {activeSession.peer_ip ? ` · ${activeSession.peer_ip}` : ''}
          </span>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            onClick={() => setDashboardMode('connect')}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
          >
            <Plus size={12} />
            <span>{t('sidebar.addDevice')}</span>
          </button>
          {canUpgradeP2p &&
            (upgrading ? (
              <button
                type="button"
                onClick={() => void cancelConnect(`upgrade:${devId}`)}
                className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
              >
                <X size={11} />
                <span>{t('dashboard.cancelUpgrade')}</span>
              </button>
            ) : (
              <button
                type="button"
                onClick={() => void upgradeP2p(devId)}
                className="ln-btn-sec px-2.5 py-1 text-xs"
              >
                {t('dashboard.upgradeP2p')}
              </button>
            ))}
          <button
            type="button"
            onClick={() => disconnect(devId)}
            className="ln-btn-sec px-2.5 py-1 text-xs"
          >
            {t('common.disconnect')}
          </button>
          <WindowControls />
        </div>
      </div>

      <div className="p-6 flex-1 overflow-y-auto flex flex-col gap-4">
        <ConnectedSessionCard
          session={activeSession}
          activeAccount={activeAccount}
          relayState={relayState}
          onOpenDesktop={() => void openDesktop(devId)}
          onToggleRelay={(enabled) => toggleRelay(devId, enabled)}
          onOpenRelay={() => void openRelay(devId)}
        />

        {activeSession.supports_calling && (
          <CallQuickCard
            key={devId}
            callingEnabled={activeSession.calling_enabled}
            hasActiveCall={Boolean(activeCall)}
            onToggleCalling={(enabled) => toggleCalling(devId, enabled)}
            onDial={(num) => dialNumber(devId, num)}
          />
        )}

        <QuickFeatureCards
          receivedDir={receivedDir}
          clipboardEnabled={activeSession.clipboard_enabled}
          latestClipboard={latestDeviceClipboard}
          onSendFiles={(paths) => void sendFiles(devId, paths)}
          onOpenReceivedDir={openReceivedDir}
          onToggleClipboard={(enabled) => toggleClipboard(devId, enabled)}
        />
      </div>
    </section>
  );
}
