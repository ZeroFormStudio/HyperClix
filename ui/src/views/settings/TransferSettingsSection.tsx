import { useEffect, useState } from 'react';
import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { FolderOpen } from 'lucide-react';
import type { AppConfig, InterfaceDto } from '../../lib/api';
import { Select } from '../../components/Select';
import { SettingToggleRow } from '../../components/SettingToggleRow';
import { useI18n } from '../../lib/i18n';

interface TransferSettingsSectionProps {
  config: AppConfig;
  receivedDir: string;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  selectedLanIp: string;
  selectedWifi: string;
  onSelectLanIp: (ip: string) => void;
  onSelectWifi: (iface: string) => void;
  onPatchConfig: (updater: (cur: AppConfig) => AppConfig) => void;
}

export function TransferSettingsSection({
  config,
  receivedDir,
  interfaces,
  wifiInterfaces,
  selectedLanIp,
  selectedWifi,
  onSelectLanIp,
  onSelectWifi,
  onPatchConfig,
}: TransferSettingsSectionProps) {
  const { t } = useI18n();
  const [receivedDirDraft, setReceivedDirDraft] = useState(config.received_dir || receivedDir);

  useEffect(() => {
    setReceivedDirDraft(config.received_dir || receivedDir);
  }, [config.received_dir, receivedDir]);

  const commitReceivedDir = () => {
    const trimmed = receivedDirDraft.trim();
    const displayed = (config.received_dir || receivedDir).trim();
    if (trimmed === displayed) return;
    if (trimmed !== config.received_dir) {
      onPatchConfig((cur) => ({ ...cur, received_dir: trimmed }));
    }
  };

  const pickDir = async () => {
    const picked = await openDialog({ directory: true, multiple: false });
    if (typeof picked === 'string') {
      setReceivedDirDraft(picked);
      onPatchConfig((cur) => ({ ...cur, received_dir: picked }));
    }
  };

  return (
    <>
      {/* Received Dir & Flat Save */}
      <div className="ln-card divide-y divide-[var(--hc-border)]">
        <div className="p-3.5 space-y-2">
          <div className="flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('settings.receivedDir')}</div>
              <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('settings.receivedDirHint')}
              </div>
            </div>
            <div className="flex items-center gap-1.5 flex-1 max-w-sm">
              <input
                value={receivedDirDraft}
                onChange={(e) => setReceivedDirDraft(e.target.value)}
                onBlur={commitReceivedDir}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') e.currentTarget.blur();
                }}
                placeholder="~/Downloads/HyperClix"
                className="ln-sub flex-1 px-2.5 py-1.5 text-xs font-mono outline-none min-w-0"
                style={{ color: 'var(--hc-text)' }}
              />
              <button
                type="button"
                onClick={() => void pickDir()}
                className="ln-btn-sec px-2 py-1.5"
                title={t('common.chooseDir')}
              >
                <FolderOpen size={13} />
              </button>
            </div>
          </div>
          {receivedDir &&
            config.received_dir &&
            config.received_dir !== receivedDir && (
              <div
                className="text-[11px] font-mono truncate"
                style={{ color: 'var(--hc-text-subtle)' }}
                title={receivedDir}
              >
                {t('settings.receivedDirResolved', { path: receivedDir })}
              </div>
            )}
        </div>

        <SettingToggleRow
          title={t('settings.receivedFlat')}
          description={t('settings.receivedFlatHint')}
          checked={config.received_flat}
          onToggle={() =>
            onPatchConfig((cur) => ({ ...cur, received_flat: !cur.received_flat }))
          }
        />

        <SettingToggleRow
          title={t('settings.notifyOnReceive')}
          description={t('settings.notifyOnReceiveHint')}
          checked={config.notify_on_receive}
          onToggle={() =>
            onPatchConfig((cur) => ({ ...cur, notify_on_receive: !cur.notify_on_receive }))
          }
        />
      </div>

      {/* Network Interfaces */}
      <div className="ln-card p-3.5 grid grid-cols-2 gap-3">
        <div>
          <div className="text-[11px] mb-1.5" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('settings.lanNic')}
          </div>
          <Select
            mono
            className="w-full"
            value={selectedLanIp}
            onChange={onSelectLanIp}
            placeholder={t('settings.noLanNic')}
            options={interfaces.map((iface) => ({
              value: iface.address,
              label: `${iface.name} · ${iface.address}`,
            }))}
          />
        </div>
        <div>
          <div className="text-[11px] mb-1.5" style={{ color: 'var(--hc-text-subtle)' }}>
            {t('settings.wifiNic')}
          </div>
          <Select
            mono
            className="w-full"
            value={selectedWifi}
            onChange={onSelectWifi}
            placeholder={t('dashboard.noWifiIface')}
            options={wifiInterfaces.map((iface) => ({ value: iface, label: iface }))}
          />
        </div>
      </div>
    </>
  );
}
