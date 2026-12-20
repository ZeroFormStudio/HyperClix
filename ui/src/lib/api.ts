import { invoke } from '@tauri-apps/api/core';
import type {
  AccountSummary,
  ActiveCallDto,
  AppConfig,
  AppVersionInfo,
  AutostartStatus,
  BleDeviceDto,
  ClipboardHistoryEntry,
  ConnectDeviceRequest,
  DeviceEndpointDto,
  FullEnvCheck,
  InterfaceDto,
  LogEntryDto,
  PhoneAppUiDto,
  QrLoginUiInfo,
  RelayOpenResult,
  RelayStateDto,
  SessionSummary,
  UpdateCheckResult,
  ViewerBootstrap,
} from './generated';

export type * from './generated';

type LinkKind = 'Direct' | 'Lan' | 'Ble';
export type DeviceProfileId = 'pc' | 'other-pc';
export type ServiceRegion = 'cn' | 'sg' | 'de' | 'ru' | 'i2' | 'us';

export const SERVICE_REGIONS: ReadonlyArray<ServiceRegion> = ['cn', 'sg', 'de', 'ru', 'i2', 'us'];

export function formatLinkBadge(kind: LinkKind | null | undefined): string {
  switch (kind) {
    case 'Direct':
      return 'P2P';
    case 'Lan':
      return 'LAN';
    case 'Ble':
      return 'BLE';
    default:
      return '';
  }
}

export const api = {
  isDebugMode: () => invoke<boolean>('is_debug_mode'),
  viewerPositionSupported: () => invoke<boolean>('viewer_position_supported'),
  getConfig: () => invoke<AppConfig>('get_config'),
  saveConfig: (cfg: AppConfig) => invoke<AppConfig>('save_config', { cfg }),
  setBackgroundBlur: (enabled: boolean) =>
    invoke<void>('set_background_blur', { enabled }),
  backgroundBlurSupported: () => invoke<boolean>('background_blur_supported'),
  resetAppWindowSizes: () => invoke<AppConfig>('reset_app_window_sizes'),
  resetViewerPositions: () => invoke<AppConfig>('reset_viewer_positions'),
  setAppWindowSize: (pkg: string, width: number | null, height: number | null) =>
    invoke<AppConfig>('set_app_window_size', { package: pkg, width, height }),
  getAutostartStatus: () => invoke<AutostartStatus>('get_autostart_status'),
  setAutostartEnabled: (enabled: boolean) =>
    invoke<AutostartStatus>('set_autostart_enabled', { enabled }),
  appVersionInfo: () => invoke<AppVersionInfo>('app_version_info'),
  restartUserDaemon: () => invoke<AppVersionInfo>('restart_user_daemon'),
  checkAppUpdate: () => invoke<UpdateCheckResult>('check_app_update'),
  checkEnvironment: () => invoke<FullEnvCheck>('check_environment'),
  getLogsDir: () => invoke<string>('get_logs_dir'),
  getRecentLogs: () => invoke<LogEntryDto[]>('get_recent_logs'),
  getLogLevel: () => invoke<string>('get_log_level'),
  setLogLevel: (level: string) => invoke<string>('set_log_level', { level }),
  openDir: (path: string) => invoke<void>('open_dir', { path }),

  listAccounts: () => invoke<AccountSummary[]>('list_accounts'),
  accountInfo: () => invoke<AccountSummary | null>('account_info'),
  loadAccount: (id: string) => invoke<AccountSummary>('load_account', { id }),
  registerAccount: (id: string) => invoke<AccountSummary>('register_account', { id }),
  removeAccount: (id: string) => invoke<void>('remove_account', { id }),
  beginQrLogin: (profile: string, region: ServiceRegion = 'cn', locale = 'en_US') =>
    invoke<QrLoginUiInfo>('begin_qr_login', { profile, region, locale }),
  cancelQrLogin: () => invoke<void>('cancel_qr_login'),

  listInterfaces: () => invoke<InterfaceDto[]>('list_interfaces'),
  listWifiInterfaces: () => invoke<string[]>('list_wifi_interfaces'),
  scanBle: (timeoutSecs = 6) => invoke<BleDeviceDto[]>('scan_ble', { timeoutSecs }),
  discoverLan: (localIp: string, timeoutSecs = 4) =>
    invoke<DeviceEndpointDto[]>('discover_lan', { localIp, timeoutSecs }),
  listSessions: () => invoke<SessionSummary[]>('list_sessions'),
  connectDevice: (req: ConnectDeviceRequest) =>
    invoke<SessionSummary>('connect_device', { req }),
  connectLan: (
    localIp: string,
    peerIp: string,
    port: number,
    deviceName: string,
    wifiIface: string,
  ) =>
    invoke<SessionSummary>('connect_lan', {
      localIp,
      peerIp,
      port,
      deviceName,
      wifiIface,
    }),
  connectBleToLan: (
    bleAddress: string,
    localIp: string,
    deviceName: string,
    wifiIface: string,
  ) =>
    invoke<SessionSummary>('connect_ble_to_lan', {
      bleAddress,
      localIp,
      deviceName,
      wifiIface,
    }),
  connectBleToP2p: (bleAddress: string, deviceName: string, wifiIface: string) =>
    invoke<SessionSummary>('connect_ble_to_p2p', { bleAddress, deviceName, wifiIface }),
  connectBleSmart: (
    bleAddress: string,
    localIp: string,
    deviceName: string,
    wifiIface: string,
  ) =>
    invoke<SessionSummary>('connect_ble_smart', {
      bleAddress,
      localIp,
      deviceName,
      wifiIface,
    }),
  cancelConnect: (target?: string) => invoke<void>('cancel_connect', { target: target ?? null }),
  upgradeToP2p: (deviceId: string, wifiIface: string) =>
    invoke<SessionSummary>('upgrade_to_p2p', { deviceId, wifiIface }),
  disconnect: (deviceId: string) => invoke<void>('disconnect', { deviceId }),
  disconnectAll: () => invoke<void>('disconnect_all'),

  setClipboardEnabled: (deviceId: string, enabled: boolean) =>
    invoke<void>('set_clipboard_enabled', { deviceId, enabled }),
  sendClipboardText: (deviceId: string, text: string) =>
    invoke<void>('send_clipboard_text', { deviceId, text }),
  getClipboardHistory: () => invoke<ClipboardHistoryEntry[]>('get_clipboard_history'),

  getReceivedDir: () => invoke<string>('get_received_dir'),
  sendFiles: (deviceId: string, paths: string[]) =>
    invoke<string>('send_files', { deviceId, paths }),
  cancelTransfer: (transferId: string) => invoke<void>('cancel_transfer', { transferId }),

  setRelayEnabled: (deviceId: string, enabled: boolean) =>
    invoke<void>('set_relay_enabled', { deviceId, enabled }),
  getRelayState: (deviceId: string) => invoke<RelayStateDto>('get_relay_state', { deviceId }),
  openRelay: (deviceId: string) => invoke<RelayOpenResult>('open_relay', { deviceId }),
  listApps: (deviceId: string) => invoke<PhoneAppUiDto[]>('list_apps', { deviceId }),

  setCallingEnabled: (deviceId: string, enabled: boolean) =>
    invoke<void>('set_calling_enabled', { deviceId, enabled }),
  getActiveCalls: () => invoke<ActiveCallDto[]>('get_active_calls'),
  answerCall: (deviceId: string) => invoke<void>('answer_call', { deviceId }),
  rejectCall: (deviceId: string) => invoke<void>('reject_call', { deviceId }),
  hangupCall: (deviceId: string) => invoke<void>('hangup_call', { deviceId }),
  holdCall: (deviceId: string, hold: boolean) => invoke<void>('hold_call', { deviceId, hold }),
  silenceCall: (deviceId: string) => invoke<void>('silence_call', { deviceId }),
  setCallMicMuted: (deviceId: string, muted: boolean) =>
    invoke<void>('set_call_mic_muted', { deviceId, muted }),
  transferCallToPhone: (deviceId: string) =>
    invoke<void>('transfer_call_to_phone', { deviceId }),
  dialNumber: (deviceId: string, number: string) =>
    invoke<void>('dial_number', { deviceId, number }),

  openDesktopViewer: (deviceId: string) =>
    invoke<ViewerBootstrap>('open_desktop_viewer', { deviceId }),
  attachScreenViewer: (deviceId: string) =>
    invoke<ViewerBootstrap>('attach_screen_viewer', { deviceId }),
  openAppViewer: (deviceId: string, pkg: string) =>
    invoke<ViewerBootstrap>('open_app_viewer', { deviceId, package: pkg }),
  openCameraViewer: (
    deviceId: string,
    cameraId: number,
    width: number,
    height: number,
    virtualCamera: boolean,
    virtualCameraName: string,
  ) =>
    invoke<ViewerBootstrap>('open_camera_viewer', {
      deviceId,
      cameraId,
      width,
      height,
      virtualCamera,
      virtualCameraName,
    }),
  getViewerBootstrap: (streamId: string) =>
    invoke<ViewerBootstrap>('get_viewer_bootstrap', { streamId }),
  sendScreenMouse: (
    streamId: string,
    action: number,
    buttonState: number,
    x: number,
    y: number,
    scroll: number,
  ) =>
    invoke<void>('send_screen_mouse', {
      streamId,
      action,
      buttonState,
      x,
      y,
      scroll,
    }),
  sendScreenKey: (
    streamId: string,
    code: string,
    down: boolean,
    shift: boolean,
    ctrl: boolean,
    alt: boolean,
    meta: boolean,
  ) =>
    invoke<void>('send_screen_key', {
      input: {
        stream_id: streamId,
        code,
        down,
        shift,
        ctrl,
        alt,
        meta,
      },
    }),
  sendScreenText: (streamId: string, text: string) =>
    invoke<void>('send_screen_text', { streamId, text }),
  sendScreenNav: (streamId: string, action: string) =>
    invoke<void>('send_screen_nav', { streamId, action }),
  setScreenAudioActive: (streamId: string, active: boolean) =>
    invoke<void>('set_screen_audio_active', { streamId, active }),
  setViewerVolume: (streamId: string, basisPoints: number) =>
    invoke<number>('set_viewer_volume', { streamId, basisPoints }),
  resizeAppScreen: (
    streamId: string,
    deviceId: string,
    pkg: string,
    width: number,
    height: number,
  ) =>
    invoke<void>('resize_app_screen', {
      streamId,
      deviceId,
      package: pkg,
      width,
      height,
    }),
  fitViewerAspect: (
    streamId: string,
    width: number,
    height: number,
    anchor: 'width' | 'height' | 'contain' | 'orientation' = 'contain',
  ) => invoke<void>('fit_viewer_aspect', { streamId, width, height, anchor }),
  dropFilesToScreen: (streamId: string, paths: string[], x: number, y: number) =>
    invoke<void>('drop_files_to_screen', { streamId, paths, x, y }),
  closeViewer: (streamId: string) => invoke<void>('close_viewer', { streamId }),
};

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatRelayTarget(relayState: RelayStateDto): string | null {
  if (relayState.content && 'Browser' in relayState.content) return relayState.content.Browser.url;
  if (relayState.content && 'Office' in relayState.content) {
    return relayState.content.Office.path || relayState.content.Office.url;
  }
  if (relayState.content && 'Intent' in relayState.content) return relayState.content.Intent.uri;
  return relayState.app?.name || null;
}

export function formatLinkKind(
  kind: LinkKind | null | undefined,
  t?: (key: string) => string,
): string {
  switch (kind) {
    case 'Direct':
      return 'Wi-Fi Direct';
    case 'Lan':
      return t ? t('common.lan') : 'LAN';
    case 'Ble':
      return t ? t('common.ble') : 'BLE';
    default:
      return t ? t('common.connectedPhone') : 'Connected';
  }
}
