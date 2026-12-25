import { useEffect, useMemo, useRef, useState } from 'react';
import { ArrowDown, Copy, FolderOpen, Search, Trash2 } from 'lucide-react';
import { api, type LogEntryDto } from '../lib/api';
import { Select } from '../components/Select';
import { WindowControls } from '../components/WindowControls';
import { useI18n } from '../lib/i18n';
import { runAction } from '../store/liveStore';

interface LogsViewProps {
  logs: LogEntryDto[];
  logLevel: string;
  onChangeLogLevel: (level: string) => void;
  onClear: () => void;
}

type LevelFilter = 'ALL' | 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE';
type SourceFilter = 'all' | 'daemon' | 'ui';

const LEVEL_FILTERS: readonly LevelFilter[] = ['ALL', 'ERROR', 'WARN', 'INFO', 'DEBUG', 'TRACE'];
const CAPTURE_LEVELS = ['error', 'warn', 'info', 'debug', 'trace'] as const;

function formatLogTime(tsMs: number, locale: string): string {
  const d = new Date(tsMs);
  const base = d.toLocaleTimeString(locale, { hour12: false });
  const ms = String(d.getMilliseconds()).padStart(3, '0');
  return `${base}.${ms}`;
}

function levelColor(level: string): string {
  switch (level) {
    case 'ERROR':
      return 'var(--hc-danger)';
    case 'WARN':
      return 'var(--hc-warning)';
    case 'INFO':
      return 'var(--hc-primary)';
    default:
      return 'var(--hc-text-subtle)';
  }
}

export function LogsView({ logs, logLevel, onChangeLogLevel, onClear }: LogsViewProps) {
  const { t, locale } = useI18n();
  const [levelFilter, setLevelFilter] = useState<LevelFilter>('ALL');
  const [sourceFilter, setSourceFilter] = useState<SourceFilter>('all');
  const [query, setQuery] = useState('');
  const [autoScroll, setAutoScroll] = useState(true);
  const scrollRef = useRef<HTMLDivElement>(null);

  const counts = useMemo(() => {
    let err = 0;
    let warn = 0;
    for (const l of logs) {
      if (l.level === 'ERROR') err += 1;
      else if (l.level === 'WARN') warn += 1;
    }
    return { err, warn };
  }, [logs]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return logs.filter((entry) => {
      if (levelFilter !== 'ALL' && entry.level !== levelFilter) return false;
      if (sourceFilter !== 'all' && entry.source !== sourceFilter) return false;
      if (
        q &&
        !entry.message.toLowerCase().includes(q) &&
        !entry.target.toLowerCase().includes(q)
      ) {
        return false;
      }
      return true;
    });
  }, [levelFilter, logs, query, sourceFilter]);

  useEffect(() => {
    if (!autoScroll) return;
    const el = scrollRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [autoScroll, filtered]);

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const nearBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 36;
    if (nearBottom !== autoScroll) {
      setAutoScroll(nearBottom);
    }
  };

  const scrollToBottom = () => {
    setAutoScroll(true);
    const el = scrollRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  };

  const handleCopy = () => {
    const text = filtered
      .map(
        (l) =>
          `${formatLogTime(l.ts_ms, locale)} [${l.level}] [${l.source}::${l.target}] ${l.message}`,
      )
      .join('\n');
    void navigator.clipboard.writeText(text);
  };

  const handleOpenLogsDir = async () => {
    await runAction(async () => {
      const dir = await api.getLogsDir();
      await api.openDir(dir);
    });
  };

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      {/* Header toolbar */}
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0 gap-2"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <div className="flex items-center gap-2.5 min-w-0">
          <span className="text-[13px] font-medium tracking-[-0.015em] shrink-0">
            {t('nav.logs')}
          </span>
          <span className="text-[11px] font-mono tabular truncate" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('logs.countSummary', { shown: filtered.length, total: logs.length })}
          </span>
        </div>
        <div className="flex items-center gap-1.5 shrink-0">
          <div className="flex items-center gap-1.5 text-[11px]" style={{ color: 'var(--hc-text-muted)' }}>
            <span>{t('logs.captureLevel')}</span>
            <Select
              size="sm"
              mono
              menuAlign="right"
              className="w-[82px]"
              value={logLevel}
              onChange={onChangeLogLevel}
              options={CAPTURE_LEVELS.map((lvl) => ({
                value: lvl,
                label: lvl.toUpperCase(),
              }))}
            />
          </div>
          <button
            type="button"
            onClick={handleCopy}
            disabled={filtered.length === 0}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
          >
            <Copy size={11.5} />
            <span>{t('common.copy')}</span>
          </button>
          <button
            type="button"
            onClick={() => void handleOpenLogsDir()}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
          >
            <FolderOpen size={11.5} />
            <span>{t('logs.openDir')}</span>
          </button>
          <button
            type="button"
            onClick={onClear}
            className="ln-btn-sec px-2.5 py-1 text-xs flex items-center gap-1"
          >
            <Trash2 size={11.5} />
            <span>{t('common.clear')}</span>
          </button>
          <WindowControls />
        </div>
      </div>

      {/* Filter bar */}
      <div
        className="px-4 py-2 flex flex-wrap items-center gap-2 shrink-0 text-[11px]"
        style={{ borderBottom: '1px solid var(--hc-border)', background: 'var(--hc-sub)' }}
      >
        <div
          className="inline-flex gap-0.5 p-0.5 rounded-[6px]"
          style={{ background: 'var(--hc-shell)', border: '1px solid var(--hc-border)' }}
        >
          {LEVEL_FILTERS.map((lvl) => {
            const active = levelFilter === lvl;
            const badge =
              lvl === 'ERROR' && counts.err > 0
                ? counts.err
                : lvl === 'WARN' && counts.warn > 0
                  ? counts.warn
                  : 0;
            return (
              <button
                key={lvl}
                type="button"
                onClick={() => setLevelFilter(lvl)}
                className="px-2 py-0.5 rounded-[4px] font-mono transition flex items-center gap-1"
                style={{
                  background: active ? 'var(--hc-nav-active)' : 'transparent',
                  color: active ? 'var(--hc-text)' : 'var(--hc-text-muted)',
                }}
              >
                <span>{lvl === 'ALL' ? t('logs.levelAll') : lvl}</span>
                {badge > 0 && (
                  <span className="tabular font-semibold" style={{ color: levelColor(lvl) }}>
                    {badge}
                  </span>
                )}
              </button>
            );
          })}
        </div>

        <div
          className="inline-flex gap-0.5 p-0.5 rounded-[6px]"
          style={{ background: 'var(--hc-shell)', border: '1px solid var(--hc-border)' }}
        >
          {(
            [
              ['all', t('logs.sourceAll')],
              ['daemon', t('logs.sourceDaemon')],
              ['ui', t('logs.sourceUi')],
            ] as const
          ).map(([src, label]) => (
            <button
              key={src}
              type="button"
              onClick={() => setSourceFilter(src)}
              className="px-2 py-0.5 rounded-[4px] transition"
              style={{
                background: sourceFilter === src ? 'var(--hc-nav-active)' : 'transparent',
                color: sourceFilter === src ? 'var(--hc-text)' : 'var(--hc-text-muted)',
              }}
            >
              {label}
            </button>
          ))}
        </div>

        <div
          className="flex-1 min-w-[160px] flex items-center gap-1.5 px-2.5 py-1 rounded-[6px]"
          style={{ background: 'var(--hc-shell)', border: '1px solid var(--hc-border)' }}
        >
          <Search size={12} style={{ color: 'var(--hc-text-subtle)' }} className="shrink-0" />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t('logs.searchPlaceholder')}
            className="bg-transparent outline-none w-full text-[11.5px]"
            style={{ color: 'var(--hc-text)' }}
          />
        </div>
      </div>

      {/* Chronological log viewport */}
      <div className="relative flex-1 min-h-0">
        <div
          ref={scrollRef}
          onScroll={handleScroll}
          className="h-full p-3.5 overflow-y-auto font-mono text-[11.5px] leading-relaxed selectable space-y-0.5"
        >
          {filtered.length === 0 ? (
            <div className="p-8 text-center" style={{ color: 'var(--hc-text-subtle)' }}>
              {logs.length === 0 ? t('logs.empty') : t('logs.noMatch')}
            </div>
          ) : (
            filtered.map((entry, idx) => (
              <div key={`${entry.ts_ms}-${idx}`} className="flex items-baseline gap-2 break-all">
                <span className="tabular shrink-0 text-[10.5px]" style={{ color: 'var(--hc-text-subtle)' }}>
                  {formatLogTime(entry.ts_ms, locale)}
                </span>
                <span
                  className="shrink-0 w-11 text-[10.5px] font-semibold"
                  style={{ color: levelColor(entry.level) }}
                >
                  {entry.level}
                </span>
                <span
                  className="shrink-0 max-w-[170px] truncate text-[10.5px]"
                  style={{ color: 'var(--hc-text-muted)' }}
                  title={`${entry.source}::${entry.target}`}
                >
                  {entry.source}::{entry.target}
                </span>
                <span
                  style={{
                    color:
                      entry.level === 'ERROR'
                        ? 'var(--hc-danger)'
                        : entry.level === 'WARN'
                          ? 'var(--hc-warning)'
                          : entry.level === 'DEBUG' || entry.level === 'TRACE'
                            ? 'var(--hc-text-muted)'
                            : 'var(--hc-text)',
                  }}
                >
                  {entry.message}
                </span>
              </div>
            ))
          )}
        </div>

        {!autoScroll && filtered.length > 0 && (
          <button
            type="button"
            onClick={scrollToBottom}
            className="ln-popover absolute bottom-3 right-4 px-2.5 py-1 text-[11px] flex items-center gap-1 cursor-pointer"
            style={{ color: 'var(--hc-text)' }}
          >
            <ArrowDown size={12} />
            <span>{t('logs.scrollToBottom')}</span>
          </button>
        )}
      </div>
    </section>
  );
}
