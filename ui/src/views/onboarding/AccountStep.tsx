import { Check } from 'lucide-react';
import { formatDeviceProfile, type AccountSummary, type FullEnvCheck } from '../../lib/api';
import { QrLoginPanel } from '../../components/QrLoginPanel';
import { useI18n } from '../../lib/i18n';

interface AccountStepProps {
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  envCheck: FullEnvCheck | null;
  envSettled: boolean;
  envLoading: boolean;
  onRunEnvCheck: () => Promise<void>;
  onError: (msg: string) => void;
  onAutoAdvance: () => void;
}

export function AccountStep({
  accounts,
  activeAccount,
  envCheck,
  envSettled,
  envLoading,
  onRunEnvCheck,
  onError,
  onAutoAdvance,
}: AccountStepProps) {
  const { t } = useI18n();

  return (
    <div className="flex flex-col items-center gap-4 text-xs">
      {activeAccount ? (
        <div className="ln-card p-5 w-full max-w-sm flex flex-col items-center gap-3 text-center">
          <span
            className="w-8 h-8 rounded-full flex items-center justify-center"
            style={{
              background: 'var(--hc-success-bg)',
              color: 'var(--hc-success)',
            }}
          >
            <Check size={15} />
          </span>
          <div className="text-[13px] font-medium">
            {t('wizard.accountLoaded', {
              name: activeAccount.label || activeAccount.user_id,
            })}
          </div>
          <div
            className="text-[11px] font-mono"
            style={{ color: 'var(--hc-text-muted)' }}
          >
            {formatDeviceProfile(activeAccount.device_type)}
            {accounts.length > 1
              ? ` · ${t('wizard.profileCount', { count: accounts.length })}`
              : ''}
          </div>
        </div>
      ) : (
        <QrLoginPanel
          active
          envCheck={envCheck}
          envSettled={envSettled}
          compact
          pcDisabledHint={t('wizard.pcSingleManagedHint')}
          onBeforeRefresh={() => {
            if (!envCheck && !envLoading) {
              void onRunEnvCheck();
            }
          }}
          onError={onError}
          onSuccess={onAutoAdvance}
        />
      )}
    </div>
  );
}
