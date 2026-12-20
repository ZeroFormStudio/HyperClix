import { useEffect, useState } from 'react';
import {
  BellOff,
  Mic,
  MicOff,
  Pause,
  Phone,
  PhoneCall,
  PhoneOff,
  Play,
  Smartphone,
} from 'lucide-react';
import type { ActiveCallDto } from '../lib/api';
import { useAppStore } from '../store/appStore';
import { useI18n } from '../lib/i18n';

function formatDuration(connectedAtMs: number, nowMs: number): string {
  const secs = Math.max(0, Math.floor((nowMs - connectedAtMs) / 1000));
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return `${String(mins).padStart(2, '0')}:${String(rem).padStart(2, '0')}`;
}

function CallBannerCard({ call, nowMs }: { call: ActiveCallDto; nowMs: number }) {
  const { t } = useI18n();
  const {
    answerCall,
    rejectCall,
    hangupCall,
    holdCall,
    silenceCall,
    toggleCallMicMute,
    transferCallToPhone,
  } = useAppStore.getState();

  const isRinging = call.phase === 'ringing';
  const isHolding = call.phase === 'holding';
  const phaseLabel =
    call.phase === 'ringing'
      ? t('calling.incoming')
      : call.phase === 'dialing'
        ? t('calling.dialing')
        : call.phase === 'holding'
          ? t('calling.holding')
          : t('calling.active');
  const title = call.contact_name || call.number;
  const devId = call.device_id;

  return (
    <div
      className="w-80 ln-popover p-3.5 shadow-xl space-y-3"
      style={{ border: '1px solid var(--hc-border-strong)' }}
    >
      <div className="flex items-start justify-between gap-2.5">
        <div className="flex items-center gap-2.5 min-w-0">
          <div
            className="w-8 h-8 rounded-full flex items-center justify-center shrink-0"
            style={{
              background: isRinging ? 'var(--hc-success-bg)' : 'var(--hc-sub)',
              color: isRinging ? 'var(--hc-success)' : 'var(--hc-accent)',
            }}
          >
            {isRinging ? <PhoneCall size={15} /> : <Phone size={15} />}
          </div>
          <div className="min-w-0">
            <div className="text-[13px] font-medium truncate">{title}</div>
            <div
              className="text-[11px] flex items-center gap-1.5"
              style={{ color: 'var(--hc-text-muted)' }}
            >
              {call.contact_name && <span className="font-mono truncate">{call.number}</span>}
              <span>{phaseLabel}</span>
              {call.connected_at_ms !== null && (
                <span className="font-mono tabular">
                  · {formatDuration(call.connected_at_ms, nowMs)}
                </span>
              )}
            </div>
          </div>
        </div>
        {call.host_device_name && (
          <span className="text-[10px] shrink-0" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('calling.fromDevice', { device: call.host_device_name })}
          </span>
        )}
      </div>

      {isRinging ? (
        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => answerCall(devId)}
            className="flex-1 py-1.5 px-3 rounded-[6px] text-xs font-medium flex items-center justify-center gap-1.5 text-white"
            style={{ background: '#16a34a' }}
          >
            <Phone size={13} />
            <span>{t('calling.answer')}</span>
          </button>
          <button
            type="button"
            onClick={() => rejectCall(devId)}
            className="flex-1 py-1.5 px-3 rounded-[6px] text-xs font-medium flex items-center justify-center gap-1.5 text-white"
            style={{ background: '#dc2626' }}
          >
            <PhoneOff size={13} />
            <span>{t('calling.reject')}</span>
          </button>
          <button
            type="button"
            onClick={() => silenceCall(devId)}
            className="ln-btn-sec p-1.5"
            title={t('calling.silence')}
          >
            <BellOff size={13} />
          </button>
        </div>
      ) : (
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => toggleCallMicMute(devId)}
            className="ln-btn-sec flex-1 py-1.5 px-2 text-xs flex items-center justify-center gap-1"
            title={call.mic_muted ? t('calling.unmuteMic') : t('calling.muteMic')}
          >
            {call.mic_muted ? <MicOff size={13} /> : <Mic size={13} />}
            <span className="truncate">
              {call.mic_muted ? t('calling.unmuteMic') : t('calling.muteMic')}
            </span>
          </button>
          <button
            type="button"
            onClick={() => holdCall(devId, !isHolding)}
            className="ln-btn-sec py-1.5 px-2 text-xs flex items-center justify-center gap-1"
            title={isHolding ? t('calling.unhold') : t('calling.hold')}
          >
            {isHolding ? <Play size={13} /> : <Pause size={13} />}
          </button>
          <button
            type="button"
            onClick={() => transferCallToPhone(devId)}
            className="ln-btn-sec py-1.5 px-2 text-xs flex items-center justify-center gap-1"
            title={t('calling.transferToPhone')}
          >
            <Smartphone size={13} />
          </button>
          <button
            type="button"
            onClick={() => hangupCall(devId)}
            className="py-1.5 px-3 rounded-[6px] text-xs font-medium flex items-center justify-center gap-1 text-white"
            style={{ background: '#dc2626' }}
            title={t('calling.hangup')}
          >
            <PhoneOff size={13} />
            <span>{t('calling.hangup')}</span>
          </button>
        </div>
      )}
    </div>
  );
}

export function ActiveCallBanner() {
  const callsByDevice = useAppStore((s) => s.callsByDevice);
  const calls = Object.values(callsByDevice);
  const hasConnectedTimer = calls.some((c) => c.connected_at_ms !== null);

  const [nowMs, setNowMs] = useState(() => Date.now());
  useEffect(() => {
    if (!hasConnectedTimer) return;
    setNowMs(Date.now());
    const id = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [hasConnectedTimer]);

  if (calls.length === 0) return null;

  return (
    <div className="fixed top-4 right-4 z-50 flex flex-col gap-2">
      {calls.map((call) => (
        <CallBannerCard key={call.device_id} call={call} nowMs={nowMs} />
      ))}
    </div>
  );
}
