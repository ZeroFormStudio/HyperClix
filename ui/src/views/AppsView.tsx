import { useMemo, useState } from 'react';
import { ArrowRight, Globe, RefreshCw, Search, Smartphone } from 'lucide-react';
import { formatRelayTarget, type PhoneAppUiDto, type RelayStateDto, type SessionSummary } from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { DevicePicker } from '../components/DevicePicker';
import { useI18n } from '../lib/i18n';

interface AppsViewProps {
  sessions: SessionSummary[];
  selectedSession: SessionSummary | null;
  onSelectDevice: (deviceId: string) => void;
  apps: PhoneAppUiDto[];
  loading: boolean;
  relayState: RelayStateDto;
  onRefreshApps: () => void;
  onOpenDesktop: () => void;
  onOpenApp: (pkg: string) => void;
  onOpenRelay: () => void;
}

const AVATAR_PALETTE = [
  '#3e5c9a',
  '#2f6e59',
  '#8c4a62',
  '#7a5c2e',
  '#4e548a',
  '#2d6d74',
  '#6c4f82',
  '#565c66',
];

function colorForPackage(pkg: string): string {
  let h = 0;
  for (let i = 0; i < pkg.length; i += 1) {
    h = (h * 31 + pkg.charCodeAt(i)) | 0;
  }
  return AVATAR_PALETTE[Math.abs(h) % AVATAR_PALETTE.length];
}

export function AppsView({
  sessions,
  selectedSession,
  onSelectDevice,
  apps,
  loading,
  relayState,
  onRefreshApps,
  onOpenDesktop,
  onOpenApp,
  onOpenRelay,
}: AppsViewProps) {
  const { t } = useI18n();
  const [query, setQuery] = useState('');

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return apps;
    return apps.filter(
      (a) =>
        a.name.toLowerCase().includes(q) || a.package.toLowerCase().includes(q),
    );
  }, [apps, query]);

  const trimmedQuery = query.trim();
  const looksLikePackage = trimmedQuery.includes('.') && !trimmedQuery.includes(' ');
  const connected = selectedSession !== null;

  const relayLabel = formatRelayTarget(relayState);

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between gap-3 shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-3 min-w-0">
          <span className="text-[13px] font-medium tracking-[-0.015em] shrink-0">
            {t('nav.apps')}
          </span>
          <DevicePicker
            sessions={sessions}
            selectedDeviceId={selectedSession?.device_id ?? null}
            onSelect={onSelectDevice}
          />
        </div>
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            disabled={!connected || loading}
            onClick={onRefreshApps}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1.5"
          >
            <RefreshCw size={11.5} className={loading ? 'animate-spin' : ''} />
            <span>{t('common.refresh')}</span>
          </button>
          <button
            type="button"
            disabled={!connected}
            onClick={onOpenDesktop}
            className="ln-btn-primary px-3 py-1 text-xs flex items-center gap-1.5"
          >
            <Smartphone size={12.5} />
            <span>{t('apps.openDesktop')}</span>
          </button>
          <WindowControls />
        </div>
      </div>

      <div className="p-5 flex-1 overflow-y-auto space-y-4">
        {!connected ? (
          <div
            className="ln-card p-8 text-center text-xs"
            style={{ color: 'var(--hc-text-muted)' }}
          >
            {t('common.connectPhoneFirst')}
          </div>
        ) : (
          <>
            {relayLabel && (
              <div className="ln-card px-4 py-2.5 flex items-center justify-between gap-3">
                <div className="flex items-center gap-2.5 min-w-0">
                  <Globe
                    size={13.5}
                    style={{ color: 'var(--hc-text-muted)' }}
                    className="shrink-0"
                  />
                  <span className="text-xs font-medium truncate">{relayLabel}</span>
                </div>
                <button
                  type="button"
                  onClick={onOpenRelay}
                  className="ln-btn-sec px-2.5 py-1 text-xs shrink-0 flex items-center gap-1"
                >
                  <span>{t('common.open')}</span>
                  <ArrowRight size={11} />
                </button>
              </div>
            )}

            {/* Clean search / direct package launch */}
            <div className="ln-sub px-3 py-1.5 flex items-center gap-2">
              <Search
                size={13.5}
                style={{ color: 'var(--hc-text-subtle)' }}
                className="shrink-0"
              />
              <input
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && looksLikePackage) {
                    onOpenApp(trimmedQuery);
                  }
                }}
                placeholder={t('apps.searchPlaceholder')}
                className="bg-transparent outline-none w-full text-xs"
                style={{ color: 'var(--hc-text)' }}
              />
              {looksLikePackage && (
                <button
                  type="button"
                  onClick={() => onOpenApp(trimmedQuery)}
                  className="ln-btn-sec px-2 py-0.5 text-[11px] shrink-0"
                >
                  {t('common.open')}
                </button>
              )}
            </div>

            {filtered.length === 0 ? (
              <div
                className="ln-card p-8 text-center text-xs"
                style={{ color: 'var(--hc-text-muted)' }}
              >
                {loading ? t('apps.loading') : t('apps.empty')}
              </div>
            ) : (
              <div className="grid grid-cols-4 gap-2.5">
                {filtered.map((app) => (
                  <button
                    key={app.package}
                    type="button"
                    onClick={() => onOpenApp(app.package)}
                    title={app.package}
                    className="ln-card ln-card-interactive p-3.5 flex flex-col items-center gap-2 text-center cursor-pointer"
                  >
                    {app.icon_data_url ? (
                      <img
                        src={app.icon_data_url}
                        alt={app.name}
                        className="w-10 h-10 rounded-[9px] object-cover"
                      />
                    ) : (
                      <div
                        className="w-10 h-10 rounded-[9px] flex items-center justify-center text-sm font-semibold text-white"
                        style={{ background: colorForPackage(app.package) }}
                      >
                        {(app.name || app.package).slice(0, 1).toUpperCase()}
                      </div>
                    )}
                    <div className="text-xs font-medium truncate w-full">
                      {app.name || app.package}
                    </div>
                  </button>
                ))}
              </div>
            )}
          </>
        )}
      </div>
    </section>
  );
}
