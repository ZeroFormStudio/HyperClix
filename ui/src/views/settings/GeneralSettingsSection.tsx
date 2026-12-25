import { useEffect, useState } from 'react';
import type { AppConfig } from '../../lib/api';
import { Select } from '../../components/Select';
import { SettingToggleRow, Switch } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface GeneralSettingsSectionProps {
  config: AppConfig;
  backgroundBlurSupported: boolean | null;
  onPatchConfig: (updater: (cur: AppConfig) => AppConfig) => void;
}

export function GeneralSettingsSection({
  config,
  backgroundBlurSupported,
  onPatchConfig,
}: GeneralSettingsSectionProps) {
  const { t, availableLocales } = useI18n();
  const [deviceNameDraft, setDeviceNameDraft] = useState(config.device_name);

  useEffect(() => {
    setDeviceNameDraft(config.device_name);
  }, [config.device_name]);

  const commitDeviceName = () => {
    const trimmed = deviceNameDraft.trim() || 'Linux PC';
    if (trimmed !== config.device_name) {
      onPatchConfig((cur) => ({ ...cur, device_name: trimmed }));
    }
  };

  return (
    <>
      {/* Theme & Language */}
      <div className="ln-card divide-y divide-[var(--hc-border)]">
        <div className="p-3.5 flex items-center justify-between">
          <span className="font-medium">{t('settings.theme')}</span>
          <div
            className="inline-flex gap-1 p-0.5 rounded-[6px]"
            style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
          >
            {(
              [
                ['system', t('common.theme.system')],
                ['light', t('common.theme.light')],
                ['dark', t('common.theme.dark')],
              ] as const
            ).map(([val, label]) => (
              <button
                key={val}
                type="button"
                onClick={() => onPatchConfig((cur) => ({ ...cur, theme: val }))}
                className="px-2.5 py-1 rounded-[5px] text-[11px] font-medium"
                style={{
                  background: config.theme === val ? 'var(--hc-nav-active)' : 'transparent',
                  color: config.theme === val ? 'var(--hc-text)' : 'var(--hc-text-muted)',
                }}
              >
                {label}
              </button>
            ))}
          </div>
        </div>
        <SettingToggleRow
          title={t('settings.amoledDark')}
          description={t('settings.amoledDarkHint')}
          checked={config.amoled_dark}
          onToggle={() =>
            onPatchConfig((cur) => ({ ...cur, amoled_dark: !cur.amoled_dark }))
          }
        />
        <div className="p-3.5 flex items-center justify-between gap-4">
          <span className="font-medium">{t('settings.language')}</span>
          <Select
            menuAlign="right"
            className="w-44"
            value={config.language || 'auto'}
            onChange={(val) => onPatchConfig((cur) => ({ ...cur, language: val }))}
            options={[
              { value: 'auto', label: t('settings.languageAuto') },
              ...availableLocales.map((loc) => ({ value: loc.code, label: loc.name })),
            ]}
          />
        </div>
      </div>

      {/* Background blur */}
      <div className="ln-card p-3.5 flex items-center justify-between gap-4">
        <div>
          <div className="font-medium">{t('settings.backgroundBlur')}</div>
          <div className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('settings.backgroundBlurHint')}
          </div>
          {backgroundBlurSupported === false && (
            <div className="text-[11px]" style={{ color: 'var(--hc-warning)' }}>
              {t('settings.backgroundBlurUnsupported')}
            </div>
          )}
        </div>
        <Switch
          checked={config.background_blur && backgroundBlurSupported === true}
          disabled={backgroundBlurSupported !== true}
          ariaLabel={t('settings.backgroundBlur')}
          onToggle={() =>
            onPatchConfig((cur) => ({ ...cur, background_blur: !cur.background_blur }))
          }
        />
      </div>

      {/* Device Name */}
      <div className="ln-card p-3.5 flex items-center justify-between gap-4">
        <span className="font-medium shrink-0">{t('settings.deviceName')}</span>
        <input
          value={deviceNameDraft}
          onChange={(e) => setDeviceNameDraft(e.target.value)}
          onBlur={commitDeviceName}
          onKeyDown={(e) => {
            if (e.key === 'Enter') e.currentTarget.blur();
          }}
          className="ln-sub w-56 px-2.5 py-1.5 text-xs outline-none"
          style={{ color: 'var(--hc-text)' }}
        />
      </div>
    </>
  );
}
