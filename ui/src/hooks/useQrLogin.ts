import { useCallback, useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import {
  api,
  type DeviceProfileId,
  type FullEnvCheck,
  type LoginFinishedPayload,
  type QrLoginUiInfo,
  type ServiceRegion,
} from '../lib/api';
import { useI18n } from '../lib/i18n';

type QrProfile = DeviceProfileId;

interface UseQrLoginOptions {
  active: boolean;
  envCheck?: FullEnvCheck | null;
  envSettled?: boolean;
  onBeforeRefresh?: () => void;
  onError: (msg: string) => void;
  onSuccess?: () => void;
}

export function useQrLogin({
  active,
  envCheck,
  envSettled,
  onBeforeRefresh,
  onError,
  onSuccess,
}: UseQrLoginOptions) {
  const { locale } = useI18n();
  const hasExternalEnv = envCheck !== undefined;

  const [profile, setProfile] = useState<QrProfile>('pc');
  const [region, setRegion] = useState<ServiceRegion>('cn');
  const [probedCanUsePc, setProbedCanUsePc] = useState<boolean | null>(null);
  const [probedWifiNote, setProbedWifiNote] = useState('');
  const [qr, setQr] = useState<QrLoginUiInfo | null>(null);
  const [remaining, setRemaining] = useState(0);
  const [loading, setLoading] = useState(false);
  const [refreshTick, setRefreshTick] = useState(0);

  const finishedRef = useRef(false);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;
  const onSuccessRef = useRef(onSuccess);
  onSuccessRef.current = onSuccess;
  const onBeforeRefreshRef = useRef(onBeforeRefresh);
  onBeforeRefreshRef.current = onBeforeRefresh;

  useEffect(() => {
    if (!active || hasExternalEnv) return;
    let stale = false;
    setProbedCanUsePc(null);
    setProbedWifiNote('');
    void api
      .checkEnvironment()
      .then((res) => {
        if (stale) return;
        const ok = res.daemon.wifi_concurrent_p2p_ok;
        setProbedCanUsePc(ok);
        if (!ok) {
          setProfile('other-pc');
          setProbedWifiNote(res.daemon.wifi_concurrency_detail);
        }
      })
      .catch(() => {
        if (!stale) setProbedCanUsePc(true);
      });
    return () => {
      stale = true;
    };
  }, [active, hasExternalEnv]);

  const envReady = hasExternalEnv ? (envSettled ?? true) : probedCanUsePc !== null;
  const canUsePc = hasExternalEnv
    ? envCheck
      ? envCheck.daemon.wifi_concurrent_p2p_ok
      : true
    : probedCanUsePc !== false;
  const wifiNote = hasExternalEnv
    ? envCheck && !envCheck.daemon.wifi_concurrent_p2p_ok
      ? envCheck.daemon.wifi_concurrency_detail
      : ''
    : probedWifiNote;

  useEffect(() => {
    if (!active || !envReady) return;
    const effective: QrProfile = canUsePc ? profile : 'other-pc';
    if (effective !== profile) {
      setProfile(effective);
      return;
    }
    let stale = false;
    setLoading(true);
    setQr(null);
    void api
      .beginQrLogin(effective, region, locale)
      .then((info) => {
        if (stale) return;
        setQr(info);
        setRemaining(info.expires_in_secs);
      })
      .catch((err) => {
        if (!stale) onErrorRef.current(String(err));
      })
      .finally(() => {
        if (!stale) setLoading(false);
      });
    return () => {
      stale = true;
    };
  }, [active, envReady, canUsePc, profile, region, locale, refreshTick]);

  useEffect(() => {
    if (!active) return;
    finishedRef.current = false;
    return () => {
      if (!finishedRef.current) {
        void api.cancelQrLogin().catch(() => {});
      }
    };
  }, [active]);

  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void listen<LoginFinishedPayload>('daemon://login-finished', (e) => {
      if (disposed || !e.payload.ok) return;
      finishedRef.current = true;
      setQr(null);
      onSuccessRef.current?.();
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [active]);

  const isCounting = active && remaining > 0;
  useEffect(() => {
    if (!isCounting) return;
    const id = window.setInterval(() => {
      setRemaining((s) => (s > 0 ? s - 1 : 0));
    }, 1000);
    return () => window.clearInterval(id);
  }, [isCounting]);

  const refresh = useCallback(() => {
    onBeforeRefreshRef.current?.();
    setRefreshTick((tick) => tick + 1);
  }, []);

  return {
    profile,
    setProfile,
    region,
    setRegion,
    canUsePc,
    wifiNote,
    qr,
    remaining,
    loading,
    refresh,
  };
}
