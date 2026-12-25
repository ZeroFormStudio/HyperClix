import { useEffect, useState } from 'react';
import { Trash2 } from 'lucide-react';
import { api, type AppConfig } from '../../lib/api';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface MediaSettingsSectionProps {
  config: AppConfig;
  onPatchConfig: (updater: (cur: AppConfig) => AppConfig) => void;
  onResetViewerPositions: () => void;
}

export function MediaSettingsSection({
  config,
  onPatchConfig,
  onResetViewerPositions,
}: MediaSettingsSectionProps) {
  const { t } = useI18n();
  const [positionSupported, setPositionSupported] = useState<boolean | null>(null);

  useEffect(() => {
    let cancelled = false;
    void api
      .viewerPositionSupported()
      .then((ok) => {
        if (!cancelled) setPositionSupported(ok);
      })
      .catch(() => {
        if (!cancelled) setPositionSupported(true);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const toggle = (
    key:
      | 'auto_connect_on_startup'
      | 'auto_enable_relay'
      | 'auto_enable_clipboard'
      | 'auto_enable_calling'
      | 'auto_open_phone_mirror'
      | 'remember_viewer_position'
      | 'floating_viewer_window'
      | 'viewer_right_click_back'
      | 'hw_decode_enabled'
      | 'audio_enabled',
  ) => onPatchConfig((cur) => ({ ...cur, [key]: !cur[key] }));

  const savedPositionCount = Object.keys(config.viewer_window_positions || {}).length;

  return (
    <>
      {/* Automation */}
      <div className="ln-card divide-y divide-[var(--hc-border)]">
        <SettingToggleRow
          title={t('settings.autoConnectOnBoot')}
          description={t('settings.autoConnectOnBootHint')}
          checked={config.auto_connect_on_startup}
          onToggle={() => toggle('auto_connect_on_startup')}
        />
        <SettingToggleRow
          title={t('settings.autoRelay')}
          checked={config.auto_enable_relay}
          onToggle={() => toggle('auto_enable_relay')}
        />
        <SettingToggleRow
          title={t('settings.autoClipboard')}
          checked={config.auto_enable_clipboard}
          onToggle={() => toggle('auto_enable_clipboard')}
        />
        <SettingToggleRow
          title={t('calling.autoEnableTitle')}
          description={t('calling.autoEnableDesc')}
          checked={config.auto_enable_calling}
          onToggle={() => toggle('auto_enable_calling')}
        />
        <SettingToggleRow
          title={t('settings.autoMirror')}
          checked={config.auto_open_phone_mirror}
          onToggle={() => toggle('auto_open_phone_mirror')}
        />
        <div className="p-3.5 space-y-2">
          <SettingToggleRow
            className=""
            title={t('settings.rememberViewerPosition')}
            description={t('settings.rememberViewerPositionHint')}
            warning={
              positionSupported === false
                ? t('settings.rememberViewerPositionWaylandHint')
                : undefined
            }
            checked={config.remember_viewer_position}
            onToggle={() => toggle('remember_viewer_position')}
          />
          {savedPositionCount > 0 && (
            <div className="flex justify-end">
              <button
                type="button"
                onClick={onResetViewerPositions}
                className="ln-btn-sec px-2.5 py-1 text-[11px] flex items-center gap-1"
              >
                <Trash2 size={11} />
                <span>{t('settings.resetViewerPositions')}</span>
              </button>
            </div>
          )}
        </div>
        <SettingToggleRow
          title={t('settings.floatingViewerWindow')}
          description={t('settings.floatingViewerWindowHint')}
          checked={config.floating_viewer_window}
          onToggle={() => toggle('floating_viewer_window')}
        />
        <SettingToggleRow
          title={t('settings.rightClickBack')}
          checked={config.viewer_right_click_back}
          onToggle={() => toggle('viewer_right_click_back')}
        />
      </div>

      {/* Video & Audio */}
      <div className="ln-card divide-y divide-[var(--hc-border)]">
        <SettingToggleRow
          title={t('settings.hwDecode')}
          description={t('settings.hwDecodeHint')}
          checked={config.hw_decode_enabled}
          onToggle={() => toggle('hw_decode_enabled')}
        />
        <SettingToggleRow
          title={t('settings.audioPlayback')}
          checked={config.audio_enabled}
          onToggle={() => toggle('audio_enabled')}
        />
      </div>
    </>
  );
}
