import { create } from 'zustand';
import {
  api,
  type AccountSummary,
  type ActiveCallDto,
  type AppConfig,
  type AppVersionInfo,
  type BleDeviceDto,
  type CallStateSignalDto,
  type ClipboardHistoryEntry,
  type DeviceEndpointDto,
  type InterfaceDto,
  type PhoneAppUiDto,
  type RelaySignalDto,
  type RelayStateDto,
  type SavedDeviceConfig,
  type SessionSummary,
} from '../lib/api';
import type { DiscoveredDevice } from '../lib/deviceDiscovery';
import { translate } from '../lib/i18n';
import { runAction, useLiveStore } from './liveStore';
import {
  createConnectActions,
  manualDisconnectIds,
  mergeKnownDevices,
} from './connectActions';

export type NavTab =
  | 'dashboard'
  | 'apps'
  | 'files'
  | 'clipboard'
  | 'camera'
  | 'settings'
  | 'logs'
  | 'about';

export function resolveLanInterface(
  ifaces: InterfaceDto[],
  preferredIface?: string,
  preferredIp?: string,
): InterfaceDto | undefined {
  return (
    (preferredIface ? ifaces.find((i) => i.name === preferredIface) : undefined) ??
    (preferredIp ? ifaces.find((i) => i.address === preferredIp) : undefined) ??
    ifaces[0]
  );
}

export function resolveWifiInterface(wifis: string[], preferredWifi?: string): string {
  return preferredWifi && wifis.includes(preferredWifi) ? preferredWifi : wifis[0] ?? '';
}

export function emptyRelayState(deviceId = ''): RelayStateDto {
  return {
    device_id: deviceId,
    enabled: false,
    app: null,
    content: null,
    channel_id: null,
    link_kind: null,
  };
}

interface AppStore {
  config: AppConfig | null;
  backgroundBlurSupported: boolean | null;
  debugMode: boolean;
  showWizard: boolean;
  activeTab: NavTab;
  dashboardMode: 'device' | 'connect';
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  sessions: Record<string, SessionSummary>;
  selectedDeviceId: string | null;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  bleDevices: BleDeviceDto[];
  lanDevices: DeviceEndpointDto[];
  scanning: boolean;
  connectingTargets: Record<string, boolean>;
  appsByDevice: Record<string, PhoneAppUiDto[]>;
  appsLoadingByDevice: Record<string, boolean>;
  appsAttemptedByDevice: Record<string, boolean>;
  relayByDevice: Record<string, RelayStateDto>;
  callsByDevice: Record<string, ActiveCallDto>;
  clipboardHistory: ClipboardHistoryEntry[];
  receivedDir: string;
  qrModalOpen: boolean;
  reconnectPrompts: Record<string, SavedDeviceConfig>;
  versionInfo: AppVersionInfo | null;
  mismatchDismissed: boolean;
  restartingDaemon: boolean;

  setConfig: (config: AppConfig | null) => void;
  setBackgroundBlurSupported: (backgroundBlurSupported: boolean | null) => void;
  setDebugMode: (debugMode: boolean) => void;
  setShowWizard: (showWizard: boolean) => void;
  setActiveTab: (activeTab: NavTab) => void;
  setDashboardMode: (mode: 'device' | 'connect') => void;
  selectDevice: (deviceId: string | null) => void;
  setInterfaces: (interfaces: InterfaceDto[]) => void;
  setWifiInterfaces: (wifiInterfaces: string[]) => void;
  setQrModalOpen: (qrModalOpen: boolean) => void;
  dismissReconnectPrompt: (deviceId: string) => void;
  setVersionInfo: (versionInfo: AppVersionInfo | null) => void;
  setMismatchDismissed: (mismatchDismissed: boolean) => void;

  applySessionsUpdate: (list: SessionSummary[]) => void;
  applyCallSignal: (signal: CallStateSignalDto) => void;
  toggleCalling: (deviceId: string, enabled: boolean) => void;
  dialNumber: (deviceId: string, number: string) => Promise<void>;
  answerCall: (deviceId: string) => void;
  rejectCall: (deviceId: string) => void;
  hangupCall: (deviceId: string) => void;
  holdCall: (deviceId: string, hold: boolean) => void;
  silenceCall: (deviceId: string) => void;
  toggleCallMicMute: (deviceId: string) => void;
  transferCallToPhone: (deviceId: string) => void;
  pushClipboardEntry: (entry: ClipboardHistoryEntry) => void;
  applyRelaySignal: (signal: RelaySignalDto) => void;

  refreshAccounts: () => Promise<{ list: AccountSummary[]; current: AccountSummary | null }>;
  refreshLiveState: () => Promise<void>;

  patchConfig: (updater: (cur: AppConfig) => AppConfig) => Promise<void>;
  selectWifi: (iface: string) => void;
  selectLanIp: (ip: string) => void;
  toggleSavedDeviceAutoConnect: (deviceId: string) => void;
  forgetSavedDevice: (deviceId: string) => void;
  openDesktop: (deviceId: string) => Promise<void>;
  openApp: (deviceId: string, pkg: string) => Promise<void>;
  refreshApps: (deviceId: string) => Promise<void>;
  toggleRelay: (deviceId: string, enabled: boolean) => void;
  openRelay: (deviceId: string) => Promise<void>;
  sendFiles: (deviceId: string, paths: string[]) => Promise<void>;
  cancelTransfer: (transferId: string) => void;
  openReceivedDir: () => void;
  toggleClipboard: (deviceId: string, enabled: boolean) => void;
  sendClipboardText: (deviceId: string, text: string) => void;
  openCamera: (
    deviceId: string,
    cameraId: number,
    width: number,
    height: number,
    virtualCameraName?: string,
  ) => void;
  setAppWindowSize: (key: string, width: number | null, height: number | null) => Promise<void>;
  resetAppWindowSizes: () => Promise<void>;
  resetViewerPositions: () => Promise<void>;
  restartDaemon: () => Promise<void>;
  switchAccount: (id: string) => void;
  refreshCert: (id: string) => void;
  removeAccount: (id: string) => void;

  scan: () => Promise<void>;
  cancelConnect: (targetKey?: string) => Promise<void>;
  connectDevice: (dev: DiscoveredDevice) => Promise<void>;
  connectBleP2p: (address: string) => Promise<void>;
  connectBleLan: (address: string) => Promise<void>;
  connectLan: (ip: string, port: number, localIp?: string) => Promise<void>;
  connectSavedDevice: (saved: SavedDeviceConfig) => Promise<void>;
  upgradeP2p: (deviceId: string) => Promise<void>;
  disconnect: (deviceId: string) => void;
}

const notify = (kind: 'info' | 'error', text: string) => useLiveStore.getState().notify(kind, text);

// Serialize all config saves so concurrent connects, bootstrap migration, and settings edits
// always patch the latest persisted AppConfig without clobbering each other.
let configSaveQueue: Promise<void> = Promise.resolve();

export const useAppStore = create<AppStore>((set, get) => {
  const enqueueConfigTask = (work: () => Promise<unknown>): Promise<void> => {
    const task = configSaveQueue.then(async () => {
      await work();
    });
    configSaveQueue = task.catch(() => {});
    return task;
  };

  const persistConfig = (buildNext: (cur: AppConfig | null) => AppConfig | null): Promise<void> =>
    enqueueConfigTask(async () => {
      const cur = get().config;
      const next = buildNext(cur);
      if (!next) return;
      const prevDir = cur?.received_dir ?? '';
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
    });

  const getEffectiveLanIp = () => {
    const { interfaces, config } = get();
    return (
      resolveLanInterface(interfaces, config?.preferred_lan_iface, config?.preferred_lan_ip)
        ?.address ?? ''
    );
  };

  const getEffectiveWifi = () => {
    const { wifiInterfaces, config } = get();
    return resolveWifiInterface(wifiInterfaces, config?.preferred_wifi_iface);
  };

  const syncKnownDevices = (sessions: SessionSummary[]) => {
    const { config, activeAccount } = get();
    if (!config || !activeAccount || sessions.length === 0) return;
    if (!mergeKnownDevices(config.known_devices ?? [], sessions, activeAccount)) return;
    void persistConfig((cur) => {
      if (!cur) return null;
      const updated = mergeKnownDevices(cur.known_devices ?? [], sessions, get().activeAccount);
      return updated ? { ...cur, known_devices: updated } : null;
    });
  };

  const connectActions = createConnectActions({
    getConfig: () => get().config,
    getSelectedLanIp: getEffectiveLanIp,
    getSelectedWifi: getEffectiveWifi,
    getConnectingTargets: () => get().connectingTargets,
    setConnecting: (targetKey, active) =>
      set((s) => {
        const next = { ...s.connectingTargets };
        if (active) next[targetKey] = true;
        else delete next[targetKey];
        return { connectingTargets: next };
      }),
    onConnected: async (nextSession, refreshLive) => {
      set((s) => {
        const nextPrompts = { ...s.reconnectPrompts };
        delete nextPrompts[nextSession.device_id];
        return {
          sessions: { ...s.sessions, [nextSession.device_id]: nextSession },
          selectedDeviceId: nextSession.device_id,
          dashboardMode: 'device',
          reconnectPrompts: nextPrompts,
        };
      });
      if (refreshLive) await get().refreshLiveState();
      syncKnownDevices([nextSession]);
    },
    dismissReconnectPrompt: (deviceId) => get().dismissReconnectPrompt(deviceId),
  });

  return {
    config: null,
    backgroundBlurSupported: null,
    debugMode: false,
    showWizard: false,
    activeTab: 'dashboard',
    dashboardMode: 'connect',
    accounts: [],
    activeAccount: null,
    sessions: {},
    selectedDeviceId: null,
    interfaces: [],
    wifiInterfaces: [],
    bleDevices: [],
    lanDevices: [],
    scanning: false,
    connectingTargets: {},
    appsByDevice: {},
    appsLoadingByDevice: {},
    appsAttemptedByDevice: {},
    relayByDevice: {},
    callsByDevice: {},
    clipboardHistory: [],
    receivedDir: '',
    qrModalOpen: false,
    reconnectPrompts: {},
    versionInfo: null,
    mismatchDismissed: false,
    restartingDaemon: false,

    setConfig: (config) => set({ config }),
    setBackgroundBlurSupported: (backgroundBlurSupported) => set({ backgroundBlurSupported }),
    setDebugMode: (debugMode) => set({ debugMode }),
    setShowWizard: (showWizard) => set({ showWizard }),
    setActiveTab: (activeTab) => set({ activeTab }),
    setDashboardMode: (dashboardMode) => set({ dashboardMode }),
    selectDevice: (deviceId) =>
      set((s) => ({
        selectedDeviceId: deviceId,
        dashboardMode: deviceId && s.sessions[deviceId] ? 'device' : s.dashboardMode,
      })),
    setInterfaces: (interfaces) => set({ interfaces }),
    setWifiInterfaces: (wifiInterfaces) => set({ wifiInterfaces }),
    setQrModalOpen: (qrModalOpen) => set({ qrModalOpen }),
    dismissReconnectPrompt: (deviceId) =>
      set((s) => {
        const next = { ...s.reconnectPrompts };
        delete next[deviceId];
        return { reconnectPrompts: next };
      }),
    setVersionInfo: (versionInfo) => set({ versionInfo }),
    setMismatchDismissed: (mismatchDismissed) => set({ mismatchDismissed }),

    applySessionsUpdate: (list) => {
      const prev = get();
      const nextSessions: Record<string, SessionSummary> = {};
      for (const s of list) {
        nextSessions[s.device_id] = s;
      }

      const nextApps = { ...prev.appsByDevice };
      const nextAppsLoading = { ...prev.appsLoadingByDevice };
      const nextAppsAttempted = { ...prev.appsAttemptedByDevice };
      const nextRelay = { ...prev.relayByDevice };
      const nextCalls = { ...prev.callsByDevice };
      const nextPrompts = { ...prev.reconnectPrompts };
      const known = prev.config?.known_devices ?? [];

      for (const s of list) {
        delete nextPrompts[s.device_id];
        if (!s.relay_enabled) {
          nextRelay[s.device_id] = emptyRelayState(s.device_id);
        }
      }

      for (const oldId of Object.keys(prev.sessions)) {
        if (!nextSessions[oldId]) {
          delete nextApps[oldId];
          delete nextAppsLoading[oldId];
          delete nextAppsAttempted[oldId];
          delete nextRelay[oldId];
          delete nextCalls[oldId];
          const wasManual = manualDisconnectIds.delete(oldId);
          if (!wasManual) {
            const saved = known.find((d) => d.device_id === oldId);
            if (saved) nextPrompts[oldId] = saved;
          }
        }
      }

      const nextIds = Object.keys(nextSessions);
      const nextSelected =
        prev.selectedDeviceId && nextSessions[prev.selectedDeviceId]
          ? prev.selectedDeviceId
          : nextIds[0] ?? null;
      const nextMode =
        nextIds.length === 0
          ? 'connect'
          : prev.selectedDeviceId === null
            ? 'device'
            : prev.dashboardMode;

      set({
        sessions: nextSessions,
        selectedDeviceId: nextSelected,
        dashboardMode: nextMode,
        appsByDevice: nextApps,
        appsLoadingByDevice: nextAppsLoading,
        appsAttemptedByDevice: nextAppsAttempted,
        relayByDevice: nextRelay,
        callsByDevice: nextCalls,
        reconnectPrompts: nextPrompts,
      });

      syncKnownDevices(list);

      for (const s of list) {
        if (s.relay_enabled && !nextRelay[s.device_id]?.enabled) {
          void api
            .getRelayState(s.device_id)
            .then((rs) => {
              set((cur) => {
                if (!cur.sessions[s.device_id]) return cur;
                return {
                  relayByDevice: { ...cur.relayByDevice, [s.device_id]: rs },
                };
              });
            })
            .catch(() => {});
        }
      }
    },

    applyCallSignal: (signal) => {
      set((s) => {
        const next = { ...s.callsByDevice };
        if (signal.call) next[signal.device_id] = signal.call;
        else delete next[signal.device_id];
        return { callsByDevice: next };
      });
    },

    toggleCalling: (deviceId, enabled) => {
      void runAction(() => api.setCallingEnabled(deviceId, enabled));
    },

    dialNumber: async (deviceId, number) => {
      await runAction(() => api.dialNumber(deviceId, number));
    },

    answerCall: (deviceId) => {
      void runAction(() => api.answerCall(deviceId));
    },

    rejectCall: (deviceId) => {
      void runAction(() => api.rejectCall(deviceId));
    },

    hangupCall: (deviceId) => {
      void runAction(() => api.hangupCall(deviceId));
    },

    holdCall: (deviceId, hold) => {
      void runAction(() => api.holdCall(deviceId, hold));
    },

    silenceCall: (deviceId) => {
      void runAction(() => api.silenceCall(deviceId));
    },

    toggleCallMicMute: (deviceId) => {
      const muted = !(get().callsByDevice[deviceId]?.mic_muted ?? false);
      void runAction(() => api.setCallMicMuted(deviceId, muted));
    },

    transferCallToPhone: (deviceId) => {
      void runAction(() => api.transferCallToPhone(deviceId));
    },

    pushClipboardEntry: (entry) =>
      set((s) => ({ clipboardHistory: [entry, ...s.clipboardHistory].slice(0, 30) })),

    applyRelaySignal: (signal) => {
      const { device_id, event: ev } = signal;
      switch (ev.kind) {
        case 'app_changed':
          set((s) => ({
            relayByDevice: {
              ...s.relayByDevice,
              [device_id]: {
                ...(s.relayByDevice[device_id] ?? emptyRelayState(device_id)),
                enabled: true,
                app: ev.app,
              },
            },
          }));
          break;
        case 'content':
          set((s) => ({
            relayByDevice: {
              ...s.relayByDevice,
              [device_id]: {
                ...(s.relayByDevice[device_id] ?? emptyRelayState(device_id)),
                enabled: true,
                content: ev.content,
              },
            },
          }));
          break;
        case 'closed':
          set((s) => ({
            relayByDevice: {
              ...s.relayByDevice,
              [device_id]: emptyRelayState(device_id),
            },
          }));
          break;
        case 'mirror_requested':
          if (get().config?.auto_open_phone_mirror) {
            void runAction(() => api.openDesktopViewer(device_id));
          }
          break;
        case 'attach_requested':
          if (get().config?.auto_open_phone_mirror) {
            void runAction(() => api.attachScreenViewer(device_id));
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
      const [sessionList, receivedDir, clipboardHistory, activeCalls] = await Promise.all([
        api.listSessions(),
        api.getReceivedDir(),
        api.getClipboardHistory(),
        api.getActiveCalls().catch(() => [] as ActiveCallDto[]),
      ]);
      const relayEntries = await Promise.all(
        sessionList.map(async (s) => {
          const rs = await api
            .getRelayState(s.device_id)
            .catch(() => emptyRelayState(s.device_id));
          return [s.device_id, rs] as const;
        }),
      );
      const relayByDevice: Record<string, RelayStateDto> = {};
      for (const [id, rs] of relayEntries) relayByDevice[id] = rs;
      const callsByDevice: Record<string, ActiveCallDto> = {};
      for (const c of activeCalls) callsByDevice[c.device_id] = c;
      const sessionsMap: Record<string, SessionSummary> = {};
      for (const s of sessionList) sessionsMap[s.device_id] = s;
      const prevSelected = get().selectedDeviceId;
      const selectedDeviceId =
        prevSelected && sessionsMap[prevSelected]
          ? prevSelected
          : sessionList[0]?.device_id ?? null;
      set({
        sessions: sessionsMap,
        selectedDeviceId,
        dashboardMode: selectedDeviceId ? 'device' : 'connect',
        receivedDir,
        relayByDevice,
        clipboardHistory,
        callsByDevice,
      });
      syncKnownDevices(sessionList);
    },

    patchConfig: (updater) => persistConfig((cur) => (cur ? updater(cur) : null)),

    selectWifi: (iface) => {
      void get().patchConfig((cur) => ({ ...cur, preferred_wifi_iface: iface }));
    },

    selectLanIp: (ip) => {
      const iface = get().interfaces.find((i) => i.address === ip);
      void get().patchConfig((cur) => ({
        ...cur,
        preferred_lan_iface: iface?.name ?? cur.preferred_lan_iface,
        preferred_lan_ip: ip,
      }));
    },

    toggleSavedDeviceAutoConnect: (deviceId) => {
      void get().patchConfig((cur) => ({
        ...cur,
        known_devices: (cur.known_devices ?? []).map((d) =>
          d.device_id === deviceId ? { ...d, auto_connect: !d.auto_connect } : d,
        ),
      }));
    },

    forgetSavedDevice: (deviceId) => {
      void get().patchConfig((cur) => ({
        ...cur,
        known_devices: (cur.known_devices ?? []).filter((d) => d.device_id !== deviceId),
      }));
      get().dismissReconnectPrompt(deviceId);
    },

    openDesktop: async (deviceId) => {
      await runAction(() => api.openDesktopViewer(deviceId));
    },

    openApp: async (deviceId, pkg) => {
      await runAction(() => api.openAppViewer(deviceId, pkg));
    },

    refreshApps: async (deviceId) => {
      if (!get().sessions[deviceId]) return;
      set((s) => ({
        appsLoadingByDevice: { ...s.appsLoadingByDevice, [deviceId]: true },
        appsAttemptedByDevice: { ...s.appsAttemptedByDevice, [deviceId]: true },
      }));
      await runAction(
        () => api.listApps(deviceId),
        (apps) =>
          set((s) => {
            if (!s.sessions[deviceId]) return s;
            return {
              appsByDevice: { ...s.appsByDevice, [deviceId]: apps },
            };
          }),
      );
      set((s) => {
        if (!s.sessions[deviceId]) return s;
        return {
          appsLoadingByDevice: { ...s.appsLoadingByDevice, [deviceId]: false },
        };
      });
    },

    toggleRelay: (deviceId, enabled) => {
      void runAction(() => api.setRelayEnabled(deviceId, enabled));
    },

    openRelay: async (deviceId) => {
      await runAction(
        () => api.openRelay(deviceId),
        async (res) => {
          if (res.kind === 'app') {
            await get().openApp(deviceId, res.package);
          } else if (res.kind === 'external') {
            notify('info', translate('app.toast.openedTarget', { target: res.target }));
          } else if (res.kind === 'file') {
            notify('info', translate('app.toast.openedFile', { path: res.path }));
          }
        },
      );
    },

    sendFiles: async (deviceId, paths) => {
      const devName = get().sessions[deviceId]?.display_name || deviceId;
      await runAction(
        () => api.sendFiles(deviceId, paths),
        (tid) => useLiveStore.getState().registerOutgoingTransfer(tid, deviceId, devName),
      );
    },

    cancelTransfer: (transferId) => {
      void runAction(() => api.cancelTransfer(transferId));
    },

    openReceivedDir: () => {
      const dir = get().receivedDir;
      if (dir) void runAction(() => api.openDir(dir));
    },

    toggleClipboard: (deviceId, enabled) => {
      void runAction(() => api.setClipboardEnabled(deviceId, enabled));
    },

    sendClipboardText: (deviceId, text) => {
      void runAction(
        () => api.sendClipboardText(deviceId, text),
        () => notify('info', translate('app.toast.sentToPhone')),
      );
    },

    openCamera: (deviceId, cameraId, width, height, virtualCameraName) => {
      const cur = get().config;
      if (!cur) return;
      const name = virtualCameraName?.trim() || cur.virtual_camera_name;
      void runAction(() =>
        api.openCameraViewer(
          deviceId,
          cameraId,
          width,
          height,
          cur.virtual_camera_enabled,
          name,
        ),
      );
    },

    setAppWindowSize: (key, width, height) =>
      enqueueConfigTask(() =>
        runAction(
          () => api.setAppWindowSize(key, width, height),
          (config) => set({ config }),
        ),
      ),

    resetAppWindowSizes: () =>
      enqueueConfigTask(() =>
        runAction(
          () => api.resetAppWindowSizes(),
          (config) => {
            set({ config });
            notify('info', translate('app.toast.appSizesReset'));
          },
        ),
      ),

    resetViewerPositions: () =>
      enqueueConfigTask(() =>
        runAction(
          () => api.resetViewerPositions(),
          (config) => {
            set({ config });
            notify('info', translate('app.toast.viewerPositionsReset'));
          },
        ),
      ),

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
      const prevIds = Object.keys(get().sessions);
      for (const devId of prevIds) {
        manualDisconnectIds.add(devId);
      }
      set({ reconnectPrompts: {} });
      void runAction(
        () => api.loadAccount(id),
        async () => {
          await get().refreshAccounts();
          await get().refreshLiveState().catch(() => {});
        },
      ).catch(() => {
        for (const devId of prevIds) {
          manualDisconnectIds.delete(devId);
        }
      });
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
        const { interfaces, config } = get();
        const freshIfaces = await api.listInterfaces().catch(() => interfaces);
        const effectiveLanIp =
          resolveLanInterface(
            freshIfaces,
            config?.preferred_lan_iface,
            config?.preferred_lan_ip,
          )?.address ?? '';
        set({ interfaces: freshIfaces });
        const [lanDevices, bleDevices] = await Promise.all([
          api.discoverLan(effectiveLanIp, 4).catch(() => [] as DeviceEndpointDto[]),
          api.scanBle(6).catch(() => [] as BleDeviceDto[]),
        ]);
        set({ lanDevices, bleDevices });
      });
      set({ scanning: false });
    },

    ...connectActions,
  };
});
