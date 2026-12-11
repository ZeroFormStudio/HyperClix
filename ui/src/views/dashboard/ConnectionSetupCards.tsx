import { useState } from 'react';
import { ArrowRight, History, Wifi, X } from 'lucide-react';
import type { AccountSummary, InterfaceDto, LastDeviceConfig } from '../../lib/api';
import { Select } from '../../components/Select';
import { useI18n } from '../../lib/i18n';

interface ConnectionSetupCardsProps {
  debugMode: boolean;
  activeAccount: AccountSummary | null;
  /** Phones remembered for this account, most recent first. */
  rememberedDevices: LastDeviceConfig[];
  isPcProfile: boolean;
  networkOpen: boolean;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  selectedWifi: string;
  selectedLanIp: string;
  connecting: boolean;
  onSelectWifi: (iface: string) => void;
  onSelectLanIp: (ip: string) => void;
  onConnectBleP2p: (address: string, name?: string) => void;
  onConnectBleLan: (address: string, name?: string) => void;
  onConnectLan: (peerIp: string, port: number, name?: string, localIp?: string) => void;
  /** Reconnect every remembered device at once. */
  onReconnectAll: () => void;
  /** Reconnect one remembered device. */
  onConnectRemembered: (device: LastDeviceConfig) => void;
  /** Forget one remembered device. */
  onForgetRemembered: (device: LastDeviceConfig) => void;
  onOpenQrLogin: () => void;
}

export function ConnectionSetupCards({
  debugMode,
  activeAccount,
  rememberedDevices,
  isPcProfile,
  networkOpen,
  interfaces,
  wifiInterfaces,
  selectedWifi,
  selectedLanIp,
  connecting,
  onSelectWifi,
  onSelectLanIp,
  onConnectBleP2p,
  onConnectBleLan,
  onConnectLan,
  onReconnectAll,
  onConnectRemembered,
  onForgetRemembered,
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

      {rememberedDevices.length > 0 && (
        <div className="ln-card divide-y divide-[var(--hc-border)]">
          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="flex items-center gap-3 min-w-0">
              <div
                className="w-8 h-8 rounded-[6px] flex items-center justify-center shrink-0"
                style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
              >
                <History size={14} style={{ color: 'var(--hc-text-muted)' }} />
              </div>
              <div className="min-w-0">
                <div className="text-[13px] font-medium truncate">
                  {t('dashboard.rememberedDevices', { count: rememberedDevices.length })}
                </div>
                <div
                  className="text-[11px] truncate"
                  style={{ color: 'var(--hc-text-subtle)' }}
                >
                  {t('dashboard.rememberedDevicesHint')}
                </div>
              </div>
            </div>
            <button
              type="button"
              disabled={connecting}
              onClick={onReconnectAll}
              className="ln-btn-primary px-3.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <span>{t('dashboard.reconnectAll')}</span>
              <ArrowRight size={12} />
            </button>
          </div>

          {rememberedDevices.map((device, index) => {
            const address =
              [
                device.lan_ip && device.lan_port
                  ? `${device.lan_ip}:${device.lan_port}`
                  : device.lan_ip,
                device.ble_address ? `${t('common.ble')} ${device.ble_address}` : null,
              ]
                .filter(Boolean)
                .join(' · ') || t('dashboard.lastConnected');
            return (
              <div
                key={`${device.ble_address ?? ''}|${device.lan_ip ?? ''}|${index}`}
                className="p-3 flex items-center justify-between gap-3"
              >
                <div className="flex items-center gap-3 min-w-0">
                  <div
                    className="w-1.5 h-1.5 rounded-full shrink-0"
                    style={{ background: 'var(--hc-text-subtle)', opacity: 0.6 }}
                  />
                  <div className="min-w-0">
                    <div className="text-[13px] font-medium truncate">
                      {device.name || device.ble_address || device.lan_ip}
                    </div>
                    <div
                      className="text-[11px] font-mono tabular truncate"
                      style={{ color: 'var(--hc-text-subtle)' }}
                    >
                      {address}
                    </div>
                  </div>
                </div>
                <div className="flex items-center gap-1.5 shrink-0">
                  {debugMode && device.ble_address && (
                    <>
                      <button
                        type="button"
                        disabled={connecting}
                        onClick={() => onConnectBleLan(device.ble_address!, device.name)}
                        className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
                      >
                        <Wifi size={12} />
                        <span>BLE → LAN</span>
                      </button>
                      {isPcProfile && (
                        <button
                          type="button"
                          disabled={connecting || !selectedWifi}
                          onClick={() => onConnectBleP2p(device.ble_address!, device.name)}
                          className="ln-btn-sec px-2.5 py-1 text-xs"
                        >
                          BLE → P2P
                        </button>
                      )}
                    </>
                  )}
                  <button
                    type="button"
                    disabled={connecting}
                    onClick={() => onConnectRemembered(device)}
                    className="ln-btn-sec px-2.5 py-1 text-xs"
                  >
                    {t('common.connect')}
                  </button>
                  <button
                    type="button"
                    disabled={connecting}
                    onClick={() => onForgetRemembered(device)}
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
                  disabled={connecting || !manualHost.trim()}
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
