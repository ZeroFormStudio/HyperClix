import { useEffect, useState } from 'react';
import { Camera } from 'lucide-react';
import type { AppConfig, SessionSummary } from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { SettingToggleRow } from '../components/SettingToggleRow';
import { DevicePicker } from '../components/DevicePicker';
import { useI18n } from '../lib/i18n';

interface CameraViewProps {
  sessions: SessionSummary[];
  selectedSession: SessionSummary | null;
  onSelectDevice: (deviceId: string) => void;
  config: AppConfig;
  onPatchConfig: (updater: (cur: AppConfig) => AppConfig) => void;
  onOpenCamera: (
    cameraId: number,
    width: number,
    height: number,
    virtualCameraName?: string,
  ) => void;
}

export function CameraView({
  sessions,
  selectedSession,
  onSelectDevice,
  config,
  onPatchConfig,
  onOpenCamera,
}: CameraViewProps) {
  const { t } = useI18n();
  const [cameraId, setCameraId] = useState(0);
  const [resolution, setResolution] = useState<'720p' | '1080p'>('720p');
  const [cameraNameDraft, setCameraNameDraft] = useState(config.virtual_camera_name);

  useEffect(() => {
    setCameraNameDraft(config.virtual_camera_name);
  }, [config.virtual_camera_name]);

  const commitCameraName = () => {
    const trimmed = cameraNameDraft.trim() || 'HyperClix Camera';
    if (trimmed !== config.virtual_camera_name) {
      onPatchConfig((cur) => ({ ...cur, virtual_camera_name: trimmed }));
    }
    return trimmed;
  };

  const [width, height] = resolution === '1080p' ? [1920, 1080] : [1280, 720];
  const connected = selectedSession !== null;
  const previewNodeName = selectedSession
    ? `${cameraNameDraft.trim() || 'HyperClix Camera'} (${selectedSession.display_name || selectedSession.device_id})`
    : cameraNameDraft.trim() || 'HyperClix Camera';

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between gap-3 shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-3 min-w-0">
          <span className="text-[13px] font-medium tracking-[-0.015em] shrink-0">
            {t('nav.camera')}
          </span>
          <DevicePicker
            sessions={sessions}
            selectedDeviceId={selectedSession?.device_id ?? null}
            onSelect={onSelectDevice}
          />
        </div>
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            disabled={!connected}
            onClick={() => {
              const name = commitCameraName();
              onOpenCamera(cameraId, width, height, name);
            }}
            className="ln-btn-primary px-3 py-1 text-xs flex items-center gap-1.5"
          >
            <Camera size={12.5} />
            <span>{t('camera.openPreview')}</span>
          </button>
          <WindowControls />
        </div>
      </div>

      <div className="p-6 flex-1 overflow-y-auto space-y-3 text-xs">
        <div className="ln-card p-4 flex items-center justify-between">
          <span className="font-medium">{t('camera.lens')}</span>
          <div
            className="inline-flex gap-1 p-0.5 rounded-[6px]"
            style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
          >
            {[
              [0, t('camera.rear')],
              [1, t('camera.front')],
            ].map(([id, label]) => (
              <button
                key={String(id)}
                type="button"
                onClick={() => setCameraId(id as number)}
                className="px-3 py-1 rounded-[5px] text-xs font-medium"
                style={{
                  background: cameraId === id ? 'var(--hc-nav-active)' : 'transparent',
                  color: cameraId === id ? 'var(--hc-text)' : 'var(--hc-text-muted)',
                }}
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        <div className="ln-card p-4 flex items-center justify-between">
          <span className="font-medium">{t('camera.resolution')}</span>
          <div
            className="inline-flex gap-1 p-0.5 rounded-[6px]"
            style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
          >
            {(
              [
                ['720p', '1280 × 720'],
                ['1080p', '1920 × 1080'],
              ] as const
            ).map(([val, label]) => (
              <button
                key={val}
                type="button"
                onClick={() => setResolution(val)}
                className="px-3 py-1 rounded-[5px] text-xs font-mono font-medium"
                style={{
                  background: resolution === val ? 'var(--hc-nav-active)' : 'transparent',
                  color: resolution === val ? 'var(--hc-text)' : 'var(--hc-text-muted)',
                }}
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        <div className="ln-card p-4 space-y-3">
          <SettingToggleRow
            className=""
            title={t('camera.virtualCameraToggle')}
            checked={config.virtual_camera_enabled}
            onToggle={() =>
              onPatchConfig((cur) => ({
                ...cur,
                virtual_camera_enabled: !cur.virtual_camera_enabled,
              }))
            }
          />
          {config.virtual_camera_enabled && (
            <div className="space-y-1.5">
              <div className="flex items-center gap-2">
                <span className="text-[11px] shrink-0" style={{ color: 'var(--hc-text-subtle)' }}>
                  {t('camera.virtualCameraName')}
                </span>
                <input
                  value={cameraNameDraft}
                  onChange={(e) => setCameraNameDraft(e.target.value)}
                  onBlur={commitCameraName}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.currentTarget.blur();
                    }
                  }}
                  placeholder="HyperClix Camera"
                  className="ln-sub flex-1 px-2.5 py-1.5 text-xs outline-none"
                  style={{ color: 'var(--hc-text)' }}
                />
              </div>
              <div className="text-[11px] font-mono truncate" style={{ color: 'var(--hc-text-subtle)' }}>
                PipeWire: {previewNodeName}
              </div>
            </div>
          )}
        </div>
      </div>
    </section>
  );
}
