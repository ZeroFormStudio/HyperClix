import { useCallback, useEffect, useRef, useState } from 'react';
import { ArrowRight } from 'lucide-react';
import {
  api,
  type AccountSummary,
  type AppConfig,
  type FullEnvCheck,
  type InterfaceDto,
} from '../lib/api';
import { WindowControls } from '../components/WindowControls';
import { useI18n } from '../lib/i18n';
import { resolveLanInterface } from '../store/appStore';
import { StepIndicator } from './onboarding/StepIndicator';
import { PreferencesStep } from './onboarding/PreferencesStep';
import { AccountStep } from './onboarding/AccountStep';
import { EnvCheckStep } from './onboarding/EnvCheckStep';
import { AutomationStep } from './onboarding/AutomationStep';

interface OnboardingWizardProps {
  config: AppConfig;
  accounts: AccountSummary[];
  activeAccount: AccountSummary | null;
  interfaces: InterfaceDto[];
  wifiInterfaces: string[];
  onPatchConfig: (updater: (cur: AppConfig) => AppConfig) => Promise<void>;
  onComplete: () => Promise<void>;
  onError: (msg: string) => void;
}

export function OnboardingWizard({
  config,
  accounts,
  activeAccount,
  interfaces,
  wifiInterfaces,
  onPatchConfig,
  onComplete,
  onError,
}: OnboardingWizardProps) {
  const { t } = useI18n();
  const [step, setStep] = useState(1);
  const [deviceName, setDeviceName] = useState(config.device_name);
  const [receivedDir, setReceivedDir] = useState(config.received_dir);
  const [theme, setTheme] = useState<AppConfig['theme']>(config.theme);
  const [lanIp, setLanIp] = useState(
    () =>
      resolveLanInterface(interfaces, config.preferred_lan_iface, config.preferred_lan_ip)
        ?.address ?? '',
  );
  const [wifiIface, setWifiIface] = useState(
    config.preferred_wifi_iface && wifiInterfaces.includes(config.preferred_wifi_iface)
      ? config.preferred_wifi_iface
      : wifiInterfaces[0] ?? '',
  );
  const [envCheck, setEnvCheck] = useState<FullEnvCheck | null>(null);
  const [envSettled, setEnvSettled] = useState(false);
  const [envLoading, setEnvLoading] = useState(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runEnvCheck = async () => {
    setEnvLoading(true);
    try {
      const res = await api.checkEnvironment();
      if (!mountedRef.current) return;
      setEnvCheck(res);
    } catch (err) {
      if (!mountedRef.current) return;
      onError(String(err));
    } finally {
      if (mountedRef.current) {
        setEnvLoading(false);
        setEnvSettled(true);
      }
    }
  };

  useEffect(() => {
    let cancelled = false;
    if (!config.received_dir) {
      void api
        .getReceivedDir()
        .then((dir) => {
          if (!cancelled) setReceivedDir(dir);
        })
        .catch(() => {});
    }
    // Probe hardware Wi-Fi concurrency immediately on wizard open so Step 2 picks the safe profile.
    void runEnvCheck();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const advanceToEnvCheck = useCallback(() => setStep(3), []);

  useEffect(() => {
    if (step === 3 && !envCheck && !envLoading) {
      void runEnvCheck();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [step]);

  useEffect(() => {
    if (!lanIp && interfaces.length > 0) {
      const matched = resolveLanInterface(
        interfaces,
        config.preferred_lan_iface,
        config.preferred_lan_ip,
      );
      if (matched) setLanIp(matched.address);
    }
  }, [config.preferred_lan_iface, config.preferred_lan_ip, interfaces, lanIp]);

  useEffect(() => {
    if (!wifiIface && wifiInterfaces.length > 0) {
      setWifiIface(wifiInterfaces[0]);
    }
  }, [wifiIface, wifiInterfaces]);

  const persistStep1 = async () => {
    const matchedIface = interfaces.find((i) => i.address === lanIp)?.name ?? '';
    await onPatchConfig((cur) => ({
      ...cur,
      device_name: deviceName.trim() || 'Linux PC',
      received_dir: receivedDir.trim(),
      preferred_lan_iface: matchedIface,
      preferred_lan_ip: lanIp,
      preferred_wifi_iface: wifiIface,
      theme,
    }));
  };

  const handleNext = async () => {
    if (step === 1) {
      await persistStep1();
    }
    if (step < 4) {
      setStep(step + 1);
    } else {
      await onComplete();
    }
  };

  return (
    <div className="h-full w-full p-2 flex" style={{ background: 'var(--hc-shell)' }}>
      <div className="ln-inset !m-0 flex-1 flex flex-col">
        {/* Titlebar */}
        <div
          data-tauri-drag-region
          className="h-[42px] px-5 flex items-center justify-between shrink-0"
          style={{ borderBottom: '1px solid var(--hc-border)' }}
        >
          <span className="text-[13px] font-semibold tracking-[-0.02em]">HyperClix</span>
          <WindowControls />
        </div>

        <StepIndicator
          step={step}
          onSelectStep={(num) => {
            if (step === 1 && num !== 1) void persistStep1();
            setStep(num);
          }}
        />

        {/* Body */}
        <div className="flex-1 px-10 py-6 max-w-[660px] w-full mx-auto flex flex-col justify-center">
          {step === 1 && (
            <PreferencesStep
              deviceName={deviceName}
              onDeviceNameChange={setDeviceName}
              receivedDir={receivedDir}
              onReceivedDirChange={setReceivedDir}
              lanIp={lanIp}
              onLanIpChange={setLanIp}
              interfaces={interfaces}
              wifiIface={wifiIface}
              onWifiIfaceChange={setWifiIface}
              wifiInterfaces={wifiInterfaces}
              theme={theme}
              onThemeChange={(val) => {
                setTheme(val);
                void onPatchConfig((cur) => ({ ...cur, theme: val }));
              }}
              language={config.language}
              onLanguageChange={(val) =>
                void onPatchConfig((cur) => ({ ...cur, language: val }))
              }
            />
          )}

          {step === 2 && (
            <AccountStep
              accounts={accounts}
              activeAccount={activeAccount}
              envCheck={envCheck}
              envSettled={envSettled}
              envLoading={envLoading}
              onRunEnvCheck={runEnvCheck}
              onError={onError}
              onAutoAdvance={advanceToEnvCheck}
            />
          )}

          {step === 3 && (
            <EnvCheckStep
              envCheck={envCheck}
              envLoading={envLoading}
              onRecheck={() => void runEnvCheck()}
            />
          )}

          {step === 4 && <AutomationStep config={config} onPatchConfig={onPatchConfig} />}
        </div>

        {/* Footer */}
        <div
          className="px-6 py-3 flex items-center justify-between shrink-0"
          style={{ borderTop: '1px solid var(--hc-border)' }}
        >
          <button
            type="button"
            onClick={() => (step > 1 ? setStep(step - 1) : void onComplete())}
            className="ln-btn-sec px-3.5 py-1.5 text-xs"
          >
            {step > 1 ? t('wizard.prev') : t('wizard.skip')}
          </button>

          <button
            type="button"
            onClick={() => void handleNext()}
            className="ln-btn-primary px-4 py-1.5 text-xs flex items-center gap-1.5"
          >
            <span>{step < 4 ? t('wizard.next') : t('wizard.finish')}</span>
            <ArrowRight size={13} />
          </button>
        </div>
      </div>
    </div>
  );
}
