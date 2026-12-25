import { useEffect, useState } from 'react';
import { RefreshCw, RotateCcw } from 'lucide-react';
import {
  api,
  type AppConfig,
  type AutostartStatus,
  type PhoneAppUiDto,
  type SessionSummary,
} from '../../lib/api';
import { useI18n } from '../../lib/i18n';
import { Switch } from '../../components/SettingToggleRow';
import { AppWindowMemoryRow } from './AppWindowMemoryRow';

interface SystemSettingsSectionProps {
  config: AppConfig;
  sessions: Record<string, SessionSummary>;
  appsByDevice: Record<string, PhoneAppUiDto[]>;
  restartingDaemon: boolean;
  onRestartDaemon: () => void;
  onSetAppWindowSize: (pkg: string, width: number | null, height: number | null) => void;
  onResetAppWindowSizes: () => void;
  onRerunWizard: () => void;
  onError: (msg: string) => void;
}

export function SystemSettingsSection({
  config,
  sessions,
  appsByDevice,
  restartingDaemon,
  onRestartDaemon,
  onSetAppWindowSize,
  onResetAppWindowSizes,
  onRerunWizard,
  onError,
}: SystemSettingsSectionProps) {
  const { t } = useI18n();
  const [autostart, setAutostart] = useState<AutostartStatus | null>(null);
  const [autostartBusy, setAutostartBusy] = useState(false);

  useEffect(() => {
    void api
      .getAutostartStatus()
      .then(setAutostart)
      .catch(() => setAutostart({ installed: false, enabled: false }));
  }, []);

  const toggleAutostart = async () => {
    if (!autostart?.installed || autostartBusy) return;
    setAutostartBusy(true);
    try {
      const next = await api.setAutostartEnabled(!autostart.enabled);
      setAutostart(next);
    } catch (err) {
      onError(String(err));
    } finally {
      setAutostartBusy(false);
    }
  };

  return (
    <div className="ln-card divide-y divide-[var(--hc-border)]">
      <AppWindowMemoryRow
        config={config}
        sessions={sessions}
        appsByDevice={appsByDevice}
        onSetAppWindowSize={onSetAppWindowSize}
        onResetAppWindowSizes={onResetAppWindowSizes}
      />

      <div className="p-3.5 flex items-center justify-between">
        <span className="font-medium">{t('settings.autostart')}</span>
        {autostart?.installed ? (
          <Switch
            checked={autostart.enabled}
            disabled={autostartBusy}
            ariaLabel={t('settings.autostart')}
            onToggle={() => void toggleAutostart()}
          />
        ) : (
          <span className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('settings.serviceNotInstalled')}
          </span>
        )}
      </div>

      <div className="p-3.5 flex items-center justify-between">
        <span className="font-medium">{t('settings.daemonService')}</span>
        <button
          type="button"
          disabled={restartingDaemon}
          onClick={onRestartDaemon}
          className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
        >
          <RefreshCw size={12} className={restartingDaemon ? 'animate-spin' : ''} />
          <span>
            {restartingDaemon ? t('app.restartingDaemon') : t('app.restartDaemon')}
          </span>
        </button>
      </div>

      <div className="p-3.5 flex items-center justify-between">
        <span className="font-medium">{t('settings.wizard')}</span>
        <button
          type="button"
          onClick={onRerunWizard}
          className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
        >
          <RotateCcw size={12} />
          <span>{t('settings.rerunWizard')}</span>
        </button>
      </div>
    </div>
  );
}
