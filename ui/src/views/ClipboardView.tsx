import { useState } from 'react';
import { FileText, Send } from 'lucide-react';
import type { ClipboardHistoryEntry, SessionSummary } from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { Switch } from '../components/SettingToggleRow';
import { Select } from '../components/Select';
import { DeviceIcon } from '../components/DevicePicker';
import { useI18n } from '../lib/i18n';

interface ClipboardViewProps {
  sessions: SessionSummary[];
  selectedDeviceId: string | null;
  history: ClipboardHistoryEntry[];
  onToggle: (deviceId: string, enabled: boolean) => void;
  onSendText: (deviceId: string, text: string) => void;
}

export function ClipboardView({
  sessions,
  selectedDeviceId,
  history,
  onToggle,
  onSendText,
}: ClipboardViewProps) {
  const { t, locale } = useI18n();
  const [draft, setDraft] = useState('');
  // Empty string = broadcast to all clipboard-enabled connected devices
  const [sendTarget, setSendTarget] = useState<string>('');

  const enabledSessions = sessions.filter((s) => s.clipboard_enabled);
  const effectiveTarget =
    sendTarget && enabledSessions.some((s) => s.device_id === sendTarget) ? sendTarget : '';
  const canSend = enabledSessions.length > 0;

  const handleSend = () => {
    const val = draft;
    if (!val.trim() || !canSend) return;
    onSendText(effectiveTarget, val);
    setDraft('');
  };

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <span className="text-[13px] font-medium tracking-[-0.015em]">{t('nav.clipboard')}</span>
        <WindowControls />
      </div>

      <div className="p-6 flex-1 overflow-y-auto flex flex-col gap-4">
        {/* Per-device Clipboard Sync Switches */}
        <div className="ln-card p-3.5 space-y-2 text-xs">
          <div className="text-[11px] font-medium" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('clipboard.connectedDevices')}
          </div>
          {sessions.length === 0 ? (
            <div className="text-xs py-1" style={{ color: 'var(--hc-text-muted)' }}>
              {t('common.connectPhoneFirst')}
            </div>
          ) : (
            <div className="divide-y divide-[var(--hc-border)]">
              {sessions.map((s) => (
                <div
                  key={s.device_id}
                  className="py-2 first:pt-0.5 last:pb-0 flex items-center justify-between gap-3"
                >
                  <div className="flex items-center gap-2 min-w-0">
                    <DeviceIcon
                      deviceType={s.device_type}
                      size={13}
                      className="opacity-70 shrink-0"
                    />
                    <span className="truncate font-medium">
                      {s.display_name || s.device_id}
                    </span>
                    {s.device_id === selectedDeviceId && (
                      <span
                        className="w-1.5 h-1.5 rounded-full shrink-0"
                        style={{ background: 'var(--hc-primary)' }}
                      />
                    )}
                  </div>
                  <Switch
                    checked={s.clipboard_enabled}
                    ariaLabel={s.display_name || s.device_id}
                    onToggle={() => onToggle(s.device_id, !s.clipboard_enabled)}
                  />
                </div>
              ))}
            </div>
          )}
        </div>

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
            disabled={!canSend}
            placeholder={
              canSend
                ? t('clipboard.placeholderEnabled')
                : t('clipboard.placeholderDisabled')
            }
            className="ln-sub w-full p-2.5 text-xs outline-none resize-none selectable disabled:opacity-45"
            style={{ color: 'var(--hc-text)' }}
          />
          <div className="flex items-center justify-between gap-2">
            <Select
              className="w-48"
              value={effectiveTarget}
              onChange={setSendTarget}
              placeholder={t('clipboard.targetAll')}
              options={[
                { value: '', label: t('clipboard.targetAll') },
                ...enabledSessions.map((s) => ({
                  value: s.device_id,
                  label: s.display_name || s.device_id,
                })),
              ]}
            />
            <button
              type="button"
              disabled={!canSend || !draft.trim()}
              onClick={handleSend}
              className="ln-btn-primary px-3.5 py-1.5 text-xs flex items-center gap-1.5"
            >
              <Send size={12} />
              <span>{t('clipboard.sendToPhone')}</span>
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
                  <div className="flex items-center gap-2 min-w-0">
                    <span style={{ color: 'var(--hc-text-muted)' }}>
                      {entry.direction === 'incoming'
                        ? t('common.dir.incoming')
                        : t('common.dir.outgoing')}
                    </span>
                    {entry.device_name && (
                      <span
                        className="text-[10.5px] px-1.5 py-0.5 rounded truncate"
                        style={{
                          background: 'var(--hc-sub)',
                          color: 'var(--hc-text-subtle)',
                          border: '1px solid var(--hc-border)',
                        }}
                      >
                        {entry.device_name}
                      </span>
                    )}
                  </div>
                  <div className="flex items-center gap-2 shrink-0">
                    <span className="tabular font-mono" style={{ color: 'var(--hc-text-subtle)' }}>
                      {new Date(entry.timestamp_ms).toLocaleTimeString(locale, { hour12: false })}
                    </span>
                    {entry.content.text && canSend && (
                      <button
                        type="button"
                        onClick={() => onSendText(effectiveTarget, entry.content.text ?? '')}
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
