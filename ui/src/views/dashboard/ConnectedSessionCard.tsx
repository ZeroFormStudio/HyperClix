import { ArrowRight, Globe } from 'lucide-react';
import { formatRelayTarget, type AccountSummary, type RelayStateDto, type SessionSummary } from '../../lib/api';
import { DeviceIcon } from '../../components/DevicePicker';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface ConnectedSessionCardProps {
  session: SessionSummary;
  activeAccount: AccountSummary | null;
  relayState: RelayStateDto;
  onOpenDesktop: () => void;
  onToggleRelay: (enabled: boolean) => void;
  onOpenRelay: () => void;
}

export function ConnectedSessionCard({
  session,
  activeAccount,
  relayState,
  onOpenDesktop,
  onToggleRelay,
  onOpenRelay,
}: ConnectedSessionCardProps) {
  const { t } = useI18n();
  const relayTarget = session.relay_enabled ? formatRelayTarget(relayState) : null;

  return (
    <>
      <div className="grid grid-cols-12 gap-4">
        <div className="ln-card col-span-7 p-4 flex flex-col justify-between gap-4">
          <div className="flex items-center justify-between text-xs">
            <span className="font-medium" style={{ color: 'var(--hc-text-muted)' }}>
              {t('dashboard.currentSession')}
            </span>
            <span className="text-[11px] font-mono tabular" style={{ color: 'var(--hc-text-subtle)' }}>
              {activeAccount?.device_type === 4 ? 'PC (4)' : `OTHER (${activeAccount?.device_type ?? 4})`}
            </span>
          </div>
          <div className="grid grid-cols-2 gap-3 text-xs">
            <div>
              <div className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('dashboard.localAddress')}
              </div>
              <div className="font-mono tabular mt-0.5">{session.local_ip ?? '--'}</div>
            </div>
            <div>
              <div className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('dashboard.phoneAddress')}
              </div>
              <div className="font-mono tabular mt-0.5">{session.peer_ip ?? '--'}</div>
            </div>
          </div>
        </div>

        <div className="ln-card col-span-5 p-4 flex flex-col justify-between gap-4">
          <div className="flex items-center justify-between">
            <span className="text-[13px] font-medium">{t('dashboard.phoneDesktop')}</span>
            <DeviceIcon deviceType={session.device_type} size={14} className="opacity-60" />
          </div>
          <button
            type="button"
            onClick={onOpenDesktop}
            className="ln-btn-primary w-full py-2 px-3.5 text-xs flex items-center justify-center gap-1.5"
          >
            <span>{t('dashboard.openMirror')}</span>
            <ArrowRight size={13} />
          </button>
        </div>
      </div>

      <div className="ln-card px-4 py-3 flex items-center justify-between gap-4">
        <div className="flex items-center gap-3 min-w-0 flex-1">
          <Globe size={14} style={{ color: 'var(--hc-text-muted)' }} className="shrink-0" />
          <div className="min-w-0 flex-1">
            <SettingToggleRow
              className=""
              titleClassName="text-xs font-medium"
              title={relayTarget || t('dashboard.appRelay')}
              description={
                session.relay_enabled
                  ? relayTarget
                    ? relayState.app?.name || t('dashboard.appRelay')
                    : t('dashboard.waitingRelay')
                  : t('dashboard.disabled')
              }
              checked={session.relay_enabled}
              onToggle={() => onToggleRelay(!session.relay_enabled)}
            />
          </div>
        </div>
        {relayTarget && (
          <button
            type="button"
            onClick={onOpenRelay}
            className="ln-btn-sec px-3 py-1.5 text-xs shrink-0 flex items-center gap-1.5"
          >
            <span>{t('common.open')}</span>
            <ArrowRight size={12} />
          </button>
        )}
      </div>
    </>
  );
}
