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
  type DeviceSession,
  type RelayStateDto,
  type SessionSummary,
} from '../lib/api';
import { useI18n } from '../lib/i18n';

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
  onSelectTab: (tab: NavTab) => void;
  session: SessionSummary;
  devices: DeviceSession[];
  onSelectDevice: (sessionId: number) => void;
  onAddDevice: () => void;
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  relayState: RelayStateDto;
  onSwitchAccount: (id: string) => void;
  onRefreshCert: (id: string) => void;
  onRemoveAccount: (id: string) => void;
  onOpenQrLogin: () => void;
  onQuickScan: () => void;
  onQuickMirror: () => void;
  onOpenRelay: () => void;
}

export function Sidebar({
  activeTab,
  onSelectTab,
  session,
  devices,
  onSelectDevice,
  onAddDevice,
  accounts,
  activeAccount,
  relayState,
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

  const relayLabel =
    relayState.app?.name ||
    (relayState.content && 'Browser' in relayState.content
      ? t('sidebar.relayBrowser')
      : relayState.content && 'Office' in relayState.content
        ? t('sidebar.relayOffice')
        : null);

  const linkBadge = formatLinkBadge(session.link_kind);

  return (
    <aside className="ln-sidebar w-[184px] shrink-0 flex flex-col px-2.5 py-2.5 relative">
      {/* Top workspace/account switcher row (authentic Linear chrome) */}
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
            disabled={!session.connected}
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
                  disabled={session.connected}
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

      {/* Collapsible Group: Device */}
      <div className="mt-4">
        <button
          type="button"
          onClick={() => setDeviceGroupOpen((v) => !v)}
          className="px-2 mb-1 text-[11px] font-medium flex items-center gap-1 hover:opacity-80"
          style={{ color: 'var(--hc-text-subtle)' }}
        >
          <span>{t('nav.group.device')}</span>
          <span className="text-[9px]">{deviceGroupOpen ? '▾' : '▸'}</span>
        </button>
        {deviceGroupOpen && (
          <div className="space-y-0.5">
            {session.connected ? (
              <>
                {devices.length > 1 ? (
                  <div className="space-y-0.5">
                    {devices.map((device) => (
                      <button
                        key={device.id}
                        type="button"
                        onClick={() => {
                          if (!device.selected) void onSelectDevice(device.id);
                        }}
                        className="ln-nav justify-between"
                        title={
                          device.device_name ||
                          device.session.peer_name ||
                          t('common.deviceFallback')
                        }
                      >
                        <span className="flex items-center gap-2 min-w-0">
                          <span
                            className="w-1.5 h-1.5 rounded-full shrink-0"
                            style={{
                              background: device.selected
                                ? 'var(--hc-success)'
                                : 'var(--hc-text-dim, var(--hc-border))',
                              opacity: device.selected ? 1 : 0.45,
                            }}
                          />
                          <span
                            className="truncate"
                            style={{
                              color: device.selected
                                ? 'var(--hc-text)'
                                : 'var(--hc-text-dim, var(--hc-text))',
                              opacity: device.selected ? 1 : 0.7,
                            }}
                          >
                            {device.device_name ||
                              device.session.peer_name ||
                              t('common.deviceFallback')}
                          </span>
                        </span>
                        {device.selected ? (
                          <Check size={12} className="shrink-0 opacity-70" />
                        ) : (
                          <span className="text-[10px] font-mono opacity-55 shrink-0">
                            {formatLinkBadge(device.session.link_kind)}
                          </span>
                        )}
                      </button>
                    ))}
                  </div>
                ) : (
                  <button
                    type="button"
                    onClick={() => onSelectTab('dashboard')}
                    className="ln-nav justify-between"
                  >
                    <span className="flex items-center gap-2 min-w-0">
                      <span
                        className="w-1.5 h-1.5 rounded-full shrink-0"
                        style={{ background: 'var(--hc-success)' }}
                      />
                      <span className="truncate" style={{ color: 'var(--hc-text)' }}>
                        {session.peer_name || t('common.deviceFallback')}
                      </span>
                    </span>
                    {linkBadge && (
                      <span className="text-[10px] font-mono opacity-55 shrink-0">
                        {linkBadge}
                      </span>
                    )}
                  </button>
                )}

                <button
                  type="button"
                  onClick={onAddDevice}
                  className="ln-nav opacity-65 hover:opacity-100"
                  title={t('sidebar.addDeviceHint')}
                >
                  <Plus size={13.5} strokeWidth={1.75} className="shrink-0" />
                  <span className="truncate">{t('sidebar.addDevice')}</span>
                </button>

                {relayLabel && (
                  <button
                    type="button"
                    onClick={onOpenRelay}
                    className="ln-nav"
                    title={t('sidebar.openRelayHint')}
                  >
                    <Globe size={13.5} strokeWidth={1.75} className="opacity-75 shrink-0" />
                    <span className="truncate">{relayLabel}</span>
                  </button>
                )}
              </>
            ) : (
              <button
                type="button"
                onClick={() => onSelectTab('dashboard')}
                className="ln-nav"
              >
                <span
                  className="w-1.5 h-1.5 rounded-full shrink-0"
                  style={{ background: 'var(--hc-text-subtle)' }}
                />
                <span>{t('common.notConnected')}</span>
              </button>
            )}
          </div>
        )}
      </div>

      {/* Collapsible Group: System */}
      <div className="mt-4">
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
