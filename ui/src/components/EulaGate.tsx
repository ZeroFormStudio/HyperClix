import { useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { ShieldAlert } from 'lucide-react';
import { Select } from './Select';
import { WindowControls } from './WindowControls';
import { useI18n } from '../lib/i18n';

interface EulaGateProps {
  onAccept: (language: string) => void;
}

const EULA_SECTIONS = ['sec1', 'sec2', 'sec3', 'sec4'] as const;

export function EulaClauses() {
  const { t } = useI18n();

  return (
    <>
      {EULA_SECTIONS.map((sec) => (
        <section key={sec} className="space-y-1">
          <h2 className="font-medium" style={{ color: 'var(--hc-text)' }}>
            {t(`eula.${sec}.title`)}
          </h2>
          <p>{t(`eula.${sec}.body`)}</p>
        </section>
      ))}
    </>
  );
}

export function EulaGate({ onAccept }: EulaGateProps) {
  const { t, languagePref, setLanguagePref, availableLocales } = useI18n();
  const [checked, setChecked] = useState(false);

  return (
    <div
      className="h-full w-full flex flex-col select-none"
      style={{ background: 'var(--hc-shell)', color: 'var(--hc-text)' }}
    >
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-2 text-[13px] font-medium">
          <ShieldAlert size={15} style={{ color: 'var(--hc-primary)' }} />
          <span>{t('eula.title')}</span>
        </div>
        <div className="flex items-center gap-2">
          <Select
            size="sm"
            menuAlign="right"
            value={languagePref}
            onChange={setLanguagePref}
            options={[
              { value: 'auto', label: t('settings.languageAuto') },
              ...availableLocales.map((loc) => ({ value: loc.code, label: loc.name })),
            ]}
          />
          <WindowControls />
        </div>
      </div>

      <div className="flex-1 min-h-0 flex items-center justify-center p-6">
        <div className="ln-card w-full max-w-2xl flex flex-col max-h-full overflow-hidden">
          <div
            className="p-5 overflow-y-auto space-y-3 text-xs leading-relaxed select-text"
            style={{ color: 'var(--hc-text-muted)' }}
          >
            <p className="font-medium text-sm" style={{ color: 'var(--hc-text)' }}>
              {t('eula.intro')}
            </p>
            <EulaClauses />
          </div>

          <div
            className="p-4 flex flex-col gap-3 shrink-0"
            style={{ borderTop: '1px solid var(--hc-border)', background: 'var(--hc-sub)' }}
          >
            <label className="flex items-center gap-2 text-xs cursor-pointer">
              <input
                type="checkbox"
                checked={checked}
                onChange={(e) => setChecked(e.target.checked)}
              />
              <span style={{ color: 'var(--hc-text)' }}>{t('eula.checkbox')}</span>
            </label>
            <div className="flex items-center justify-end gap-2">
              <button
                type="button"
                onClick={() => void getCurrentWindow().close()}
                className="ln-btn-sec px-3.5 py-1.5 text-xs"
              >
                {t('eula.decline')}
              </button>
              <button
                type="button"
                disabled={!checked}
                onClick={() => onAccept(languagePref)}
                className="ln-btn-primary px-4 py-1.5 text-xs disabled:opacity-40"
              >
                {t('eula.accept')}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
