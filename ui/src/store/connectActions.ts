import {
  api,
  type AccountSummary,
  type AppConfig,
  type SavedDeviceConfig,
  type SessionSummary,
} from '../lib/api';
import type { DiscoveredDevice } from '../lib/deviceDiscovery';
import { translate } from '../lib/i18n';
import { runAction, useLiveStore } from './liveStore';

export const manualDisconnectIds = new Set<string>();
const cancelledConnectTargets = new Set<string>();

const notify = (kind: 'info' | 'error', text: string) =>
  useLiveStore.getState().notify(kind, text);

/** Merge active `SessionSummary` fields into `known_devices`; returns `null` when unchanged. */
export function mergeKnownDevices(
  prevList: SavedDeviceConfig[],
  sessions: SessionSummary[],
  activeAccount: AccountSummary | null,
): SavedDeviceConfig[] | null {
  if (!activeAccount || sessions.length === 0) return null;
  let nextList = prevList;
  let changed = false;

  for (const s of sessions) {
    if (!s.device_id || (s.account_id && s.account_id !== activeAccount.id)) continue;
    const existing = nextList.find(
      (d) =>
        d.device_id === s.device_id ||
        (s.ble_address &&
          d.ble_address &&
          d.ble_address.toLowerCase() === s.ble_address.toLowerCase()),
    );
    const isLan = s.link_kind === 'Lan';
    const nextName = s.display_name || existing?.name || s.device_id;
    const nextType = s.device_type || existing?.device_type || 0;
    const nextBle = s.ble_address ?? existing?.ble_address ?? null;
    const nextLanIp = isLan ? (s.peer_ip ?? existing?.lan_ip ?? null) : (existing?.lan_ip ?? null);
    const nextLanPort = isLan
      ? (s.peer_port ?? existing?.lan_port ?? null)
      : (existing?.lan_port ?? null);

    const same =
      existing &&
      existing.device_id === s.device_id &&
      existing.name === nextName &&
      existing.device_type === nextType &&
      existing.ble_address === nextBle &&
      existing.lan_ip === nextLanIp &&
      existing.lan_port === nextLanPort &&
      existing.account_id === activeAccount.id;
    if (same) continue;

    const updated: SavedDeviceConfig = {
      device_id: s.device_id,
      name: nextName,
      device_type: nextType,
      ble_address: nextBle,
      lan_ip: nextLanIp,
      lan_port: nextLanPort,
      account_id: activeAccount.id,
      auto_connect: existing?.auto_connect ?? true,
      last_connected_ms: Date.now(),
    };
    const others = nextList.filter((d) => d !== existing && d.device_id !== s.device_id);
    nextList = [updated, ...others];
    changed = true;
  }
  return changed ? nextList : null;
}

export interface ConnectStoreDeps {
  getConfig: () => AppConfig | null;
  getSelectedLanIp: () => string;
  getSelectedWifi: () => string;
  getConnectingTargets: () => Record<string, boolean>;
  getSessions: () => Record<string, SessionSummary>;
  setConnecting: (targetKey: string, active: boolean) => void;
  onConnected: (session: SessionSummary, refreshLive: boolean) => Promise<void>;
  dismissReconnectPrompt: (deviceId: string) => void;
  clearReconnectPrompts: () => void;
}

export function createConnectActions(deps: ConnectStoreDeps) {
  const runConnect = async (
    targetKey: string,
    action: () => Promise<SessionSummary>,
    options?: {
      refreshLive?: boolean;
      onError?: (err: unknown, cancelled: boolean) => void;
    },
  ) => {
    cancelledConnectTargets.delete(targetKey);
    deps.setConnecting(targetKey, true);
    try {
      const session = await action();
      await deps.onConnected(session, options?.refreshLive ?? true);
    } catch (err) {
      const wasCancelled = cancelledConnectTargets.has(targetKey);
      if (options?.onError) {
        options.onError(err, wasCancelled);
      } else if (!wasCancelled) {
        notify('error', String(err));
      }
    } finally {
      cancelledConnectTargets.delete(targetKey);
      deps.setConnecting(targetKey, false);
    }
  };

  return {
    cancelConnect: async (targetKey?: string) => {
      if (targetKey) {
        cancelledConnectTargets.add(targetKey);
      } else {
        for (const k of Object.keys(deps.getConnectingTargets())) {
          cancelledConnectTargets.add(k);
        }
      }
      await runAction(() => api.cancelConnect(targetKey));
    },

    connectDevice: async (dev: DiscoveredDevice) => {
      const cur = deps.getConfig();
      if (!cur) return;
      await runConnect(dev.key, () =>
        api.connectDevice({
          target_key: dev.key,
          local_ip: dev.lan?.local_ip || deps.getSelectedLanIp(),
          lan_ip: dev.lan?.ip ?? null,
          lan_port: dev.lan?.port ?? null,
          ble_address: dev.ble?.address ?? null,
          device_name: cur.device_name,
          wifi_iface: deps.getSelectedWifi(),
        }),
      );
    },

    connectBleP2p: async (address: string) => {
      const cur = deps.getConfig();
      if (!cur) return;
      const targetKey = `ble:${address.trim().toUpperCase()}`;
      await runConnect(targetKey, () =>
        api.connectBleToP2p(address, cur.device_name, deps.getSelectedWifi()),
      );
    },

    connectBleLan: async (address: string) => {
      const cur = deps.getConfig();
      if (!cur) return;
      const targetKey = `ble:${address.trim().toUpperCase()}`;
      await runConnect(targetKey, () =>
        api.connectBleToLan(
          address,
          deps.getSelectedLanIp(),
          cur.device_name,
          deps.getSelectedWifi(),
        ),
      );
    },

    connectLan: async (ip: string, port: number, localIp?: string) => {
      const cur = deps.getConfig();
      if (!cur) return;
      const targetKey = `lan:${ip}:${port}`;
      await runConnect(targetKey, () =>
        api.connectLan(
          localIp || deps.getSelectedLanIp(),
          ip,
          port,
          cur.device_name,
          deps.getSelectedWifi(),
        ),
      );
    },

    connectSavedDevice: async (saved: SavedDeviceConfig) => {
      const cur = deps.getConfig();
      if (!cur) return;
      const targetKey = `saved:${saved.device_id}`;
      await runConnect(
        targetKey,
        () =>
          api.connectDevice({
            target_key: targetKey,
            local_ip: deps.getSelectedLanIp(),
            lan_ip: saved.lan_ip,
            lan_port: saved.lan_port,
            ble_address: saved.ble_address,
            device_name: cur.device_name,
            wifi_iface: deps.getSelectedWifi(),
          }),
        {
          onError: (err, cancelled) => {
            if (!cancelled) {
              notify('error', translate('app.toast.reconnectFailed', { error: String(err) }));
            } else {
              notify('info', translate('app.toast.connectCancelled'));
            }
          },
        },
      );
    },

    upgradeP2p: async (deviceId: string) => {
      await runConnect(
        `upgrade:${deviceId}`,
        () => api.upgradeToP2p(deviceId, deps.getSelectedWifi()),
        { refreshLive: false },
      );
    },

    disconnect: (deviceId: string) => {
      manualDisconnectIds.add(deviceId);
      deps.dismissReconnectPrompt(deviceId);
      void api.disconnect(deviceId).catch((err) => {
        manualDisconnectIds.delete(deviceId);
        notify('error', String(err));
      });
    },

    disconnectAll: () => {
      for (const id of Object.keys(deps.getSessions())) {
        manualDisconnectIds.add(id);
      }
      deps.clearReconnectPrompts();
      void api.disconnectAll().catch((err) => {
        manualDisconnectIds.clear();
        notify('error', String(err));
      });
    },
  };
}
