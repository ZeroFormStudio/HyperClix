import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { FolderOpen, Upload } from 'lucide-react';
import type { ClipboardHistoryEntry } from '../../lib/api';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface QuickFeatureCardsProps {
  receivedDir: string;
  peerName: string;
  clipboardEnabled: boolean;
  latestClipboard: ClipboardHistoryEntry | null;
  onSendFiles: (paths: string[]) => void;
  onOpenReceivedDir: () => void;
  onToggleClipboard: (enabled: boolean) => void;
}

export function QuickFeatureCards({
  receivedDir,
  peerName,
  clipboardEnabled,
  latestClipboard,
  onSendFiles,
  onOpenReceivedDir,
  onToggleClipboard,
}: QuickFeatureCardsProps) {
  const { t, locale } = useI18n();
  const deviceLabel = peerName || t('common.deviceFallback');

  const handlePickFiles = async () => {
    const picked = await openDialog({ multiple: true, directory: false });
    if (Array.isArray(picked) && picked.length > 0) {
      onSendFiles(picked);
    } else if (typeof picked === 'string') {
      onSendFiles([picked]);
    }
  };

  return (
    <div className="grid grid-cols-2 gap-4 flex-1 min-h-[160px]">
      <div className="ln-card p-4 flex flex-col justify-between gap-3">
        <div className="flex items-center justify-between text-xs gap-2">
          <span className="font-medium shrink-0">{t('dashboard.fileTransfer')}</span>
          <button
            type="button"
            onClick={onOpenReceivedDir}
            className="flex items-center gap-1 text-[11px] font-mono truncate hover:underline"
            style={{ color: 'var(--hc-text-subtle)' }}
            title={receivedDir}
          >
            <FolderOpen size={11} className="shrink-0" />
            <span className="truncate">{receivedDir || t('dashboard.openDir')}</span>
          </button>
        </div>
        <button
          type="button"
          onClick={() => void handlePickFiles()}
          className="flex-1 flex flex-col items-center justify-center gap-2 py-5 rounded-[6px] transition hover:opacity-90"
          style={{
            background: 'var(--hc-sub)',
            border: '1px dashed var(--hc-border-strong)',
          }}
        >
          <Upload size={15} style={{ color: 'var(--hc-text-muted)' }} />
          <span className="text-xs" style={{ color: 'var(--hc-text-muted)' }}>
            {t('dashboard.dropFilesHint')}
          </span>
        </button>
      </div>

      <div className="ln-card p-4 flex flex-col justify-between gap-3">
        <SettingToggleRow
          className=""
          titleClassName="text-xs font-medium"
          title={t('dashboard.clipboardSync')}
          checked={clipboardEnabled}
          onToggle={() => onToggleClipboard(!clipboardEnabled)}
        />

        <div className="ln-sub p-3 space-y-1.5 flex-1 flex flex-col justify-center">
          {latestClipboard ? (
            <>
              <div
                className="flex items-center justify-between text-[11px]"
                style={{ color: 'var(--hc-text-subtle)' }}
              >
                <span>
                  {latestClipboard.direction === 'incoming'
                    ? t('common.dir.incoming', { device: deviceLabel })
                    : t('common.dir.outgoing', { device: deviceLabel })}
                </span>
                <span className="tabular">
                  {new Date(latestClipboard.timestamp_ms).toLocaleTimeString(locale, {
                    hour12: false,
                  })}
                </span>
              </div>
              <div className="text-xs font-mono line-clamp-2 break-all">
                {latestClipboard.content.text ||
                  (latestClipboard.content.files.length > 0
                    ? t('dashboard.filesCount', {
                        count: latestClipboard.content.files.length,
                      })
                    : t('dashboard.richText'))}
              </div>
            </>
          ) : (
            <div className="text-xs text-center" style={{ color: 'var(--hc-text-subtle)' }}>
              {clipboardEnabled
                ? t('dashboard.waitingClipboard')
                : t('dashboard.disabled')}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
