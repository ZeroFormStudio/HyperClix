import { useState } from 'react';
import { ArrowRight, Check, Wifi, X } from 'lucide-react';
import type {
  AccountSummary,
  InterfaceDto,
  SavedDeviceConfig,
  SessionSummary,
} from '../../lib/api';
import { Select } from '../../components/Select';
import { Switch } from '../../components/SettingToggleRow';
import { DeviceIcon } from '../../components/DevicePicker';
import { useI18n } from '../../lib/i18n';

interface ConnectionSetupCardsProps {
  debugMode: boolean;
  activeAccount: AccountSummary | null;
  savedDevices: SavedDeviceConfig[];
  sessions: Record<string, SessionSummary>;
  isPcProfile: boolean;
  networkOpen: boolean;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  selectedWifi: string;
  selectedLanIp: string;
  connectingTargets: Record<string, boolean>;
  onSelectWifi: (iface: string) => void;
  onSelectLanIp: (ip: string) => void;
  onSelectConnectedDevice: (deviceId: string) => void;
  onConnectBleP2p: (address: string) => void;
  onConnectBleLan: (address: string) => void;
  onConnectLan: (peerIp: string, port: number, localIp?: string) => void;
  onConnectSavedDevice: (dev: SavedDeviceConfig) => void;
  onToggleAutoConnect: (deviceId: string) => void;
  onForgetSavedDevice: (deviceId: string) => void;
  onCancelConnect: (targetKey?: string) => void;
  onOpenQrLogin: () => void;
}

export function ConnectionSetupCards({
  debugMode,
  activeAccount,
  savedDevices,
  sessions,
  isPcProfile,
  networkOpen,
  interfaces,
  wifiInterfaces,
  selectedWifi,
  selectedLanIp,
  connectingTargets,
  onSelectWifi,
  onSelectLanIp,
  onSelectConnectedDevice,
  onConnectBleP2p,
  onConnectBleLan,
  onConnectLan,
  onConnectSavedDevice,
  onToggleAutoConnect,
  onForgetSavedDevice,
  onCancelConnect,
  onOpenQrLogin,
}: ConnectionSetupCardsProps) {
  const { t } = useI18n();
  const [manualHost, setManualHost] = useState('');

  const handleManualConnect = () => {
    const trimmed = manualHost.trim();
    if (!trimmed) return;
    const [ip, portStr] = trimmed.split(':');
    const port = Number(portStr || '0');
    if (ip && port > 0 && port <= 65535) {
      onConnectLan(ip, port);
    }
  };

  return (
    <>
      {!activeAccount && (
        <div className="ln-card p-4 flex items-center justify-between">
          <span className="text-xs">{t('dashboard.noAccount')}</span>
          <button
            type="button"
            onClick={onOpenQrLogin}
            className="ln-btn-primary px-3 py-1.5 text-xs"
          >
            {t('dashboard.qrLogin')}
          </button>
        </div>
      )}

      {savedDevices.length > 0 && (
        <div className="space-y-2">
          <div className="text-[11px] font-medium px-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('dashboard.savedDevices', { count: savedDevices.length })}
          </div>
          {savedDevices.map((saved) => {
            const candidateKeys = [
              `saved:${saved.device_id}`,
              saved.ble_address ? `ble:${saved.ble_address.trim().toUpperCase()}` : null,
              saved.lan_ip && saved.lan_port ? `lan:${saved.lan_ip}:${saved.lan_port}` : null,
            ].filter((k): k is string => Boolean(k));
            const activeConnectKey = candidateKeys.find((k) => connectingTargets[k]) ?? null;
            const isConnecting = activeConnectKey !== null;
            const onlineSession =
              sessions[saved.device_id] ??
              Object.values(sessions).find(
                (s) =>
                  (saved.ble_address &&
                    s.ble_address &&
                    s.ble_address.toLowerCase() === saved.ble_address.toLowerCase()) ||
                  (saved.lan_ip && s.peer_ip === saved.lan_ip),
              );
            return (
              <div
                key={saved.device_id}
                className="ln-card p-3.5 flex items-center justify-between gap-4"
              >
                <div className="flex items-center gap-3 min-w-0">
                  <div
                    className="w-8 h-8 rounded-[6px] flex items-center justify-center shrink-0"
                    style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
                  >
                    <DeviceIcon
                      deviceType={saved.device_type}
                      size={14}
                      className="opacity-75"
                    />
                  </div>
                  <div className="min-w-0">
                    <div className="flex items-center gap-2">
                      <span className="text-[13px] font-medium truncate">
                        {saved.name || saved.ble_address || saved.lan_ip || saved.device_id}
                      </span>
                      {onlineSession && (
                        <span
                          className="text-[10.5px] px-1.5 py-0.5 rounded-full shrink-0"
                          style={{
                            background: 'var(--hc-success-bg)',
                            color: 'var(--hc-success)',
                            border: '1px solid var(--hc-success-border)',
                          }}
                        >
                          {t('common.connected')}
                        </span>
                      )}
                    </div>
                    <div
                      className="text-[11px] font-mono tabular mt-0.5 truncate"
                      style={{ color: 'var(--hc-text-subtle)' }}
                    >
                      {saved.lan_ip && saved.lan_port
                        ? `${saved.lan_ip}:${saved.lan_port}${saved.ble_address ? ` · ${saved.ble_address}` : ''}`
                        : saved.ble_address || saved.lan_ip || saved.device_id}
                    </div>
                  </div>
                </div>

                <div className="flex items-center gap-2 shrink-0">
                  <div
                    className="flex items-center gap-1.5 pr-1"
                    title={t('dashboard.autoConnectDeviceHint')}
                  >
                    <span className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
                      {t('dashboard.autoConnectDevice')}
                    </span>
                    <Switch
                      checked={saved.auto_connect}
                      ariaLabel={t('dashboard.autoConnectDevice')}
                      onToggle={() => onToggleAutoConnect(saved.device_id)}
                    />
                  </div>

                  {debugMode && !onlineSession && saved.ble_address && (
                    <>
                      <button
                        type="button"
                        disabled={isConnecting}
                        onClick={() => onConnectBleLan(saved.ble_address!)}
                        className="ln-btn-sec px-2 py-1.5 text-xs flex items-center gap-1"
                      >
                        <Wifi size={12} />
                        <span>BLE → LAN</span>
                      </button>
                      {isPcProfile && (
                        <button
                          type="button"
                          disabled={isConnecting || !selectedWifi}
                          onClick={() => onConnectBleP2p(saved.ble_address!)}
                          className="ln-btn-sec px-2 py-1.5 text-xs"
                        >
                          BLE → P2P
                        </button>
                      )}
                    </>
                  )}

                  {onlineSession ? (
                    <button
                      type="button"
                      onClick={() => onSelectConnectedDevice(onlineSession.device_id)}
                      className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1"
                    >
                      <Check size={12} />
                      <span>{t('dashboard.viewDevice')}</span>
                    </button>
                  ) : activeConnectKey ? (
                    <button
                      type="button"
                      onClick={() => onCancelConnect(activeConnectKey)}
                      className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1"
                    >
                      <X size={12} />
                      <span>{t('common.cancel')}</span>
                    </button>
                  ) : (
                    <button
                      type="button"
                      onClick={() => onConnectSavedDevice(saved)}
                      className="ln-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5"
                    >
                      <span>{t('common.connect')}</span>
                      <ArrowRight size={12} />
                    </button>
                  )}

                  <button
                    type="button"
                    disabled={isConnecting}
                    onClick={() => onForgetSavedDevice(saved.device_id)}
                    className="ln-icon-btn"
                    title={t('dashboard.forgetDevice')}
                  >
                    <X size={13} />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {networkOpen && (
        <div
          className={`ln-card p-3.5 grid gap-3 text-xs ${debugMode ? 'grid-cols-3' : 'grid-cols-2'}`}
        >
          <div>
            <div className="text-[11px] mb-1" style={{ color: 'var(--hc-text-subtle)' }}>
              {t('dashboard.wifiP2pIface')}
            </div>
            <Select
              mono
              className="w-full"
              value={selectedWifi}
              onChange={onSelectWifi}
              placeholder={t('dashboard.noWifiIface')}
              options={wifiInterfaces.map((iface) => ({ value: iface, label: iface }))}
            />
          </div>

          <div>
            <div className="text-[11px] mb-1" style={{ color: 'var(--hc-text-subtle)' }}>
              {t('dashboard.lanIface')}
            </div>
            <Select
              mono
              className="w-full"
              value={selectedLanIp}
              onChange={onSelectLanIp}
              placeholder={t('dashboard.noIpv4Iface')}
              options={interfaces.map((i) => ({
                value: i.address,
                label: `${i.name} · ${i.address}`,
              }))}
            />
          </div>

          {debugMode && (
            <div>
              <div className="text-[11px] mb-1" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('dashboard.manualHost')}
              </div>
              <div className="flex gap-1.5">
                <input
                  value={manualHost}
                  onChange={(e) => setManualHost(e.target.value)}
                  onKeyDown={(e) => e.key === 'Enter' && handleManualConnect()}
                  placeholder="192.168.1.x:34886"
                  className="ln-sub flex-1 px-2 py-1.5 text-xs font-mono outline-none min-w-0"
                  style={{ color: 'var(--hc-text)' }}
                />
                <button
                  type="button"
                  disabled={!manualHost.trim()}
                  onClick={handleManualConnect}
                  className="ln-btn-sec px-2.5 py-1.5 text-xs shrink-0"
                >
                  {t('dashboard.directConnect')}
                </button>
              </div>
            </div>
          )}
        </div>
      )}
    </>
  );
}
