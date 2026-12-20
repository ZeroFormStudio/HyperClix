/// <reference types="vite/client" />
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import { listen } from '@tauri-apps/api/event';
import type { AppConfig } from './api';

type LocaleDict = Record<string, string>;
type LocaleFile = { _meta?: { name?: string } } & Record<string, unknown>;

interface LocaleOption {
  code: string;
  name: string;
}

const STORAGE_KEY = 'hyperclix.language';

const rawModules = import.meta.glob<{ default: LocaleFile }>('../locales/*.json', {
  eager: true,
});

const LOCALE_DICTS: Record<string, LocaleDict> = {};
const AVAILABLE_LOCALES: LocaleOption[] = [];

for (const [filePath, mod] of Object.entries(rawModules)) {
  const match = filePath.match(/\/([^/]+)\.json$/);
  if (!match) continue;
  const code = match[1];
  const raw = mod.default;
  const metaName =
    raw._meta && typeof raw._meta.name === 'string' && raw._meta.name.trim()
      ? raw._meta.name.trim()
      : code;
  const dict: LocaleDict = {};
  for (const [k, v] of Object.entries(raw)) {
    if (k !== '_meta' && typeof v === 'string') {
      dict[k] = v;
    }
  }
  LOCALE_DICTS[code] = dict;
  AVAILABLE_LOCALES.push({ code, name: metaName });
}

AVAILABLE_LOCALES.sort((a, b) => a.code.localeCompare(b.code));

function resolveLocale(pref: string | null | undefined): string {
  const trimmed = (pref ?? 'auto').trim();
  if (trimmed && trimmed !== 'auto' && LOCALE_DICTS[trimmed]) {
    return trimmed;
  }
  const candidates =
    typeof navigator !== 'undefined'
      ? [...(navigator.languages ?? []), navigator.language].filter(Boolean)
      : [];
  for (const lang of candidates) {
    if (LOCALE_DICTS[lang]) return lang;
    const base = lang.toLowerCase().split(/[-_]/)[0];
    const matched = AVAILABLE_LOCALES.find(
      (opt) => opt.code.toLowerCase().split(/[-_]/)[0] === base,
    );
    if (matched) return matched.code;
  }
  return LOCALE_DICTS['en-US'] ? 'en-US' : AVAILABLE_LOCALES[0]?.code ?? 'zh-CN';
}

function interpolate(template: string, params?: Record<string, string | number>): string {
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (_, k: string) =>
    params[k] !== undefined ? String(params[k]) : `{${k}}`,
  );
}

let activeLocale = resolveLocale(
  typeof localStorage !== 'undefined' ? localStorage.getItem(STORAGE_KEY) : 'auto',
);

export function translate(key: string, params?: Record<string, string | number>): string {
  const text =
    LOCALE_DICTS[activeLocale]?.[key] ??
    LOCALE_DICTS['en-US']?.[key] ??
    LOCALE_DICTS['zh-CN']?.[key] ??
    key;
  return interpolate(text, params);
}

interface I18nContextValue {
  locale: string;
  languagePref: string;
  setLanguagePref: (pref: string) => void;
  t: (key: string, params?: Record<string, string | number>) => string;
  availableLocales: LocaleOption[];
}

const I18nContext = createContext<I18nContextValue>({
  locale: activeLocale,
  languagePref: 'auto',
  setLanguagePref: () => {},
  t: translate,
  availableLocales: AVAILABLE_LOCALES,
});

export function I18nProvider({ children }: { children: ReactNode }) {
  const [languagePref, setLanguagePrefState] = useState<string>(() => {
    try {
      return localStorage.getItem(STORAGE_KEY) || 'auto';
    } catch {
      return 'auto';
    }
  });

  const setLanguagePref = useCallback((pref: string) => {
    const next = pref || 'auto';
    setLanguagePrefState(next);
    try {
      localStorage.setItem(STORAGE_KEY, next);
    } catch {
      // ignore storage failure
    }
  }, []);

  const locale = useMemo(() => resolveLocale(languagePref), [languagePref]);
  activeLocale = locale;

  useEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === STORAGE_KEY) {
        setLanguagePrefState(e.newValue || 'auto');
      }
    };
    window.addEventListener('storage', onStorage);
    const unlistenPromise = listen<AppConfig>('config://updated', (e) => {
      if (e.payload?.language) {
        setLanguagePref(e.payload.language);
      }
    });
    return () => {
      window.removeEventListener('storage', onStorage);
      void unlistenPromise.then((u) => u());
    };
  }, [setLanguagePref]);

  const t = useCallback(
    (key: string, params?: Record<string, string | number>) => {
      const text =
        LOCALE_DICTS[locale]?.[key] ??
        LOCALE_DICTS['en-US']?.[key] ??
        LOCALE_DICTS['zh-CN']?.[key] ??
        key;
      return interpolate(text, params);
    },
    [locale],
  );

  const value = useMemo(
    () => ({ locale, languagePref, setLanguagePref, t, availableLocales: AVAILABLE_LOCALES }),
    [locale, languagePref, setLanguagePref, t],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n() {
  return useContext(I18nContext);
}
