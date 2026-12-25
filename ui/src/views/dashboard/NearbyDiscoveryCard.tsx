import { ArrowRight, Bluetooth, Check, RefreshCw, Smartphone, Wifi, X } from 'lucide-react';
import type { SessionSummary } from '../../lib/api';
import type { DiscoveredDevice } from '../../lib/deviceDiscovery';
import { useI18n } from '../../lib/i18n';

interface NearbyDiscoveryCardProps {
  discovered: DiscoveredDevice[];
  sessions: SessionSummary[];
  scanning: boolean;
  connectingTargets: Record<string, boolean>;
  hasActiveAccount: boolean;
  debugMode: boolean;
  isPcProfile: boolean;
  selectedWifi: string;
  onScan: () => void;
  onCancelConnect: (targetKey?: string) => void;
  onSelectConnectedDevice: (deviceId: string) => void;
  onConnectDevice: (dev: DiscoveredDevice) => void;
  onConnectBleLan: (address: string) => void;
  onConnectBleP2p: (address: string) => void;
}

function matchConnectedSession(
  dev: DiscoveredDevice,
  sessions: SessionSummary[],
): SessionSummary | undefined {
  return sessions.find((s) => {
    if (
      dev.ble?.address &&
      s.ble_address &&
      dev.ble.address.toLowerCase() === s.ble_address.toLowerCase()
    ) {
      return true;
    }
    if (dev.lan?.ip && s.peer_ip === dev.lan.ip) {
      return true;
    }
    if (dev.lan?.instance && s.device_id.toLowerCase() === dev.lan.instance.toLowerCase()) {
      return true;
    }
    return false;
  });
}

export function NearbyDiscoveryCard({
  discovered,
  sessions,
  scanning,
  connectingTargets,
  hasActiveAccount,
  debugMode,
  isPcProfile,
  selectedWifi,
  onScan,
  onCancelConnect,
  onSelectConnectedDevice,
  onConnectDevice,
  onConnectBleLan,
  onConnectBleP2p,
}: NearbyDiscoveryCardProps) {
  const { t } = useI18n();
  const discoveryConnectingKeys = Object.keys(connectingTargets).filter(
    (k) => !k.startsWith('upgrade:'),
  );
  const anyConnecting = discoveryConnectingKeys.length > 0;

  return (
    <>
      {/* Radar Bar */}
      <div className="ln-card p-4 flex items-center justify-between gap-4">
        <div className="flex items-center gap-3.5">
          <div className="relative w-10 h-10 flex items-center justify-center shrink-0">
            {(scanning || anyConnecting) && (
              <>
                <span
                  className="radar-ring absolute inset-0 rounded-full"
                  style={{ border: '1.5px solid var(--hc-primary)' }}
                />
                <span
                  className="radar-ring-delay absolute inset-0 rounded-full"
                  style={{ border: '1.5px solid var(--hc-primary)' }}
                />
              </>
            )}
            <div
              className="w-8 h-8 rounded-full flex items-center justify-center relative z-10"
              style={{
                background: 'var(--hc-sub)',
                border: '1px solid var(--hc-border-strong)',
                color: 'var(--hc-primary)',
              }}
            >
              <Bluetooth size={14} />
            </div>
          </div>
          <div className="text-[13px] font-medium">
            {anyConnecting
              ? t('dashboard.connecting')
              : scanning
                ? t('dashboard.scanning')
                : t('dashboard.nearbyDevices', { count: discovered.length })}
          </div>
        </div>

        <div className="flex items-center gap-2">
          {anyConnecting && (
            <button
              type="button"
              onClick={() => {
                for (const key of discoveryConnectingKeys) {
                  onCancelConnect(key);
                }
              }}
              className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
            >
              <X size={12} />
              <span>{t('common.cancel')}</span>
            </button>
          )}
          <button
            type="button"
            disabled={scanning || !hasActiveAccount}
            onClick={onScan}
            className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
          >
            <RefreshCw size={12} className={scanning ? 'animate-spin' : ''} />
            <span>{scanning ? t('dashboard.scanningBtn') : t('dashboard.scanBtn')}</span>
          </button>
        </div>
      </div>

      {/* Unified Discovered Devices */}
      {discovered.length > 0 && (
        <div className="space-y-2">
          {discovered.map((dev) => {
            const connected = matchConnectedSession(dev, sessions);
            const candidateKeys = [
              dev.key,
              dev.ble ? `ble:${dev.ble.address.trim().toUpperCase()}` : null,
              dev.lan ? `lan:${dev.lan.ip}:${dev.lan.port}` : null,
            ].filter((k): k is string => Boolean(k));
            const activeConnectKey = candidateKeys.find((k) => connectingTargets[k]) ?? null;
            const isConnecting = activeConnectKey !== null;
            return (
              <div
                key={dev.key}
                className="ln-card p-3.5 flex items-center justify-between gap-4"
              >
                <div className="flex items-center gap-3 min-w-0">
                  <div
                    className="w-8 h-8 rounded-[6px] flex items-center justify-center shrink-0"
                    style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
                  >
                    {dev.lan ? <Wifi size={14} /> : <Smartphone size={14} />}
                  </div>
                  <div className="min-w-0">
                    <div className="flex items-center gap-2">
                      <span className="text-[13px] font-medium truncate">{dev.name}</span>
                      {connected && (
                        <span
                          className="text-[11px] px-1.5 py-0.5 rounded-full shrink-0"
                          style={{
                            background: 'var(--hc-success-bg)',
                            color: 'var(--hc-success)',
                            border: '1px solid var(--hc-success-border)',
                          }}
                        >
                          {t('common.connected')}
                        </span>
                      )}
                      {dev.lan && (
                        <span
                          className="text-[11px] px-1.5 py-0.5 rounded-full shrink-0"
                          style={{
                            background: 'var(--hc-success-bg)',
                            color: 'var(--hc-success)',
                            border: '1px solid var(--hc-success-border)',
                          }}
                        >
                          {t('common.lan')}
                        </span>
                      )}
                      {dev.sameAccount && (
                        <span
                          className="text-[11px] px-1.5 py-0.5 rounded-full shrink-0"
                          style={{
                            background: 'var(--hc-success-bg)',
                            color: 'var(--hc-success)',
                            border: '1px solid var(--hc-success-border)',
                          }}
                        >
                          {t('common.sameAccount')}
                        </span>
                      )}
                    </div>
                    <div
                      className="text-[11px] font-mono tabular mt-0.5 truncate"
                      style={{ color: 'var(--hc-text-subtle)' }}
                    >
                      {dev.lan
                        ? `${dev.lan.ip}:${dev.lan.port}${dev.ble ? ` · ${dev.ble.address}` : ''}`
                        : dev.ble
                          ? `${dev.ble.address}${dev.ble.rssi !== null ? ` · ${dev.ble.rssi} dBm` : ''}`
                          : ''}
                    </div>
                  </div>
                </div>

                <div className="flex items-center gap-2 shrink-0">
                  {debugMode && !connected && dev.ble && (
                    <>
                      <button
                        type="button"
                        disabled={isConnecting}
                        onClick={() => onConnectBleLan(dev.ble!.address)}
                        className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1"
                      >
                        <Wifi size={12} />
                        <span>BLE → LAN</span>
                      </button>
                      {isPcProfile && (
                        <button
                          type="button"
                          disabled={isConnecting || !selectedWifi}
                          onClick={() => onConnectBleP2p(dev.ble!.address)}
                          className="ln-btn-sec px-2.5 py-1.5 text-xs"
                        >
                          BLE → P2P
                        </button>
                      )}
                    </>
                  )}
                  {connected ? (
                    <button
                      type="button"
                      onClick={() => onSelectConnectedDevice(connected.device_id)}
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
                      onClick={() => onConnectDevice(dev)}
                      className="ln-btn-primary px-3.5 py-1.5 text-xs flex items-center gap-1.5"
                    >
                      <span>{t('common.connect')}</span>
                      <ArrowRight size={12} />
                    </button>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </>
  );
}
