import { RefreshCw } from 'lucide-react';
import { SERVICE_REGIONS, type FullEnvCheck, type ServiceRegion } from '../lib/api';
import { useI18n } from '../lib/i18n';
import { useQrLogin } from '../hooks/useQrLogin';
import { Select } from './Select';

interface QrLoginPanelProps {
  active: boolean;
  envCheck?: FullEnvCheck | null;
  envSettled?: boolean;
  compact?: boolean;
  pcDisabledHint?: string;
  onBeforeRefresh?: () => void;
  onError: (msg: string) => void;
  onSuccess?: () => void;
}

export function QrLoginPanel({
  active,
  envCheck,
  envSettled,
  compact = false,
  pcDisabledHint,
  onBeforeRefresh,
  onError,
  onSuccess,
}: QrLoginPanelProps) {
  const { t } = useI18n();
  const {
    profile,
    setProfile,
    region,
    setRegion,
    canUsePc,
    wifiNote,
    qr,
    remaining,
    loading,
    refresh,
  } = useQrLogin({
    active,
    envCheck,
    envSettled,
    onBeforeRefresh,
    onError,
    onSuccess,
  });

  const mins = String(Math.floor(remaining / 60)).padStart(2, '0');
  const secs = String(remaining % 60).padStart(2, '0');

  return (
    <div className="flex flex-col items-center gap-4">
      <div
        className="inline-flex gap-1 p-0.5 rounded-[6px]"
        style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
      >
        <button
          type="button"
          disabled={!canUsePc}
          onClick={() => canUsePc && setProfile('pc')}
          className="px-3 py-1 rounded-[5px] text-xs font-medium transition disabled:opacity-40 disabled:cursor-not-allowed"
          style={{
            background: profile === 'pc' ? 'var(--hc-nav-active)' : 'transparent',
            color: profile === 'pc' ? 'var(--hc-text)' : 'var(--hc-text-muted)',
          }}
          title={
            canUsePc ? t('qr.pcSupportedHint') : (pcDisabledHint ?? t('qr.pcUnsupportedHint'))
          }
        >
          PC (4)
        </button>
        <button
          type="button"
          onClick={() => setProfile('other-pc')}
          className="px-3 py-1 rounded-[5px] text-xs font-medium transition"
          style={{
            background: profile === 'other-pc' ? 'var(--hc-nav-active)' : 'transparent',
            color: profile === 'other-pc' ? 'var(--hc-text)' : 'var(--hc-text-muted)',
          }}
        >
          OTHER_PC (21)
        </button>
      </div>

      <div className="flex items-center justify-center gap-2">
        <span className="text-[11px]" style={{ color: 'var(--hc-text-muted)' }}>
          {t('qr.region')}
        </span>
        <Select
          size="sm"
          value={region}
          options={SERVICE_REGIONS.map((code) => ({
            value: code,
            label: t(`region.${code}`),
          }))}
          onChange={(val) => setRegion(val as ServiceRegion)}
          className="w-[180px]"
        />
      </div>

      {wifiNote && (
        <div
          className="max-w-md px-3 py-2 rounded-[6px] text-[11px] text-center"
          style={{
            background: 'var(--hc-warning-bg)',
            color: 'var(--hc-warning)',
          }}
        >
          {wifiNote}
        </div>
      )}

      <div className={`flex flex-col items-center gap-3 ${compact ? '' : 'py-2'}`}>
        <div
          className={`${compact ? 'w-[172px] h-[172px]' : 'w-[184px] h-[184px]'} rounded-[10px] bg-white p-2.5 flex items-center justify-center shadow-sm`}
        >
          {loading ? (
            <RefreshCw size={20} className="animate-spin text-neutral-500" />
          ) : qr ? (
            <img
              src={qr.image_data_url}
              alt={t('qr.alt')}
              className="w-full h-full object-contain"
            />
          ) : (
            <span className="text-xs text-neutral-500">{t('qr.loadFailed')}</span>
          )}
        </div>

        <div
          className={`flex items-center gap-2 font-mono tabular ${compact ? 'text-[11px]' : 'text-xs'}`}
          style={{ color: 'var(--hc-text-muted)' }}
        >
          <span>{remaining > 0 ? t('qr.remaining', { mins, secs }) : t('qr.expired')}</span>
          <button
            type="button"
            onClick={refresh}
            className="ln-btn-sec px-2 py-0.5 text-[11px]"
          >
            {t('common.refresh')}
          </button>
        </div>

        <p className="text-[11px] text-center" style={{ color: 'var(--hc-text-subtle)' }}>
          {t('qr.scanPathHint')}
        </p>
      </div>
    </div>
  );
}
