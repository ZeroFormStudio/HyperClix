import { useState } from 'react';
import { FileText, Send } from 'lucide-react';
import type { ClipboardHistoryEntry, SessionSummary } from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { Switch } from '../components/SettingToggleRow';
import { useI18n } from '../lib/i18n';

interface ClipboardViewProps {
  session: SessionSummary;
  history: ClipboardHistoryEntry[];
  onToggle: (enabled: boolean) => void;
  onSendText: (text: string) => void;
}

export function ClipboardView({
  session,
  history,
  onToggle,
  onSendText,
}: ClipboardViewProps) {
  const { t, locale } = useI18n();
  const [draft, setDraft] = useState('');
  const deviceLabel = session.peer_name || t('common.deviceFallback');

  const handleSend = () => {
    const val = draft;
    if (!val.trim()) return;
    onSendText(val);
    setDraft('');
  };

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-3">
          <span className="text-[13px] font-medium tracking-[-0.015em]">{t('nav.clipboard')}</span>
          {session.connected && (
            <span
              className="text-[11px] truncate max-w-[180px]"
              style={{ color: 'var(--hc-text-muted)' }}
              title={deviceLabel}
            >
              {deviceLabel}
            </span>
          )}
          <Switch
            checked={session.clipboard_enabled}
            disabled={!session.connected}
            ariaLabel={t('nav.clipboard')}
            onToggle={() => onToggle(!session.clipboard_enabled)}
          />
        </div>
        <WindowControls />
      </div>

      <div className="p-6 flex-1 overflow-y-auto flex flex-col gap-4">
        {/* Quick Send */}
        <div className="ln-card p-3.5 space-y-2.5">
          <textarea
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                e.preventDefault();
                handleSend();
              }
            }}
            rows={3}
            disabled={!session.connected || !session.clipboard_enabled}
            placeholder={
              session.clipboard_enabled
                ? t('clipboard.placeholderEnabled', { device: deviceLabel })
                : t('clipboard.placeholderDisabled')
            }
            className="ln-sub w-full p-2.5 text-xs outline-none resize-none selectable disabled:opacity-45"
            style={{ color: 'var(--hc-text)' }}
          />
          <div className="flex justify-end">
            <button
              type="button"
              disabled={!session.connected || !session.clipboard_enabled || !draft.trim()}
              onClick={handleSend}
              className="ln-btn-primary px-3.5 py-1.5 text-xs flex items-center gap-1.5"
            >
              <Send size={12} />
              <span>{t('clipboard.sendToPhone', { device: deviceLabel })}</span>
            </button>
          </div>
        </div>

        {/* Session History */}
        <div className="space-y-2 flex-1">
          <div className="text-[11px] font-medium" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('clipboard.sessionHistory', { count: history.length })}
          </div>
          {history.length === 0 ? (
            <div
              className="ln-card p-6 text-center text-xs"
              style={{ color: 'var(--hc-text-subtle)' }}
            >
              {t('clipboard.empty')}
            </div>
          ) : (
            history.map((entry, idx) => (
              <div
                key={`${entry.timestamp_ms}-${idx}`}
                className="ln-card p-3.5 space-y-1.5 text-xs"
              >
                <div className="flex items-center justify-between text-[11px]">
                  <span style={{ color: 'var(--hc-text-muted)' }}>
                    {entry.direction === 'incoming'
                      ? t('common.dir.incoming', { device: deviceLabel })
                      : t('common.dir.outgoing', { device: deviceLabel })}
                  </span>
                  <div className="flex items-center gap-2">
                    <span className="tabular font-mono" style={{ color: 'var(--hc-text-subtle)' }}>
                      {new Date(entry.timestamp_ms).toLocaleTimeString(locale, { hour12: false })}
                    </span>
                    {entry.content.text && session.clipboard_enabled && (
                      <button
                        type="button"
                        onClick={() => onSendText(entry.content.text ?? '')}
                        className="ln-btn-sec px-2 py-0.5 text-[11px]"
                      >
                        {t('clipboard.resend')}
                      </button>
                    )}
                  </div>
                </div>
                {entry.content.text && (
                  <div className="font-mono text-xs whitespace-pre-wrap break-all selectable">
                    {entry.content.text}
                  </div>
                )}
                {entry.content.files.length > 0 && (
                  <div className="flex flex-wrap gap-1.5 pt-1">
                    {entry.content.files.map((f) => (
                      <span
                        key={f.path}
                        className="ln-sub px-2 py-1 text-[11px] font-mono flex items-center gap-1"
                      >
                        <FileText size={11} />
                        <span>{f.path.split('/').pop() || f.path}</span>
                      </span>
                    ))}
                  </div>
                )}
              </div>
            ))
          )}
        </div>
      </div>
    </section>
  );
}
