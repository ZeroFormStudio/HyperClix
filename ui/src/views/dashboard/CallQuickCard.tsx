import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface CallQuickCardProps {
  callingEnabled: boolean;
  onToggleCalling: (enabled: boolean) => void;
}

export function CallQuickCard({ callingEnabled, onToggleCalling }: CallQuickCardProps) {
  const { t } = useI18n();

  return (
    <div className="ln-card p-4">
      <SettingToggleRow
        className=""
        titleClassName="text-xs font-medium"
        title={t('calling.title')}
        description={callingEnabled ? t('calling.enabled') : t('calling.disabled')}
        checked={callingEnabled}
        onToggle={() => onToggleCalling(!callingEnabled)}
      />
    </div>
  );
}
