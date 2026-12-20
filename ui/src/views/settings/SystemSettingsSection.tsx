import { useEffect, useState } from 'react';
import { openUrl } from '@tauri-apps/plugin-opener';
import { ExternalLink, RefreshCw, RotateCcw } from 'lucide-react';
import {
  api,
  type AppConfig,
  type AppVersionInfo,
  type AutostartStatus,
  type PhoneAppUiDto,
  type SessionSummary,
  type UpdateCheckResult,
} from '../../lib/api';
import { useI18n } from '../../lib/i18n';
import { Switch } from '../../components/SettingToggleRow';
import { AppWindowMemoryRow } from './AppWindowMemoryRow';

interface SystemSettingsSectionProps {
  config: AppConfig;
  sessions: Record<string, SessionSummary>;
  appsByDevice: Record<string, PhoneAppUiDto[]>;
  versionInfo: AppVersionInfo | null;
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
  versionInfo,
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
  const [updateChecking, setUpdateChecking] = useState(false);
  const [updateResult, setUpdateResult] = useState<UpdateCheckResult | null>(null);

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

  const handleCheckUpdate = async () => {
    if (updateChecking) return;
    setUpdateChecking(true);
    try {
      const res = await api.checkAppUpdate();
      setUpdateResult(res);
    } catch (err) {
      onError(t('settings.updateCheckFailed', { error: String(err) }));
    } finally {
      setUpdateChecking(false);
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

      <div className="p-3.5 space-y-2">
        <div className="flex items-center justify-between gap-3">
          <div>
            <div className="font-medium">{t('settings.versionCard')}</div>
            {versionInfo && (
              <div
                className="text-[11px] font-mono tabular mt-0.5"
                style={{
                  color: versionInfo.version_mismatch
                    ? 'var(--hc-warning)'
                    : 'var(--hc-text-subtle)',
                }}
              >
                {t('settings.versionSummary', {
                  ui: versionInfo.ui_version,
                  daemon: versionInfo.daemon_version
                    ? `v${versionInfo.daemon_version}`
                    : t('settings.daemonUnknown'),
                })}
              </div>
            )}
          </div>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              disabled={restartingDaemon}
              onClick={onRestartDaemon}
              className="ln-btn-sec px-2.5 py-1.5 text-xs"
            >
              {restartingDaemon ? t('app.restartingDaemon') : t('app.restartDaemon')}
            </button>
            <button
              type="button"
              disabled={updateChecking}
              onClick={() => void handleCheckUpdate()}
              className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
            >
              <RefreshCw size={12} className={updateChecking ? 'animate-spin' : ''} />
              <span>
                {updateChecking ? t('settings.checkingUpdate') : t('settings.checkUpdate')}
              </span>
            </button>
          </div>
        </div>
        {updateResult && (
          <div className="ln-sub px-3 py-2 space-y-1.5 text-[11px]">
            <div
              className="flex items-center justify-between gap-3"
              style={{
                color: updateResult.has_update
                  ? 'var(--hc-text)'
                  : 'var(--hc-text-muted)',
              }}
            >
              <span>
                {updateResult.has_update && updateResult.latest_version
                  ? t('settings.updateAvailable', { version: updateResult.latest_version })
                  : updateResult.latest_version
                    ? t('settings.upToDate', { version: updateResult.current_version })
                    : t('settings.noReleaseYet', { version: updateResult.current_version })}
              </span>
              {updateResult.has_update && (
                <button
                  type="button"
                  onClick={() => void openUrl(updateResult.release_url)}
                  className="ln-btn-primary px-2.5 py-1 text-[11px] flex items-center gap-1 shrink-0"
                >
                  <span>{t('settings.openRelease')}</span>
                  <ExternalLink size={11} />
                </button>
              )}
            </div>
            {updateResult.has_update && updateResult.notes.trim() && (
              <div
                className="text-[10.5px] whitespace-pre-wrap line-clamp-4"
                style={{ color: 'var(--hc-text-subtle)' }}
              >
                {updateResult.notes.trim()}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
