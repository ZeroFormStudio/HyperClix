import { useEffect } from 'react';
import { api, type LogEntryDto } from '../lib/api';
import { useI18n } from '../lib/i18n';
import { applyTheme } from '../lib/theme';
import { resolveLanInterface, useAppStore } from '../store/appStore';
import { useLiveStore } from '../store/liveStore';

export function useAppBootstrap() {
  const { setLanguagePref } = useI18n();
  const config = useAppStore((s) => s.config);
  const backgroundBlurSupported = useAppStore((s) => s.backgroundBlurSupported);
  const setBackgroundBlurSupported = useAppStore((s) => s.setBackgroundBlurSupported);
  const activeTab = useAppStore((s) => s.activeTab);
  const selectedDeviceId = useAppStore((s) => s.selectedDeviceId);
  const selectedConnected = useAppStore((s) =>
    Boolean(s.selectedDeviceId && s.sessions[s.selectedDeviceId]),
  );
  const appsCount = useAppStore((s) =>
    s.selectedDeviceId ? (s.appsByDevice[s.selectedDeviceId]?.length ?? 0) : 0,
  );
  const appsLoading = useAppStore((s) =>
    s.selectedDeviceId ? Boolean(s.appsLoadingByDevice[s.selectedDeviceId]) : false,
  );

  // Sync theme and language preference
  useEffect(() => {
    if (!config) return;
    applyTheme(config.theme);
    setLanguagePref(config.language || 'auto');
    if (config.theme !== 'system') return;
    const mq = window.matchMedia('(prefers-color-scheme: light)');
    const onChange = () => applyTheme('system');
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, [config, setLanguagePref]);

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
  const backgroundBlur = config?.background_blur;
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
      const [cfg, dbg] = await Promise.all([
        api.getConfig(),
        api.isDebugMode().catch(() => false),
      ]);
      if (cancelled) return;
      app.setDebugMode(dbg);
      app.setConfig(cfg);
      applyTheme(cfg.theme);
      setLanguagePref(cfg.language || 'auto');

      try {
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
        app.setSelectedWifi(
          cfg.preferred_wifi_iface && wifis.includes(cfg.preferred_wifi_iface)
            ? cfg.preferred_wifi_iface
            : wifis[0] ?? '',
        );
        const matchedLan = resolveLanInterface(
          ifaces,
          cfg.preferred_lan_iface,
          cfg.preferred_lan_ip,
        );
        app.setSelectedLanIp(matchedLan?.address ?? '');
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
  }, [setLanguagePref]);

  // Auto-load apps for the selected device when viewing Apps tab
  useEffect(() => {
    if (
      activeTab === 'apps' &&
      selectedDeviceId &&
      selectedConnected &&
      appsCount === 0 &&
      !appsLoading
    ) {
      void useAppStore.getState().refreshApps(selectedDeviceId);
    }
  }, [activeTab, appsCount, appsLoading, selectedConnected, selectedDeviceId]);
}
