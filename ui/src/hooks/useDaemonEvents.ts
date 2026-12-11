import { useEffect } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import type {
  AppConfig,
  ClipboardHistoryEntry,
  DeviceSession,
  LogEntryDto,
  LoginFinishedPayload,
  RelayEventDto,
  SessionSummary,
  TransferEventDto,
} from '../lib/api';
import { translate } from '../lib/i18n';
import { useAppStore } from '../store/appStore';
import { useLiveStore } from '../store/liveStore';

export function useDaemonEvents() {
  // Subscribe once to all hyperclixd D-Bus events forwarded by Tauri
  useEffect(() => {
    const subs = [
      listen<SessionSummary>('daemon://session-state', (e) => {
        useAppStore.getState().applySessionUpdate(e.payload);
      }),
      listen<DeviceSession[]>('daemon://sessions', (e) => {
        if (Array.isArray(e.payload)) {
          useAppStore.getState().applyDevicesUpdate(e.payload);
        }
      }),
      listen<LogEntryDto[]>('log://entries', (e) => {
        if (Array.isArray(e.payload)) {
          useLiveStore.getState().appendLogs(e.payload);
        }
      }),
      listen<string>('daemon://error', (e) => {
        useLiveStore.getState().notify('error', e.payload);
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
      listen<RelayEventDto>('daemon://relay', (e) => {
        useAppStore.getState().applyRelayEvent(e.payload);
      }),
      listen<TransferEventDto>('daemon://transfer', (e) => {
        useLiveStore.getState().handleTransferEvent(e.payload);
      }),
      listen<AppConfig>('config://updated', (e) => {
        useAppStore.getState().setConfig(e.payload);
      }),
      listen<string>('daemon://ui-action', (e) => {
        if (e.payload === 'open_desktop') {
          void useAppStore.getState().openDesktop();
        } else if (e.payload === 'send_files') {
          useAppStore.getState().setActiveTab('files');
        }
      }),
    ];

    return () => {
      for (const p of subs) {
        void p.then((fn) => fn());
      }
    };
  }, []);

  // Native file drag-and-drop on main window (sends files when connected)
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void getCurrentWindow()
      .onDragDropEvent((event) => {
        if (
          event.payload.type === 'drop' &&
          event.payload.paths.length > 0 &&
          useAppStore.getState().session.connected
        ) {
          void useAppStore.getState().sendFiles(event.payload.paths);
        }
      })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
}
