import { useMemo, useState } from 'react';
import { Check, ChevronDown, ChevronRight, Trash2 } from 'lucide-react';
import type { AppConfig, PhoneAppUiDto, SessionSummary } from '../../lib/api';
import { useI18n } from '../../lib/i18n';

interface AppWindowMemoryRowProps {
  config: AppConfig;
  sessions: Record<string, SessionSummary>;
  appsByDevice: Record<string, PhoneAppUiDto[]>;
  onSetAppWindowSize: (pkg: string, width: number | null, height: number | null) => void;
  onResetAppWindowSizes: () => void;
}

export function AppWindowMemoryRow({
  config,
  sessions,
  appsByDevice,
  onSetAppWindowSize,
  onResetAppWindowSizes,
}: AppWindowMemoryRowProps) {
  const { t } = useI18n();
  const [appSizesOpen, setAppSizesOpen] = useState(false);
  const [sizeDrafts, setSizeDrafts] = useState<Record<string, [string, string]>>({});

  const rememberedEntries = useMemo(
    () =>
      Object.entries(config.app_window_sizes || {}).sort(([a], [b]) => a.localeCompare(b)),
    [config.app_window_sizes],
  );
  const rememberedCount = rememberedEntries.length;

  const deviceNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const d of config.known_devices ?? []) {
      if (d.name) map.set(d.device_id, d.name);
    }
    for (const s of Object.values(sessions)) {
      if (s.display_name) map.set(s.device_id, s.display_name);
    }
    return map;
  }, [config.known_devices, sessions]);

  const appNameByPkg = useMemo(() => {
    const map = new Map<string, string>();
    for (const list of Object.values(appsByDevice)) {
      for (const app of list) {
        if (app.name) map.set(app.package, app.name);
      }
    }
    return map;
  }, [appsByDevice]);

  const clearDraft = (pkg: string) => {
    setSizeDrafts((prev) => {
      const next = { ...prev };
      delete next[pkg];
      return next;
    });
  };

  const commitAppSize = (pkg: string, savedW: number, savedH: number) => {
    const draft = sizeDrafts[pkg];
    if (!draft) return;
    const nextW = Math.round(Number(draft[0]));
    const nextH = Math.round(Number(draft[1]));
    clearDraft(pkg);
    if (!Number.isFinite(nextW) || !Number.isFinite(nextH) || nextW <= 0 || nextH <= 0) {
      return;
    }
    if (nextW !== savedW || nextH !== savedH) {
      onSetAppWindowSize(pkg, nextW, nextH);
    }
  };

  return (
    <div className="p-3.5 space-y-2.5">
      <div className="flex items-center justify-between gap-2">
        <button
          type="button"
          onClick={() => setAppSizesOpen((prev) => !prev)}
          className="flex items-center gap-1.5 text-left min-w-0"
        >
          {appSizesOpen ? (
            <ChevronDown size={13} style={{ color: 'var(--hc-text-subtle)' }} />
          ) : (
            <ChevronRight size={13} style={{ color: 'var(--hc-text-subtle)' }} />
          )}
          <span className="font-medium">{t('settings.appWindowMemory')}</span>
          <span className="text-[11px] tabular" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('settings.appCount', { count: rememberedCount })}
          </span>
        </button>
        <button
          type="button"
          disabled={rememberedCount === 0}
          onClick={onResetAppWindowSizes}
          className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
        >
          <Trash2 size={12} />
          <span>{t('common.reset')}</span>
        </button>
      </div>
      {appSizesOpen && (
        <div className="space-y-2 pt-1">
          {rememberedCount === 0 ? (
            <div
              className="ln-sub px-3 py-2 text-[11px]"
              style={{ color: 'var(--hc-text-subtle)' }}
            >
              {t('settings.appWindowMemoryEmpty')}
            </div>
          ) : (
            <>
              <div className="text-[11px]" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('settings.appWindowMemoryHint')}
              </div>
              <div
                className="rounded-[6px] divide-y divide-[var(--hc-border)] overflow-hidden"
                style={{ background: 'var(--hc-sub)', border: '1px solid var(--hc-border)' }}
              >
                {rememberedEntries.map(([entryKey, [w, h]]) => {
                  const sep = entryKey.indexOf(':');
                  const devId = sep > 0 ? entryKey.slice(0, sep) : null;
                  const rawPkg = sep > 0 ? entryKey.slice(sep + 1) : entryKey;
                  const devLabel = devId ? deviceNameById.get(devId) || devId : null;
                  const draft = sizeDrafts[entryKey];
                  const wVal = draft ? draft[0] : String(w);
                  const hVal = draft ? draft[1] : String(h);
                  const dirty = draft !== undefined && (wVal !== String(w) || hVal !== String(h));
                  const deviceAppName = devId
                    ? appsByDevice[devId]?.find((a) => a.package === rawPkg)?.name
                    : undefined;
                  const friendlyName = deviceAppName || appNameByPkg.get(rawPkg);
                  const pkg = entryKey;
                  return (
                    <div
                      key={pkg}
                      className="px-3 py-2 flex items-center justify-between gap-3"
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate font-medium text-[11.5px]">
                          {friendlyName || rawPkg}
                          {devLabel ? ` · ${devLabel}` : ''}
                        </div>
                        {(friendlyName || devLabel) && (
                          <div
                            className="truncate font-mono text-[10.5px]"
                            style={{ color: 'var(--hc-text-subtle)' }}
                          >
                            {rawPkg}
                          </div>
                        )}
                      </div>
                      <div className="flex items-center gap-1.5 shrink-0">
                        <input
                          type="number"
                          min={320}
                          max={4096}
                          step={2}
                          aria-label={t('settings.width')}
                          value={wVal}
                          onChange={(e) =>
                            setSizeDrafts((prev) => ({
                              ...prev,
                              [pkg]: [e.target.value, prev[pkg]?.[1] ?? String(h)],
                            }))
                          }
                          onKeyDown={(e) => {
                            if (e.key === 'Enter') commitAppSize(pkg, w, h);
                            if (e.key === 'Escape') clearDraft(pkg);
                          }}
                          className="ln-card w-16 px-1.5 py-1 text-[11px] font-mono tabular text-right outline-none"
                          style={{ color: 'var(--hc-text)' }}
                        />
                        <span
                          className="text-[11px]"
                          style={{ color: 'var(--hc-text-subtle)' }}
                        >
                          ×
                        </span>
                        <input
                          type="number"
                          min={320}
                          max={4096}
                          step={2}
                          aria-label={t('settings.height')}
                          value={hVal}
                          onChange={(e) =>
                            setSizeDrafts((prev) => ({
                              ...prev,
                              [pkg]: [prev[pkg]?.[0] ?? String(w), e.target.value],
                            }))
                          }
                          onKeyDown={(e) => {
                            if (e.key === 'Enter') commitAppSize(pkg, w, h);
                            if (e.key === 'Escape') clearDraft(pkg);
                          }}
                          className="ln-card w-16 px-1.5 py-1 text-[11px] font-mono tabular text-right outline-none"
                          style={{ color: 'var(--hc-text)' }}
                        />
                        {dirty && (
                          <button
                            type="button"
                            onClick={() => commitAppSize(pkg, w, h)}
                            className="ln-btn-primary px-1.5 py-1"
                            title={t('settings.saveSize')}
                          >
                            <Check size={12} />
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() => onSetAppWindowSize(pkg, null, null)}
                          className="ln-btn-sec px-1.5 py-1"
                          title={t('settings.removeAppSize')}
                        >
                          <Trash2 size={12} />
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
