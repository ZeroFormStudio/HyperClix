import { useState, type FormEvent } from 'react';
import { Phone } from 'lucide-react';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface CallQuickCardProps {
  callingEnabled: boolean;
  hasActiveCall: boolean;
  onToggleCalling: (enabled: boolean) => void;
  onDial: (number: string) => Promise<void>;
}

export function CallQuickCard({
  callingEnabled,
  hasActiveCall,
  onToggleCalling,
  onDial,
}: CallQuickCardProps) {
  const { t } = useI18n();
  const [number, setNumber] = useState('');
  const [dialing, setDialing] = useState(false);

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const cleaned = number.trim();
    if (!cleaned || dialing || !callingEnabled || hasActiveCall) return;
    setDialing(true);
    try {
      await onDial(cleaned);
      setNumber('');
    } finally {
      setDialing(false);
    }
  };

  return (
    <div className="ln-card p-4 flex items-center justify-between gap-4">
      <div className="min-w-0">
        <SettingToggleRow
          className=""
          titleClassName="text-xs font-medium"
          title={t('calling.title')}
          description={callingEnabled ? t('calling.enabled') : t('calling.disabled')}
          checked={callingEnabled}
          onToggle={() => onToggleCalling(!callingEnabled)}
        />
      </div>

      <form onSubmit={(e) => void handleSubmit(e)} className="flex items-center gap-2 shrink-0">
        <input
          type="tel"
          value={number}
          onChange={(e) => setNumber(e.target.value)}
          disabled={!callingEnabled || hasActiveCall || dialing}
          placeholder={t('calling.dialPlaceholder')}
          className="ln-input w-48 px-2.5 py-1.5 text-xs font-mono"
        />
        <button
          type="submit"
          disabled={!callingEnabled || hasActiveCall || dialing || !number.trim()}
          className="ln-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5 disabled:opacity-40"
        >
          <Phone size={12} />
          <span>{t('calling.dialAction')}</span>
        </button>
      </form>
    </div>
  );
}
