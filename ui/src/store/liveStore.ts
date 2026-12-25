import { create } from 'zustand';
import { api, type LogEntryDto, type TransferSignalDto } from '../lib/api';
import { translate } from '../lib/i18n';

interface ToastItem {
  id: number;
  kind: 'info' | 'error';
  text: string;
}

export interface TransferUiItem {
  id: string;
  deviceId: string;
  deviceName: string;
  direction: 'incoming' | 'outgoing';
  status: string;
  filename: string;
  transferred: number;
  total: number;
  fileIndex: number;
  fileCount: number;
  active: boolean;
  updatedAtMs: number;
}

const MAX_TRANSFERS = 8;
let toastSeq = 1;

function pruneTransfers(map: Record<string, TransferUiItem>): Record<string, TransferUiItem> {
  const entries = Object.values(map);
  if (entries.length <= MAX_TRANSFERS) return map;
  const sorted = entries.sort((a, b) => {
    if (a.active !== b.active) return a.active ? -1 : 1;
    return b.updatedAtMs - a.updatedAtMs;
  });
  const next: Record<string, TransferUiItem> = {};
  for (const item of sorted.slice(0, MAX_TRANSFERS)) {
    next[item.id] = item;
  }
  return next;
}

interface LiveStore {
  logs: LogEntryDto[];
  logLevel: string;
  toasts: ToastItem[];
  transfers: Record<string, TransferUiItem>;

  appendLogs: (entries: LogEntryDto[]) => void;
  prependRecentLogs: (recentLogs: LogEntryDto[]) => void;
  clearLogs: () => void;
  setLogLevel: (level: string) => void;
  changeLogLevel: (level: string) => void;
  notify: (kind: 'info' | 'error', text: string) => void;
  registerOutgoingTransfer: (id: string, deviceId: string, deviceName: string) => void;
  dismissTransfer: (id: string) => void;
  handleTransferEvent: (signal: TransferSignalDto) => void;
}

export const useLiveStore = create<LiveStore>((set, get) => {
  const pushLog = (level: 'info' | 'error', message: string) => {
    const entry: LogEntryDto = {
      ts_ms: Date.now(),
      level: level === 'error' ? 'ERROR' : 'INFO',
      source: 'ui',
      target: 'app',
      message,
    };
    set((s) => ({ logs: [...s.logs, entry].slice(-2000) }));
  };

  return {
    logs: [],
    logLevel: 'info',
    toasts: [],
    transfers: {},

    appendLogs: (entries) => {
      if (entries.length === 0) return;
      set((s) => ({ logs: [...s.logs, ...entries].slice(-2000) }));
    },

    prependRecentLogs: (recentLogs) => {
      if (recentLogs.length === 0) return;
      set((s) => {
        const seen = new Set(recentLogs.map((e) => `${e.ts_ms}:${e.source}:${e.message}`));
        const tail = s.logs.filter((e) => !seen.has(`${e.ts_ms}:${e.source}:${e.message}`));
        return { logs: [...recentLogs, ...tail].slice(-2000) };
      });
    },

    clearLogs: () => set({ logs: [] }),
    setLogLevel: (logLevel) => set({ logLevel }),

    changeLogLevel: (lvl) => {
      void runAction(
        () => api.setLogLevel(lvl),
        (applied) => set({ logLevel: applied }),
      );
    },

    notify: (kind, text) => {
      pushLog(kind, text);
      const id = toastSeq++;
      set((s) => ({ toasts: [...s.toasts.slice(-2), { id, kind, text }] }));
      window.setTimeout(() => {
        set((s) => ({ toasts: s.toasts.filter((item) => item.id !== id) }));
      }, 4200);
    },

  registerOutgoingTransfer: (id, deviceId, deviceName) => {
    set((s) => {
      if (s.transfers[id]) return s;
      return {
        transfers: pruneTransfers({
          ...s.transfers,
          [id]: {
            id,
            deviceId,
            deviceName,
            direction: 'outgoing',
            status: translate('app.transfer.preparing'),
            filename: '',
            transferred: 0,
            total: 0,
            fileIndex: 0,
            fileCount: 0,
            active: true,
            updatedAtMs: Date.now(),
          },
        }),
      };
    });
  },

  dismissTransfer: (id) =>
    set((s) => {
      const next = { ...s.transfers };
      delete next[id];
      return { transfers: next };
    }),

  handleTransferEvent: (signal) => {
    const { device_id, device_name, transfer_id, direction, event: ev } = signal;
    const now = Date.now();
    const base = (prev?: TransferUiItem): TransferUiItem => ({
      id: transfer_id,
      deviceId: device_id,
      deviceName: device_name || prev?.deviceName || device_id,
      direction,
      status: prev?.status ?? '',
      filename: prev?.filename ?? '',
      transferred: prev?.transferred ?? 0,
      total: prev?.total ?? 0,
      fileIndex: prev?.fileIndex ?? 0,
      fileCount: prev?.fileCount ?? 0,
      active: prev?.active ?? true,
      updatedAtMs: now,
    });

    switch (ev.kind) {
      case 'waiting_for_incoming':
        // Background receiver idle state — do not create a visible progress card until an offer arrives.
        return;
      case 'preparing':
        if (direction === 'incoming') return;
        set((s) => ({
          transfers: pruneTransfers({
            ...s.transfers,
            [transfer_id]: {
              ...base(s.transfers[transfer_id]),
              status: translate('app.transfer.preparing'),
              active: true,
            },
          }),
        }));
        return;
      case 'waiting_for_phone':
        set((s) => ({
          transfers: pruneTransfers({
            ...s.transfers,
            [transfer_id]: {
              ...base(s.transfers[transfer_id]),
              status: translate('app.transfer.waitingAccept'),
              active: true,
            },
          }),
        }));
        return;
      case 'offer': {
        const totalBytes = ev.files.reduce((sum, f) => sum + f.size, 0);
        set((s) => ({
          transfers: pruneTransfers({
            ...s.transfers,
            [transfer_id]: {
              ...base(s.transfers[transfer_id]),
              status: translate('app.transfer.transferring'),
              filename: ev.files[0]?.name ?? '',
              total: totalBytes,
              fileIndex: ev.files.length > 0 ? 1 : 0,
              fileCount: ev.files.length,
              active: true,
            },
          }),
        }));
        return;
      }
      case 'progress':
        set((s) => ({
          transfers: pruneTransfers({
            ...s.transfers,
            [transfer_id]: {
              ...base(s.transfers[transfer_id]),
              status: translate('app.transfer.transferring'),
              filename: ev.filename,
              transferred: ev.transferred,
              total: ev.total,
              fileIndex: ev.file_index,
              fileCount: ev.file_count,
              active: true,
            },
          }),
        }));
        return;
      case 'file_complete':
        set((s) => {
          const prev = s.transfers[transfer_id];
          if (!prev) return s;
          return {
            transfers: {
              ...s.transfers,
              [transfer_id]: {
                ...prev,
                filename: ev.file.info.name || prev.filename,
                updatedAtMs: now,
              },
            },
          };
        });
        return;
      case 'complete':
        set((s) => {
          const prev = base(s.transfers[transfer_id]);
          const firstName = ev.summary.files[0]?.info.name || prev.filename;
          const total = ev.summary.bytes || prev.total;
          return {
            transfers: pruneTransfers({
              ...s.transfers,
              [transfer_id]: {
                ...prev,
                status: translate('app.transfer.completed'),
                filename: firstName,
                transferred: total,
                total,
                fileCount: ev.summary.files.length || prev.fileCount,
                fileIndex: ev.summary.files.length || prev.fileIndex,
                active: false,
              },
            }),
          };
        });
        get().notify('info', translate('app.toast.transferComplete'));
        return;
      case 'cancelled':
        set((s) => {
          const prev = s.transfers[transfer_id];
          if (!prev) return s;
          return {
            transfers: {
              ...s.transfers,
              [transfer_id]: {
                ...prev,
                status: translate('app.transfer.cancelled'),
                active: false,
                updatedAtMs: now,
              },
            },
          };
        });
        return;
      case 'failed':
        set((s) => {
          const prev = s.transfers[transfer_id];
          if (direction === 'incoming' && !prev) return s;
          return {
            transfers: pruneTransfers({
              ...s.transfers,
              [transfer_id]: {
                ...base(prev),
                status: ev.error,
                active: false,
              },
            }),
          };
        });
        get().notify('error', ev.error);
        return;
    }
  },
};
});

/** Execute an async UI command, forwarding any thrown error to the toast/log notifier. */
export async function runAction<T>(
  fn: () => Promise<T>,
  onOk?: (res: T) => void | Promise<void>,
): Promise<T | undefined> {
  try {
    const res = await fn();
    await onOk?.(res);
    return res;
  } catch (err) {
    useLiveStore.getState().notify('error', String(err));
    return undefined;
  }
}
