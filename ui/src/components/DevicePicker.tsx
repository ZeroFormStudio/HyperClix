import { Smartphone, Tablet } from 'lucide-react';
import { formatLinkBadge, type SessionSummary } from '../lib/api';

interface DevicePickerProps {
  sessions: SessionSummary[];
  selectedDeviceId: string | null;
  onSelect: (deviceId: string) => void;
}

export function DeviceIcon({
  deviceType,
  size = 13,
  className = '',
}: {
  deviceType: number;
  size?: number;
  className?: string;
}) {
  return deviceType === 3 ? (
    <Tablet size={size} strokeWidth={1.75} className={className} />
  ) : (
    <Smartphone size={size} strokeWidth={1.75} className={className} />
  );
}

export function DevicePicker({ sessions, selectedDeviceId, onSelect }: DevicePickerProps) {
  if (sessions.length === 0) return null;

  return (
    <div
      className="inline-flex items-center gap-1 p-0.5 rounded-[6px] max-w-[360px] overflow-x-auto"
      style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
    >
      {sessions.map((s) => {
        const active = s.device_id === selectedDeviceId;
        const badge = formatLinkBadge(s.link_kind);
        return (
          <button
            key={s.device_id}
            type="button"
            onClick={() => onSelect(s.device_id)}
            className="px-2 py-0.5 rounded-[5px] text-[11px] font-medium flex items-center gap-1.5 transition shrink-0"
            style={{
              background: active ? 'var(--hc-nav-active)' : 'transparent',
              color: active ? 'var(--hc-text)' : 'var(--hc-text-muted)',
            }}
          >
            <DeviceIcon deviceType={s.device_type} size={11.5} className="opacity-75 shrink-0" />
            <span className="max-w-[110px] truncate">{s.display_name || s.device_id}</span>
            {badge && <span className="text-[9.5px] font-mono opacity-55">{badge}</span>}
          </button>
        );
      })}
    </div>
  );
}
