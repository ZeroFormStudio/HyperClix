import type { AppConfig } from '../../lib/api';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface MediaSettingsSectionProps {
  config: AppConfig;
  onSaveConfig: (next: AppConfig) => void;
}

export function MediaSettingsSection({
  config,
  onSaveConfig,
}: MediaSettingsSectionProps) {
  const { t } = useI18n();
  const toggle = (
    key:
      | 'auto_connect_on_boot'
      | 'auto_enable_relay'
      | 'auto_enable_clipboard'
      | 'auto_enable_calling'
      | 'auto_open_phone_mirror'
      | 'viewer_right_click_back'
      | 'hw_decode_enabled'
      | 'audio_enabled',
  ) => onSaveConfig({ ...config, [key]: !config[key] });

  return (
    <>
      {/* Automation */}
      <div className="ln-card divide-y divide-[var(--hc-border)]">
        <SettingToggleRow
          title={t('settings.autoConnectOnBoot')}
          description={t('settings.autoConnectOnBootHint')}
          checked={config.auto_connect_on_boot}
          onToggle={() => toggle('auto_connect_on_boot')}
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
