import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { ArrowDownLeft, ArrowUpRight, FolderOpen, Upload, X } from 'lucide-react';
import { formatBytes, type SessionSummary } from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { DevicePicker } from '../components/DevicePicker';
import { useI18n } from '../lib/i18n';
import type { TransferUiItem } from '../store/liveStore';

interface FilesViewProps {
  sessions: SessionSummary[];
  selectedDeviceId: string | null;
  onSelectDevice: (deviceId: string) => void;
  receivedDir: string;
  transfers: TransferUiItem[];
  onSendFiles: (deviceId: string, paths: string[]) => void;
  onCancelTransfer: (transferId: string) => void;
  onDismissTransfer: (transferId: string) => void;
  onOpenReceivedDir: () => void;
  onChangeReceivedDir: (path: string) => void;
}

export function FilesView({
  sessions,
  selectedDeviceId,
  onSelectDevice,
  receivedDir,
  transfers,
  onSendFiles,
  onCancelTransfer,
  onDismissTransfer,
  onOpenReceivedDir,
  onChangeReceivedDir,
}: FilesViewProps) {
  const { t } = useI18n();
  const targetSession = sessions.find((s) => s.device_id === selectedDeviceId) ?? null;

  const pickFiles = async () => {
    if (!targetSession) return;
    const picked = await openDialog({ multiple: true, directory: false });
    if (Array.isArray(picked) && picked.length > 0) {
      onSendFiles(targetSession.device_id, picked);
    } else if (typeof picked === 'string') {
      onSendFiles(targetSession.device_id, [picked]);
    }
  };

  const pickDir = async () => {
    const picked = await openDialog({ directory: true, multiple: false });
    if (typeof picked === 'string') {
      onChangeReceivedDir(picked);
    }
  };

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between gap-3 shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-3 min-w-0">
          <span className="text-[13px] font-medium tracking-[-0.015em] shrink-0">
            {t('nav.files')}
          </span>
          <DevicePicker
            sessions={sessions}
            selectedDeviceId={targetSession?.device_id ?? null}
            onSelect={onSelectDevice}
          />
        </div>
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            onClick={onOpenReceivedDir}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1.5"
          >
            <FolderOpen size={12} />
            <span>{t('common.openReceivedDir')}</span>
          </button>
          <WindowControls />
        </div>
      </div>

      <div className="p-6 flex-1 overflow-y-auto space-y-4">
        {/* Dropzone */}
        <button
          type="button"
          disabled={!targetSession}
          onClick={() => void pickFiles()}
          className="w-full py-12 rounded-[8px] flex flex-col items-center justify-center gap-2.5 transition disabled:opacity-45"
          style={{
            background: 'var(--hc-sub)',
            border: '1px dashed var(--hc-border-strong)',
          }}
        >
          <Upload size={18} style={{ color: 'var(--hc-text-muted)' }} />
          <span className="text-xs font-medium">
            {targetSession
              ? t('files.dropzoneToDevice', { device: targetSession.display_name || targetSession.device_id })
              : t('common.connectPhoneFirst')}
          </span>
        </button>

        {/* Concurrent Transfers List */}
        {transfers.length > 0 && (
          <div className="space-y-2">
            {transfers.map((item) => {
              const pct =
                item.total > 0
                  ? Math.min(100, Math.round((item.transferred / item.total) * 100))
                  : 0;
              return (
                <div key={item.id} className="ln-card p-3.5 space-y-2 text-xs">
                  <div className="flex items-center justify-between gap-2">
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5">
                        {item.direction === 'incoming' ? (
                          <ArrowDownLeft size={12} style={{ color: 'var(--hc-success)' }} className="shrink-0" />
                        ) : (
                          <ArrowUpRight size={12} style={{ color: 'var(--hc-primary)' }} className="shrink-0" />
                        )}
                        <span className="font-medium truncate">
                          {item.filename || item.status}
                        </span>
                        <span
                          className="text-[10.5px] px-1.5 py-0.5 rounded shrink-0"
                          style={{
                            background: 'var(--hc-sub)',
                            color: 'var(--hc-text-muted)',
                            border: '1px solid var(--hc-border)',
                          }}
                        >
                          {item.deviceName}
                        </span>
                      </div>
                      <div
                        className="text-[11px] font-mono tabular mt-0.5"
                        style={{ color: 'var(--hc-text-subtle)' }}
                      >
                        {item.status}
                        {item.fileCount > 0 ? ` · ${item.fileIndex}/${item.fileCount}` : ''}
                        {item.total > 0
                          ? ` · ${formatBytes(item.transferred)} / ${formatBytes(item.total)}`
                          : ''}
                      </div>
                    </div>
                    {item.active ? (
                      <button
                        type="button"
                        onClick={() => onCancelTransfer(item.id)}
                        className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1 shrink-0"
                      >
                        <X size={12} />
                        <span>{t('common.cancel')}</span>
                      </button>
                    ) : (
                      <button
                        type="button"
                        onClick={() => onDismissTransfer(item.id)}
                        className="ln-icon-btn shrink-0"
                        title={t('common.ignore')}
                      >
                        <X size={12} />
                      </button>
                    )}
                  </div>

                  {item.total > 0 && (
                    <div
                      className="w-full h-1.5 rounded-full overflow-hidden"
                      style={{ background: 'var(--hc-sub)' }}
                    >
                      <div
                        className="h-full rounded-full transition-all duration-150"
                        style={{ width: `${pct}%`, background: 'var(--hc-primary)' }}
                      />
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}

        {/* Received Directory Bar */}
        <div className="ln-card px-4 py-3 flex items-center justify-between gap-3 text-xs">
          <div className="min-w-0">
            <div className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
              {t('files.receivedDir')}
            </div>
            <div className="font-mono truncate mt-0.5">{receivedDir || '--'}</div>
          </div>
          <button
            type="button"
            onClick={() => void pickDir()}
            className="ln-btn-sec px-3 py-1.5 text-xs shrink-0"
          >
            {t('common.dirChange')}
          </button>
        </div>
      </div>
    </section>
  );
}
