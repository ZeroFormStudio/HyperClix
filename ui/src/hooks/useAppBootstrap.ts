import { useEffect } from 'react';
import { api, type LogEntryDto } from '../lib/api';
import { useI18n } from '../lib/i18n';
import { applyTheme } from '../lib/theme';
import { resolveLanInterface, useAppStore } from '../store/appStore';
import { useLiveStore } from '../store/liveStore';

export function useAppBootstrap() {
  const { setLanguagePref } = useI18n();
  const theme = useAppStore((s) => s.config?.theme);
  const amoledDark = useAppStore((s) => s.config?.amoled_dark ?? false);
  const language = useAppStore((s) => s.config?.language);
  const backgroundBlur = useAppStore((s) => s.config?.background_blur);
  const backgroundBlurSupported = useAppStore((s) => s.backgroundBlurSupported);
  const setBackgroundBlurSupported = useAppStore((s) => s.setBackgroundBlurSupported);
  const activeTab = useAppStore((s) => s.activeTab);
  const selectedDeviceId = useAppStore((s) => s.selectedDeviceId);
  const selectedConnected = useAppStore((s) =>
    Boolean(s.selectedDeviceId && s.sessions[s.selectedDeviceId]),
  );
  const appsAttempted = useAppStore((s) =>
    s.selectedDeviceId
      ? Boolean(
          s.appsAttemptedByDevice[s.selectedDeviceId] ||
            s.appsByDevice[s.selectedDeviceId] !== undefined,
        )
      : false,
  );
  const appsLoading = useAppStore((s) =>
    s.selectedDeviceId ? Boolean(s.appsLoadingByDevice[s.selectedDeviceId]) : false,
  );

  // Sync theme and language preference
  useEffect(() => {
    if (!theme) return;
    applyTheme(theme, amoledDark);
    setLanguagePref(language || 'auto');
    if (theme !== 'system') return;
    const mq = window.matchMedia('(prefers-color-scheme: light)');
    const onChange = () => applyTheme('system', amoledDark);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, [theme, amoledDark, language, setLanguagePref]);

  // Probe Wayland support once so the Settings switch disables itself on X11 / XWayland.
  useEffect(() => {
    let cancelled = false;
    void api
      .backgroundBlurSupported()
      .then((supported) => {
        if (!cancelled) setBackgroundBlurSupported(supported);
      })
      .catch((err) => {
        if (!cancelled) setBackgroundBlurSupported(false);
        console.error('[ui] background blur support probe failed:', err);
      });
    return () => {
      cancelled = true;
    };
  }, [setBackgroundBlurSupported]);

  // Apply the Wayland background blur switch and the matching translucent shell.
  useEffect(() => {
    if (backgroundBlur === undefined || backgroundBlurSupported === null) return;
    if (!backgroundBlurSupported) {
      document.documentElement.dataset.backgroundBlur = 'false';
      return;
    }
    let cancelled = false;
    document.documentElement.dataset.backgroundBlur = String(backgroundBlur);
    void api.setBackgroundBlur(backgroundBlur).catch((err) => {
      if (cancelled) return;
      document.documentElement.dataset.backgroundBlur = 'false';
      if (backgroundBlur) {
        setBackgroundBlurSupported(false);
      }
      console.error('[ui] background blur unavailable:', err);
    });
    return () => {
      cancelled = true;
    };
  }, [backgroundBlur, backgroundBlurSupported, setBackgroundBlurSupported]);

  // Bootstrap config + daemon state on mount
  useEffect(() => {
    let cancelled = false;
    const init = async () => {
      const app = useAppStore.getState();
      const live = useLiveStore.getState();
      try {
        const [cfg, dbg] = await Promise.all([
          api.getConfig(),
          api.isDebugMode().catch(() => false),
        ]);
        if (cancelled) return;
        app.setDebugMode(dbg);
        app.setConfig(cfg);

        const [{ list }, ifaces, wifis, verInfo, recentLogs, currentLevel] = await Promise.all([
          app.refreshAccounts(),
          api.listInterfaces(),
          api.listWifiInterfaces(),
          api.appVersionInfo().catch(() => null),
          api.getRecentLogs().catch(() => [] as LogEntryDto[]),
          api.getLogLevel().catch(() => 'info'),
        ]);
        if (cancelled) return;
        if (verInfo) app.setVersionInfo(verInfo);
        live.setLogLevel(currentLevel);
        live.prependRecentLogs(recentLogs);
        app.setInterfaces(ifaces);
        app.setWifiInterfaces(wifis);
        const matchedLan = resolveLanInterface(
          ifaces,
          cfg.preferred_lan_iface,
          cfg.preferred_lan_ip,
        );
        if (!cfg.preferred_lan_iface && matchedLan) {
          void app.patchConfig((cur) => ({
            ...cur,
            preferred_lan_iface: matchedLan.name,
            preferred_lan_ip: matchedLan.address,
          }));
        }
        await app.refreshLiveState();
        if (!cfg.onboarding_completed && list.length === 0) {
          app.setShowWizard(true);
        }
      } catch (err) {
        if (!cancelled) live.notify('error', String(err));
      }
    };
    void init();
    return () => {
      cancelled = true;
    };
  }, []);

  // Auto-load apps once per connected device when viewing Apps tab
  useEffect(() => {
    if (
      activeTab === 'apps' &&
      selectedDeviceId &&
      selectedConnected &&
      !appsAttempted &&
      !appsLoading
    ) {
      void useAppStore.getState().refreshApps(selectedDeviceId);
    }
  }, [activeTab, appsAttempted, appsLoading, selectedConnected, selectedDeviceId]);
}
