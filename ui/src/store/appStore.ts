import { create } from 'zustand';
import {
  api,
  type AccountSummary,
  type AppConfig,
  type AppVersionInfo,
  type BleDeviceDto,
  type ClipboardHistoryEntry,
  type DeviceEndpointDto,
  type DeviceSession,
  type InterfaceDto,
  type LastDeviceConfig,
  type PhoneAppUiDto,
  type RelayEventDto,
  type RelayStateDto,
  type SessionSummary,
} from '../lib/api';
import type { DiscoveredDevice } from '../lib/deviceDiscovery';
import { translate } from '../lib/i18n';
import type { NavTab } from '../components/Sidebar';
import { runAction, useLiveStore } from './liveStore';

export const DEFAULT_SESSION: SessionSummary = {
  connected: false,
  state: 'disconnected',
  link_kind: null,
  local_ip: null,
  peer_ip: null,
  peer_port: null,
  peer_name: '',
  clipboard_enabled: false,
  relay_enabled: false,
};

export const DEFAULT_RELAY: RelayStateDto = {
  enabled: false,
  app: null,
  content: null,
  channel_id: null,
  link_kind: null,
};

interface RememberDeviceMeta {
  name: string;
  ble_address: string | null;
  lan_ip: string | null;
  lan_port: number | null;
}

interface ConnectActionResult {
  session: SessionSummary;
  remember?: RememberDeviceMeta;
  refreshLive?: boolean;
}

let manualDisconnect = false;
let connectCancelled = false;

interface AppStore {
  config: AppConfig | null;
  backgroundBlurSupported: boolean | null;
  debugMode: boolean;
  showWizard: boolean;
  activeTab: NavTab;
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  session: SessionSummary;
  /** Every concurrently connected device; the selected one drives `session`. */
  devices: DeviceSession[];
  /** `true` while the user is pairing an additional device on top of a live one. */
  addDeviceOpen: boolean;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  selectedWifi: string;
  selectedLanIp: string;
  bleDevices: BleDeviceDto[];
  lanDevices: DeviceEndpointDto[];
  scanning: boolean;
  connecting: boolean;
  apps: PhoneAppUiDto[];
  appsLoading: boolean;
  relayState: RelayStateDto;
  clipboardHistory: ClipboardHistoryEntry[];
  receivedDir: string;
  qrModalOpen: boolean;
  reconnectPrompt: string | null;
  versionInfo: AppVersionInfo | null;
  mismatchDismissed: boolean;
  restartingDaemon: boolean;

  setConfig: (config: AppConfig | null) => void;
  setBackgroundBlurSupported: (backgroundBlurSupported: boolean | null) => void;
  setDebugMode: (debugMode: boolean) => void;
  setShowWizard: (showWizard: boolean) => void;
  setActiveTab: (activeTab: NavTab) => void;
  setInterfaces: (interfaces: InterfaceDto[]) => void;
  setWifiInterfaces: (wifiInterfaces: string[]) => void;
  setSelectedWifi: (selectedWifi: string) => void;
  setSelectedLanIp: (selectedLanIp: string) => void;
  setQrModalOpen: (qrModalOpen: boolean) => void;
  setReconnectPrompt: (reconnectPrompt: string | null) => void;
  setVersionInfo: (versionInfo: AppVersionInfo | null) => void;
  setMismatchDismissed: (mismatchDismissed: boolean) => void;

  applySessionUpdate: (next: SessionSummary) => void;
  applyDevicesUpdate: (devices: DeviceSession[]) => void;
  selectDevice: (sessionId: number) => Promise<void>;
  setAddDeviceOpen: (open: boolean) => void;
  pushClipboardEntry: (entry: ClipboardHistoryEntry) => void;
  applyRelayEvent: (ev: RelayEventDto) => void;

  refreshAccounts: () => Promise<{ list: AccountSummary[]; current: AccountSummary | null }>;
  refreshLiveState: () => Promise<void>;

  saveConfig: (next: AppConfig) => Promise<void>;
  selectWifi: (iface: string) => void;
  selectLanIp: (ip: string) => void;
  /** Reconnect every remembered phone (LAN first, BLE fallback), one at a time. */
  reconnectRemembered: () => Promise<void>;
  /** Reconnect a single remembered phone. */
  connectRemembered: (device: LastDeviceConfig) => Promise<void>;
  /** Drop one remembered phone from the reconnect list. */
  forgetRememberedDevice: (device: LastDeviceConfig) => void;
  /** Drop every remembered phone. */
  forgetRememberedDevices: () => void;
  openDesktop: () => Promise<void>;
  openApp: (pkg: string) => Promise<void>;
  refreshApps: () => Promise<void>;
  openRelay: () => Promise<void>;
  sendFiles: (paths: string[]) => Promise<void>;
  cancelTransfers: () => void;
  openReceivedDir: () => void;
  toggleClipboard: (enabled: boolean) => void;
  sendClipboardText: (text: string) => void;
  openCamera: (cameraId: number, width: number, height: number) => void;
  setAppWindowSize: (pkg: string, width: number | null, height: number | null) => Promise<void>;
  resetAppWindowSizes: () => Promise<void>;
  restartDaemon: () => Promise<void>;
  switchAccount: (id: string) => void;
  refreshCert: (id: string) => void;
  removeAccount: (id: string) => void;

  scan: () => Promise<void>;
  cancelConnect: () => Promise<void>;
  connectDevice: (dev: DiscoveredDevice) => Promise<void>;
  connectBleP2p: (address: string, name?: string) => Promise<void>;
  connectBleLan: (address: string, name?: string) => Promise<void>;
  connectLan: (ip: string, port: number, name?: string, localIp?: string) => Promise<void>;
  upgradeP2p: () => Promise<void>;
  disconnect: () => void;
}

const notify = (kind: 'info' | 'error', text: string) => useLiveStore.getState().notify(kind, text);

export const useAppStore = create<AppStore>((set, get) => {
  /** Record a successful connection; the Rust side dedupes and caps the list. */
  const rememberConnectedDevice = async (meta: RememberDeviceMeta) => {
    const activeAccount = get().activeAccount;
    if (!activeAccount) return;
    await runAction(
      () =>
        api.rememberDevice({
          name: meta.name,
          bleAddress: meta.ble_address,
          lanIp: meta.lan_ip,
          lanPort: meta.lan_port,
          accountId: activeAccount.id,
        }),
      (config) => set({ config }),
    );
  };

  const runConnectAction = async (
    action: () => Promise<ConnectActionResult>,
    options?: { onError?: (err: unknown, cancelled: boolean) => Promise<void> | void },
  ) => {
    connectCancelled = false;
    set({ connecting: true });
    try {
      const { session: nextSession, remember, refreshLive = true } = await action();
      set({ session: nextSession });
      if (refreshLive) await get().refreshLiveState();
      if (remember) await rememberConnectedDevice(remember);
    } catch (err) {
      if (options?.onError) {
        await options.onError(err, connectCancelled);
      } else if (!connectCancelled) {
        notify('error', String(err));
      }
    } finally {
      set({ connecting: false });
    }
  };

  const connectLanWithBleFallback = async (opts: {
    lanLocalIp: string;
    lanIp: string | null;
    lanPort: number | null;
    bleAddress: string | null;
    deviceName: string;
    fallbackLog: string;
    noAddrError: string;
  }): Promise<SessionSummary> => {
    const { selectedLanIp, selectedWifi } = get();
    let s: SessionSummary | null = null;
    let lanErr: unknown = null;
    if (opts.lanIp && opts.lanPort) {
      try {
        s = await api.connectLan(opts.lanLocalIp, opts.lanIp, opts.lanPort, opts.deviceName, selectedWifi);
      } catch (err) {
        lanErr = err;
        if (connectCancelled || !opts.bleAddress) throw err;
        useLiveStore.getState().pushLog('info', opts.fallbackLog);
      }
    }
    if (!s) {
      if (opts.bleAddress) {
        s = await api.connectBleSmart(opts.bleAddress, selectedLanIp, opts.deviceName, selectedWifi);
      } else if (lanErr) {
        throw lanErr;
      } else {
        throw new Error(opts.noAddrError);
      }
    }
    return s;
  };

  /** LAN first, BLE fallback, for one remembered phone. */
  const connectRememberedDevice = async (target: LastDeviceConfig, deviceName: string) =>
    connectLanWithBleFallback({
      lanLocalIp: '',
      lanIp: target.lan_ip,
      lanPort: target.lan_port,
      bleAddress: target.ble_address,
      deviceName,
      fallbackLog: translate('app.log.lanFallbackReconnect'),
      noAddrError: translate('app.err.lastDeviceNoAddr'),
    });

  return {
    config: null,
    backgroundBlurSupported: null,
    debugMode: false,
    showWizard: false,
    activeTab: 'dashboard',
    accounts: [],
    activeAccount: null,
    session: DEFAULT_SESSION,
    devices: [],
    addDeviceOpen: false,
    interfaces: [],
    wifiInterfaces: [],
    selectedWifi: '',
    selectedLanIp: '',
    bleDevices: [],
    lanDevices: [],
    scanning: false,
    connecting: false,
    apps: [],
    appsLoading: false,
    relayState: DEFAULT_RELAY,
    clipboardHistory: [],
    receivedDir: '',
    qrModalOpen: false,
    reconnectPrompt: null,
    versionInfo: null,
    mismatchDismissed: false,
    restartingDaemon: false,

    setConfig: (config) => set({ config }),
    setBackgroundBlurSupported: (backgroundBlurSupported) => set({ backgroundBlurSupported }),
    setDebugMode: (debugMode) => set({ debugMode }),
    setShowWizard: (showWizard) => set({ showWizard }),
    setActiveTab: (activeTab) => set({ activeTab }),
    setInterfaces: (interfaces) => set({ interfaces }),
    setWifiInterfaces: (wifiInterfaces) => set({ wifiInterfaces }),
    setSelectedWifi: (selectedWifi) => set({ selectedWifi }),
    setSelectedLanIp: (selectedLanIp) => set({ selectedLanIp }),
    setQrModalOpen: (qrModalOpen) => set({ qrModalOpen }),
    setReconnectPrompt: (reconnectPrompt) => set({ reconnectPrompt }),
    setVersionInfo: (versionInfo) => set({ versionInfo }),
    setMismatchDismissed: (mismatchDismissed) => set({ mismatchDismissed }),

    applySessionUpdate: (s) => {
      const dropped = get().session.connected && !s.connected;
      if (s.connected) {
        set({ session: s, reconnectPrompt: null, addDeviceOpen: false });
        return;
      }
      const droppedName = get().session.peer_name;
      const remembered = get().config?.last_devices ?? [];
      set({
        session: s,
        apps: [],
        relayState: DEFAULT_RELAY,
        ...(dropped && !manualDisconnect && remembered.length > 0
          ? {
              reconnectPrompt:
                droppedName || remembered[0].name || translate('common.phone'),
            }
          : {}),
      });
      manualDisconnect = false;
    },

    setAddDeviceOpen: (open) => set({ addDeviceOpen: open }),

    applyDevicesUpdate: (devices) => {
      const selected = devices.find((d) => d.selected);
      set({
        devices,
        // Keep per-device feature state (apps, relay) in sync with whichever
        // device is now selected.
        ...(selected ? { session: selected.session } : {}),
      });
    },

    selectDevice: async (sessionId) => {
      const previous = get().session;
      try {
        const session = await api.selectSession(sessionId);
        set({ session });
        set({
          devices: get().devices.map((d) => ({ ...d, selected: d.id === sessionId })),
        });
        // App list and relay state belong to the previously selected phone.
        set({ apps: [], relayState: DEFAULT_RELAY });
        void get().refreshApps();
      } catch (error) {
        set({ session: previous });
        useLiveStore.getState().notify('error', String(error));
      }
    },

    pushClipboardEntry: (entry) =>
      set((s) => ({ clipboardHistory: [entry, ...s.clipboardHistory].slice(0, 30) })),

    applyRelayEvent: (ev) => {
      switch (ev.kind) {
        case 'app_changed':
          set((s) => ({ relayState: { ...s.relayState, enabled: true, app: ev.app } }));
          break;
        case 'content':
          set((s) => ({ relayState: { ...s.relayState, enabled: true, content: ev.content } }));
          break;
        case 'closed':
          set({ relayState: DEFAULT_RELAY });
          break;
        case 'mirror_requested':
          if (get().config?.auto_open_phone_mirror) {
            void runAction(() => api.openDesktopViewer());
          }
          break;
        case 'attach_requested':
          if (get().config?.auto_open_phone_mirror) {
            void runAction(() => api.attachScreenViewer());
          }
          break;
        case 'error':
          notify('error', ev.error);
          break;
      }
    },

    refreshAccounts: async () => {
      const [list, current] = await Promise.all([api.listAccounts(), api.accountInfo()]);
      set({ accounts: list, activeAccount: current });
      return { list, current };
    },

    refreshLiveState: async () => {
      const [session, devices, receivedDir, relayState, clipboardHistory] = await Promise.all([
        api.sessionInfo(),
        api.sessionsList(),
        api.getReceivedDir(),
        api.getRelayState(),
        api.getClipboardHistory(),
      ]);
      set({ session, devices, receivedDir, relayState, clipboardHistory });
    },

    saveConfig: async (next) => {
      const prevDir = get().config?.received_dir ?? '';
      await runAction(
        () => api.saveConfig(next),
        async (saved) => {
          set({ config: saved });
          if (saved.received_dir !== prevDir) {
            try {
              set({ receivedDir: await api.getReceivedDir() });
            } catch {
              if (saved.received_dir) set({ receivedDir: saved.received_dir });
            }
          }
        },
      );
    },

    selectWifi: (iface) => {
      set({ selectedWifi: iface });
      const cur = get().config;
      if (cur) void get().saveConfig({ ...cur, preferred_wifi_iface: iface });
    },

    selectLanIp: (ip) => {
      set({ selectedLanIp: ip });
      const cur = get().config;
      if (cur) void get().saveConfig({ ...cur, preferred_lan_ip: ip });
    },

    forgetRememberedDevice: (device) => {
      void runAction(
        () =>
          api.forgetDevice({ bleAddress: device.ble_address, lanIp: device.lan_ip }),
        (config) => set({ config }),
      );
    },

    forgetRememberedDevices: () => {
      void runAction(() => api.forgetDevices(), (config) => set({ config }));
    },

    openDesktop: async () => {
      await runAction(() => api.openDesktopViewer());
    },

    openApp: async (pkg) => {
      await runAction(() => api.openAppViewer(pkg));
    },

    refreshApps: async () => {
      if (!get().session.connected) return;
      set({ appsLoading: true });
      await runAction(
        () => api.listApps(),
        (apps) => set({ apps }),
      );
      set({ appsLoading: false });
    },

    openRelay: async () => {
      await runAction(
        () => api.openRelay(),
        async (res) => {
          if (res.kind === 'app') {
            await get().openApp(res.package);
          } else if (res.kind === 'external') {
            notify('info', translate('app.toast.openedTarget', { target: res.target }));
          } else if (res.kind === 'file') {
            notify('info', translate('app.toast.openedFile', { path: res.path }));
          }
        },
      );
    },

    sendFiles: async (paths) => {
      await runAction(
        () => api.sendFiles(paths),
        (tid) => useLiveStore.getState().addActiveTransferId(tid),
      );
    },

    cancelTransfers: () => {
      for (const tid of useLiveStore.getState().activeTransferIds) {
        void api.cancelTransfer(tid);
      }
    },

    openReceivedDir: () => {
      const dir = get().receivedDir;
      if (dir) void api.openDir(dir);
    },

    toggleClipboard: (enabled) => {
      void runAction(() => api.setClipboardEnabled(enabled));
    },

    sendClipboardText: (text) => {
      void runAction(
        () => api.sendClipboardText(text),
        () => notify('info', translate('app.toast.sentToPhone')),
      );
    },

    openCamera: (cameraId, width, height) => {
      const cur = get().config;
      if (!cur) return;
      void runAction(() =>
        api.openCameraViewer(cameraId, width, height, cur.v4l2_enabled, cur.v4l2_device),
      );
    },

    setAppWindowSize: async (pkg, width, height) => {
      await runAction(
        () => api.setAppWindowSize(pkg, width, height),
        (config) => set({ config }),
      );
    },

    resetAppWindowSizes: async () => {
      await runAction(
        () => api.resetAppWindowSizes(),
        (config) => {
          set({ config });
          notify('info', translate('app.toast.appSizesReset'));
        },
      );
    },

    restartDaemon: async () => {
      if (get().restartingDaemon) return;
      set({ restartingDaemon: true });
      await runAction(
        () => api.restartUserDaemon(),
        async (versionInfo) => {
          set({ versionInfo, mismatchDismissed: false });
          if (!versionInfo.version_mismatch) {
            notify('info', translate('app.daemonRestarted'));
            await get().refreshLiveState().catch(() => {});
          }
        },
      );
      set({ restartingDaemon: false });
    },

    switchAccount: (id) => {
      void runAction(
        () => api.loadAccount(id),
        () => get().refreshAccounts().then(() => undefined),
      );
    },

    refreshCert: (id) => {
      void runAction(
        () => api.registerAccount(id),
        async () => {
          notify('info', translate('app.toast.certRefreshed'));
          await get().refreshAccounts();
        },
      );
    },

    removeAccount: (id) => {
      void runAction(
        () => api.removeAccount(id),
        async () => {
          notify('info', translate('app.toast.accountRemoved'));
          await get().refreshAccounts();
        },
      );
    },

    scan: async () => {
      set({ scanning: true });
      await runAction(async () => {
        const { interfaces, selectedLanIp } = get();
        const freshIfaces = await api.listInterfaces().catch(() => interfaces);
        const effectiveLanIp =
          selectedLanIp && freshIfaces.some((iface) => iface.address === selectedLanIp)
            ? selectedLanIp
            : freshIfaces[0]?.address ?? '';
        set({ interfaces: freshIfaces, selectedLanIp: effectiveLanIp });
        const [lanDevices, bleDevices] = await Promise.all([
          api.discoverLan(effectiveLanIp, 4).catch(() => [] as DeviceEndpointDto[]),
          api.scanBle(6).catch(() => [] as BleDeviceDto[]),
        ]);
        set({ lanDevices, bleDevices });
      });
      set({ scanning: false });
    },

    cancelConnect: async () => {
      connectCancelled = true;
      await runAction(() => api.cancelConnect());
    },

    connectDevice: async (dev) => {
      const cur = get().config;
      if (!cur) return;
      await runConnectAction(async () => {
        const s = await connectLanWithBleFallback({
          lanLocalIp: dev.lan?.local_ip || get().selectedLanIp,
          lanIp: dev.lan?.ip ?? null,
          lanPort: dev.lan?.port ?? null,
          bleAddress: dev.ble?.address ?? null,
          deviceName: cur.device_name,
          fallbackLog: translate('app.log.lanFallbackConnect'),
          noAddrError: translate('app.err.deviceNoAddr'),
        });
        const isLan = s.link_kind === 'Lan';
        return {
          session: s,
          remember: {
            name:
              dev.name ||
              s.peer_name ||
              dev.ble?.address ||
              dev.lan?.ip ||
              translate('common.connectedPhone'),
            ble_address: dev.ble?.address ?? null,
            lan_ip: isLan ? (s.peer_ip ?? dev.lan?.ip ?? null) : null,
            lan_port: isLan ? (s.peer_port ?? dev.lan?.port ?? null) : null,
          },
        };
      });
    },

    connectBleP2p: async (address, name) => {
      const cur = get().config;
      if (!cur) return;
      await runConnectAction(async () => {
        const s = await api.connectBleToP2p(address, cur.device_name, get().selectedWifi);
        return {
          session: s,
          remember: { name: name || s.peer_name || address, ble_address: address, lan_ip: null, lan_port: null },
        };
      });
    },

    connectBleLan: async (address, name) => {
      const cur = get().config;
      if (!cur) return;
      await runConnectAction(async () => {
        const { selectedLanIp, selectedWifi } = get();
        const s = await api.connectBleToLan(address, selectedLanIp, cur.device_name, selectedWifi);
        return {
          session: s,
          remember: { name: name || s.peer_name || address, ble_address: address, lan_ip: s.peer_ip, lan_port: s.peer_port },
        };
      });
    },

    connectLan: async (ip, port, name, localIp) => {
      const cur = get().config;
      if (!cur) return;
      await runConnectAction(async () => {
        const { selectedLanIp, selectedWifi } = get();
        const s = await api.connectLan(localIp || selectedLanIp, ip, port, cur.device_name, selectedWifi);
        const latest = get().config;
        const prevBle =
          (latest?.last_devices ?? []).find((known) => known.lan_ip === ip)?.ble_address ?? null;
        return {
          session: s,
          remember: { name: name || s.peer_name || ip, ble_address: prevBle, lan_ip: ip, lan_port: s.peer_port ?? port },
        };
      });
    },

    connectRemembered: async (device) => {
      const cur = get().config;
      if (!cur) return;
      await runConnectAction(async () => {
        const s = await connectRememberedDevice(device, cur.device_name);
        const isLan = s.link_kind === 'Lan';
        return {
          session: s,
          remember: {
            name: device.name || s.peer_name || translate('common.phone'),
            ble_address: device.ble_address,
            lan_ip: isLan ? (s.peer_ip ?? device.lan_ip) : null,
            lan_port: isLan ? (s.peer_port ?? device.lan_port) : null,
          },
        };
      });
    },

    reconnectRemembered: async () => {
      const cur = get().config;
      const targets = cur?.last_devices ?? [];
      if (!cur || targets.length === 0) return;
      connectCancelled = false;
      set({ connecting: true, reconnectPrompt: null });
      const failed: string[] = [];
      let connected = 0;
      try {
        for (const target of targets) {
          try {
            const s = await connectRememberedDevice(target, cur.device_name);
            connected += 1;
            await rememberConnectedDevice({
              name: target.name || s.peer_name || translate('common.phone'),
              ble_address: target.ble_address,
              lan_ip: s.link_kind === 'Lan' ? (s.peer_ip ?? target.lan_ip) : null,
              lan_port: s.link_kind === 'Lan' ? (s.peer_port ?? target.lan_port) : null,
            });
          } catch (err) {
            if (connectCancelled) break;
            failed.push(
              target.name || target.ble_address || target.lan_ip || translate('common.phone'),
            );
            useLiveStore.getState().pushLog('info', `reconnect ${target.name}: ${String(err)}`);
          }
        }
      } finally {
        if (connected > 0) await get().refreshLiveState();
        set({ connecting: false });
      }
      if (connectCancelled) {
        notify('info', translate('app.toast.connectCancelled'));
      } else if (failed.length > 0) {
        notify(
          'error',
          translate('app.toast.reconnectPartialFailed', { devices: failed.join(', ') }),
        );
      }
    },

    upgradeP2p: async () => {
      await runConnectAction(async () => ({
        session: await api.upgradeToP2p(get().selectedWifi),
        refreshLive: false,
      }));
    },

    disconnect: () => {
      manualDisconnect = true;
      set({ reconnectPrompt: null });
      void api.disconnect().catch((err) => {
        manualDisconnect = false;
        notify('error', String(err));
      });
    },
  };
});
