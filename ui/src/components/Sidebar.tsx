import { useEffect, useRef, useState } from 'react';
import {
  Camera,
  Check,
  ChevronDown,
  Clipboard,
  FileUp,
  Globe,
  Plus,
  RefreshCw,
  Search,
  Settings,
  Smartphone,
  SquareArrowOutUpRight,
  Terminal,
  Trash2,
  Zap,
} from 'lucide-react';
import {
  formatLinkBadge,
  type AccountSummary,
  type RelayStateDto,
  type SessionSummary,
} from '../lib/api';
import { useI18n } from '../lib/i18n';
import { DeviceIcon } from './DevicePicker';

export type NavTab =
  | 'dashboard'
  | 'apps'
  | 'files'
  | 'clipboard'
  | 'camera'
  | 'settings'
  | 'logs';

interface SidebarProps {
  activeTab: NavTab;
  dashboardMode: 'device' | 'connect';
  onSelectTab: (tab: NavTab) => void;
  sessions: SessionSummary[];
  selectedDeviceId: string | null;
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  relayByDevice: Record<string, RelayStateDto>;
  onSelectDevice: (deviceId: string) => void;
  onAddDevice: () => void;
  onSwitchAccount: (id: string) => void;
  onRefreshCert: (id: string) => void;
  onRemoveAccount: (id: string) => void;
  onOpenQrLogin: () => void;
  onQuickScan: () => void;
  onQuickMirror: () => void;
  onOpenRelay: (deviceId: string) => void;
}

export function Sidebar({
  activeTab,
  dashboardMode,
  onSelectTab,
  sessions,
  selectedDeviceId,
  accounts,
  activeAccount,
  relayByDevice,
  onSelectDevice,
  onAddDevice,
  onSwitchAccount,
  onRefreshCert,
  onRemoveAccount,
  onOpenQrLogin,
  onQuickScan,
  onQuickMirror,
  onOpenRelay,
}: SidebarProps) {
  const { t } = useI18n();
  const [menuOpen, setMenuOpen] = useState(false);
  const [deviceGroupOpen, setDeviceGroupOpen] = useState(true);
  const [systemGroupOpen, setSystemGroupOpen] = useState(true);
  const menuRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!menuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    };
    window.addEventListener('mousedown', onDown);
    return () => window.removeEventListener('mousedown', onDown);
  }, [menuOpen]);

  const primaryNav: Array<{ id: NavTab; label: string; icon: typeof Zap }> = [
    { id: 'dashboard', label: t('nav.dashboard'), icon: Zap },
    { id: 'apps', label: t('nav.apps'), icon: Smartphone },
    { id: 'files', label: t('nav.files'), icon: FileUp },
    { id: 'clipboard', label: t('nav.clipboard'), icon: Clipboard },
    { id: 'camera', label: t('nav.camera'), icon: Camera },
  ];

  const activeRelay = selectedDeviceId ? relayByDevice[selectedDeviceId] : undefined;
  const relayLabel =
    activeRelay?.app?.name ||
    (activeRelay?.content && 'Browser' in activeRelay.content
      ? t('sidebar.relayBrowser')
      : activeRelay?.content && 'Office' in activeRelay.content
        ? t('sidebar.relayOffice')
        : null);

  const activeAccountInUse = Boolean(
    activeAccount && sessions.some((s) => s.account_id === activeAccount.id),
  );

  return (
    <aside className="ln-sidebar w-[184px] shrink-0 flex flex-col px-2.5 py-2.5 relative">
      {/* Top workspace/account switcher row */}
      <div
        data-tauri-drag-region
        className="flex items-center justify-between gap-1 mb-2.5"
        ref={menuRef}
      >
        <button
          type="button"
          onClick={() => setMenuOpen((v) => !v)}
          className="flex items-center gap-1 px-1.5 py-1 rounded-[6px] min-w-0 transition hover:bg-[var(--hc-nav-hover)]"
        >
          <span className="text-[13px] font-semibold tracking-[-0.02em] whitespace-nowrap">
            HyperClix
          </span>
          <ChevronDown size={12} className="opacity-55 shrink-0" />
        </button>

        <div className="flex items-center gap-0.5 shrink-0">
          <button
            type="button"
            onClick={onQuickScan}
            className="ln-icon-btn"
            title={t('sidebar.scanNearby')}
          >
            <Search size={13.5} strokeWidth={1.75} />
          </button>
          <button
            type="button"
            onClick={onQuickMirror}
            disabled={!selectedDeviceId}
            className="ln-icon-btn disabled:opacity-35"
            title={t('sidebar.openDesktop')}
          >
            <SquareArrowOutUpRight size={13.5} strokeWidth={1.75} />
          </button>
        </div>

        {/* Account Switcher Dropdown */}
        {menuOpen && (
          <div className="ln-popover absolute left-2.5 top-10 z-50 w-[216px] p-1.5 text-xs">
            <div
              className="px-2 py-1 text-[11px]"
              style={{ color: 'var(--hc-text-subtle)' }}
            >
              {t('sidebar.profiles')}
            </div>

            {accounts.length === 0 ? (
              <div
                className="px-2 py-1.5 text-[11px]"
                style={{ color: 'var(--hc-text-muted)' }}
              >
                {t('sidebar.noAccounts')}
              </div>
            ) : (
              <div className="space-y-0.5 max-h-44 overflow-y-auto">
                {accounts.map((acc) => {
                  const isCurrent = activeAccount?.id === acc.id;
                  const tag = acc.device_type === 4 ? 'PC (4)' : `OTHER (${acc.device_type})`;
                  const regionTag = acc.region ? ` · ${acc.region.toUpperCase()}` : '';
                  return (
                    <button
                      key={acc.id}
                      type="button"
                      onClick={() => {
                        setMenuOpen(false);
                        onSwitchAccount(acc.id);
                      }}
                      data-active={isCurrent}
                      className="ln-nav justify-between"
                    >
                      <span className="truncate">
                        {acc.label || acc.user_id} · {tag}
                        {regionTag}
                      </span>
                      {isCurrent && (
                        <Check
                          size={12}
                          className="shrink-0"
                          style={{ color: 'var(--hc-primary)' }}
                        />
                      )}
                    </button>
                  );
                })}
              </div>
            )}

            <div className="my-1" style={{ borderTop: '1px solid var(--hc-border)' }} />

            <button
              type="button"
              onClick={() => {
                setMenuOpen(false);
                onOpenQrLogin();
              }}
              className="ln-nav"
            >
              <Plus size={13} className="opacity-80" />
              <span>{t('sidebar.addAccount')}</span>
            </button>

            {activeAccount && (
              <>
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    onRefreshCert(activeAccount.id);
                  }}
                  className="ln-nav"
                >
                  <RefreshCw size={13} className="opacity-80" />
                  <span>{t('sidebar.refreshCert')}</span>
                </button>
                <button
                  type="button"
                  disabled={activeAccountInUse}
                  onClick={() => {
                    setMenuOpen(false);
                    onRemoveAccount(activeAccount.id);
                  }}
                  className="ln-nav disabled:opacity-35"
                  style={{ color: 'var(--hc-danger)' }}
                >
                  <Trash2 size={13} />
                  <span>{t('sidebar.removeAccount')}</span>
                </button>
              </>
            )}
          </div>
        )}
      </div>

      {/* Primary Nav */}
      <nav className="space-y-0.5">
        {primaryNav.map((item) => {
          const Icon = item.icon;
          return (
            <button
              key={item.id}
              type="button"
              onClick={() => onSelectTab(item.id)}
              data-active={activeTab === item.id}
              className="ln-nav"
            >
              <Icon size={14} strokeWidth={1.75} className="opacity-80 shrink-0" />
              <span className="truncate">{item.label}</span>
            </button>
          );
        })}
      </nav>

      {/* Collapsible Group: Devices (native multi-device switcher + add button) */}
      <div className="mt-4 flex-1 min-h-0 flex flex-col">
        <div className="px-2 mb-1 flex items-center justify-between">
          <button
            type="button"
            onClick={() => setDeviceGroupOpen((v) => !v)}
            className="text-[11px] font-medium flex items-center gap-1 hover:opacity-80"
            style={{ color: 'var(--hc-text-subtle)' }}
          >
            <span>{t('nav.group.device')}</span>
            {sessions.length > 0 && (
              <span className="font-mono text-[10px] opacity-75">({sessions.length})</span>
            )}
            <span className="text-[9px]">{deviceGroupOpen ? '▾' : '▸'}</span>
          </button>
          <button
            type="button"
            onClick={onAddDevice}
            className="p-0.5 rounded hover:bg-[var(--hc-nav-hover)]"
            style={{ color: 'var(--hc-text-subtle)' }}
            title={t('sidebar.addDevice')}
          >
            <Plus size={12} />
          </button>
        </div>

        {deviceGroupOpen && (
          <div className="space-y-0.5 overflow-y-auto">
            {sessions.map((s) => {
              const isSelected = s.device_id === selectedDeviceId;
              const linkBadge = formatLinkBadge(s.link_kind);
              return (
                <button
                  key={s.device_id}
                  type="button"
                  onClick={() => {
                    onSelectDevice(s.device_id);
                    if (activeTab === 'dashboard' && dashboardMode === 'connect') {
                      onSelectTab('dashboard');
                    }
                  }}
                  data-active={isSelected && !(activeTab === 'dashboard' && dashboardMode === 'connect')}
                  className="ln-nav justify-between"
                >
                  <span className="flex items-center gap-1.5 min-w-0">
                    <span
                      className="w-1.5 h-1.5 rounded-full shrink-0"
                      style={{ background: 'var(--hc-success)' }}
                    />
                    <DeviceIcon
                      deviceType={s.device_type}
                      size={12.5}
                      className="opacity-70 shrink-0"
                    />
                    <span className="truncate" style={{ color: 'var(--hc-text)' }}>
                      {s.display_name || s.device_id}
                    </span>
                  </span>
                  {linkBadge && (
                    <span className="text-[10px] font-mono opacity-55 shrink-0">{linkBadge}</span>
                  )}
                </button>
              );
            })}

            {selectedDeviceId && relayLabel && (
              <button
                type="button"
                onClick={() => onOpenRelay(selectedDeviceId)}
                className="ln-nav"
                title={t('sidebar.openRelayHint')}
              >
                <Globe size={13.5} strokeWidth={1.75} className="opacity-75 shrink-0" />
                <span className="truncate">{relayLabel}</span>
              </button>
            )}

            <button
              type="button"
              onClick={onAddDevice}
              data-active={activeTab === 'dashboard' && dashboardMode === 'connect'}
              className="ln-nav"
            >
              <Plus size={13} strokeWidth={1.75} className="opacity-70 shrink-0" />
              <span className="truncate">{t('sidebar.addDevice')}</span>
            </button>
          </div>
        )}
      </div>

      {/* Collapsible Group: System */}
      <div className="mt-3 shrink-0">
        <button
          type="button"
          onClick={() => setSystemGroupOpen((v) => !v)}
          className="px-2 mb-1 text-[11px] font-medium flex items-center gap-1 hover:opacity-80"
          style={{ color: 'var(--hc-text-subtle)' }}
        >
          <span>{t('nav.group.system')}</span>
          <span className="text-[9px]">{systemGroupOpen ? '▾' : '▸'}</span>
        </button>
        {systemGroupOpen && (
          <div className="space-y-0.5">
            <button
              type="button"
              onClick={() => onSelectTab('settings')}
              data-active={activeTab === 'settings'}
              className="ln-nav"
            >
              <Settings size={14} strokeWidth={1.75} className="opacity-80 shrink-0" />
              <span>{t('nav.settings')}</span>
            </button>
            <button
              type="button"
              onClick={() => onSelectTab('logs')}
              data-active={activeTab === 'logs'}
              className="ln-nav"
            >
              <Terminal size={14} strokeWidth={1.75} className="opacity-80 shrink-0" />
              <span>{t('nav.logs')}</span>
            </button>
          </div>
        )}
      </div>
    </aside>
  );
}
