import { useEffect } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api } from '../lib/api';
import type {
  AppConfig,
  CallStateSignalDto,
  ClipboardHistoryEntry,
  DaemonErrorDto,
  LogEntryDto,
  LoginFinishedPayload,
  RelaySignalDto,
  SessionSummary,
  TransferSignalDto,
} from '../lib/api';
import { translate } from '../lib/i18n';
import { useAppStore } from '../store/appStore';
import { useLiveStore } from '../store/liveStore';

export function useDaemonEvents() {
  useEffect(() => {
    const subs = [
      listen<SessionSummary[]>('daemon://sessions', (e) => {
        if (Array.isArray(e.payload)) {
          useAppStore.getState().applySessionsUpdate(e.payload);
        }
      }),
      listen<void>('daemon://reconnected', () => {
        const app = useAppStore.getState();
        void app.refreshAccounts().catch(() => {});
        void app.refreshLiveState().catch(() => {});
        void api
          .appVersionInfo()
          .then((info) => app.setVersionInfo(info))
          .catch(() => {});
      }),
      listen<LogEntryDto[]>('log://entries', (e) => {
        if (Array.isArray(e.payload)) {
          useLiveStore.getState().appendLogs(e.payload);
        }
      }),
      listen<DaemonErrorDto>('daemon://error', (e) => {
        const { device_id, message } = e.payload;
        const devName = device_id
          ? useAppStore.getState().sessions[device_id]?.display_name || device_id
          : null;
        useLiveStore.getState().notify('error', devName ? `${devName}: ${message}` : message);
      }),
      listen<LoginFinishedPayload>('daemon://login-finished', (e) => {
        useLiveStore.getState().notify(
          e.payload.ok ? 'info' : 'error',
          e.payload.ok
            ? translate('app.toast.loginSucceeded', { account: e.payload.message })
            : e.payload.message,
        );
        if (e.payload.ok) {
          useAppStore.getState().setQrModalOpen(false);
          void useAppStore.getState().refreshAccounts();
        }
      }),
      listen<ClipboardHistoryEntry>('daemon://clipboard-history', (e) => {
        useAppStore.getState().pushClipboardEntry(e.payload);
      }),
      listen<RelaySignalDto>('daemon://relay', (e) => {
        useAppStore.getState().applyRelaySignal(e.payload);
      }),
      listen<CallStateSignalDto>('daemon://call-state', (e) => {
        useAppStore.getState().applyCallSignal(e.payload);
      }),
      listen<TransferSignalDto>('daemon://transfer', (e) => {
        useLiveStore.getState().handleTransferEvent(e.payload);
      }),
      listen<AppConfig>('config://updated', (e) => {
        useAppStore.getState().setConfig(e.payload);
      }),
    ];

    return () => {
      for (const p of subs) {
        void p.then((fn) => fn()).catch(() => {});
      }
    };
  }, []);

  // Native file drag-and-drop on main window sends to the currently selected connected device.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void getCurrentWindow()
      .onDragDropEvent((event) => {
        const { selectedDeviceId, sessions, sendFiles } = useAppStore.getState();
        if (
          event.payload.type === 'drop' &&
          event.payload.paths.length > 0 &&
          selectedDeviceId &&
          sessions[selectedDeviceId]
        ) {
          void sendFiles(selectedDeviceId, event.payload.paths);
        }
      })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
}
