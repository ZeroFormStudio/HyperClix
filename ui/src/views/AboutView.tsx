import { useEffect, useState } from 'react';
import { openUrl } from '@tauri-apps/plugin-opener';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  ExternalLink,
  Mail,
  RefreshCw,
} from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { EulaClauses } from '../components/EulaGate';
import { WindowControls } from '../components/WindowControls';
import { api, type UpdateCheckResult } from '../lib/api';
import { useI18n } from '../lib/i18n';
import { useAppStore } from '../store/appStore';
import { useLiveStore } from '../store/liveStore';

const REPO_URL = 'https://github.com/ZeroFormStudio/HyperClix';
const DEVELOPER_URL = 'https://github.com/ZeroFormStudio';
const ISSUES_URL = `${REPO_URL}/issues`;
const DISCUSSIONS_URL = `${REPO_URL}/discussions`;
const LICENSE_URL = `${REPO_URL}/blob/main/LICENSE`;
const THIRD_PARTY_LICENSES_URL = `${REPO_URL}/blob/main/THIRD-PARTY-LICENSES.txt`;
const CONTACT_EMAIL = 'contact@zeroform.xyz';

export function AboutView() {
  const { t } = useI18n();
  const { notify } = useLiveStore.getState();
  const { versionInfo, restartingDaemon } = useAppStore(
    useShallow((s) => ({
      versionInfo: s.versionInfo,
      restartingDaemon: s.restartingDaemon,
    })),
  );
  const { restartDaemon } = useAppStore.getState();

  const [updateChecking, setUpdateChecking] = useState(false);
  const [updateResult, setUpdateResult] = useState<UpdateCheckResult | null>(null);
  const [eulaOpen, setEulaOpen] = useState(false);
  const [copiedEmail, setCopiedEmail] = useState(false);

  useEffect(() => {
    if (!copiedEmail) return;
    const timer = window.setTimeout(() => setCopiedEmail(false), 1500);
    return () => window.clearTimeout(timer);
  }, [copiedEmail]);

  const openExternal = (url: string) => {
    void openUrl(url).catch((err) => notify('error', String(err)));
  };

  const handleCheckUpdate = async () => {
    if (updateChecking) return;
    setUpdateChecking(true);
    try {
      const res = await api.checkAppUpdate();
      setUpdateResult(res);
    } catch (err) {
      notify('error', t('about.updateCheckFailed', { error: String(err) }));
    } finally {
      setUpdateChecking(false);
    }
  };

  const handleCopyEmail = () => {
    void navigator.clipboard
      .writeText(CONTACT_EMAIL)
      .then(() => setCopiedEmail(true))
      .catch((err) => notify('error', String(err)));
  };

  return (
    <section className="ln-inset flex-1 flex flex-col min-w-0">
      <div
        data-tauri-drag-region
        className="h-[42px] px-5 flex items-center justify-between shrink-0"
        style={{ borderBottom: '1px solid var(--hc-border)' }}
      >
        <span className="text-[13px] font-medium tracking-[-0.015em]">{t('nav.about')}</span>
        <WindowControls />
      </div>

      <div className="p-6 flex-1 overflow-y-auto space-y-3 text-xs">
        {/* App identity & version/updates */}
        <div className="ln-card divide-y divide-[var(--hc-border)]">
          <div className="p-4 flex items-center justify-between gap-4">
            <div className="flex items-center gap-3.5 min-w-0">
              <div
                className="w-11 h-11 rounded-[10px] shrink-0 overflow-hidden"
                style={{ border: '1px solid var(--hc-border-strong)' }}
              >
                <svg viewBox="10 10 236 236" className="w-full h-full block" aria-hidden="true">
                  <rect x="10" y="10" width="236" height="236" fill="#FFFFFF" />
                  <g fill="none" stroke="#000000" strokeWidth="14" strokeLinecap="round">
                    <path d="M 155.05 67.25 A 66.5 66.5 0 0 0 67.25 155.05" />
                    <path d="M 100.95 188.75 A 66.5 66.5 0 0 0 188.75 100.95" />
                    <line x1="105.37" y1="150.63" x2="150.63" y2="105.37" />
                  </g>
                </svg>
              </div>
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <span className="text-[15px] font-semibold tracking-[-0.02em]">HyperClix</span>
                  {versionInfo && (
                    <span
                      className="ln-sub px-1.5 py-0.5 text-[10.5px] font-mono tabular"
                      style={{ color: 'var(--hc-text-muted)' }}
                    >
                      v{versionInfo.ui_version}
                    </span>
                  )}
                </div>
                <div className="text-[11.5px] mt-0.5" style={{ color: 'var(--hc-text-muted)' }}>
                  {t('about.tagline')}
                </div>
              </div>
            </div>

            <div className="flex items-center gap-1.5 shrink-0">
              {versionInfo?.version_mismatch && (
                <button
                  type="button"
                  disabled={restartingDaemon}
                  onClick={() => void restartDaemon()}
                  className="ln-btn-primary px-2.5 py-1.5 text-xs"
                >
                  {restartingDaemon ? t('app.restartingDaemon') : t('app.restartDaemon')}
                </button>
              )}
              <button
                type="button"
                disabled={updateChecking}
                onClick={() => void handleCheckUpdate()}
                className="ln-btn-sec px-3 py-1.5 text-xs flex items-center gap-1.5"
              >
                <RefreshCw size={12} className={updateChecking ? 'animate-spin' : ''} />
                <span>
                  {updateChecking ? t('about.checkingUpdate') : t('about.checkUpdate')}
                </span>
              </button>
            </div>
          </div>

          <div className="px-4 py-3 space-y-2">
            <div className="flex items-center justify-between gap-3">
              <span className="font-medium">{t('about.versionCard')}</span>
              {versionInfo && (
                <span
                  className="text-[11px] font-mono tabular"
                  style={{
                    color: versionInfo.version_mismatch
                      ? 'var(--hc-warning)'
                      : 'var(--hc-text-subtle)',
                  }}
                >
                  {t('about.versionSummary', {
                    ui: versionInfo.ui_version,
                    daemon: versionInfo.daemon_version
                      ? `v${versionInfo.daemon_version}`
                      : t('app.daemonUnknown'),
                  })}
                </span>
              )}
            </div>

            {updateResult && (
              <div className="ln-sub px-3 py-2 space-y-1.5 text-[11px]">
                <div
                  className="flex items-center justify-between gap-3"
                  style={{
                    color: updateResult.has_update
                      ? 'var(--hc-text)'
                      : 'var(--hc-text-muted)',
                  }}
                >
                  <span>
                    {updateResult.has_update && updateResult.latest_version
                      ? t('about.updateAvailable', { version: updateResult.latest_version })
                      : updateResult.latest_version
                        ? t('about.upToDate', { version: updateResult.current_version })
                        : t('about.noReleaseYet', { version: updateResult.current_version })}
                  </span>
                  {updateResult.has_update && (
                    <button
                      type="button"
                      onClick={() => openExternal(updateResult.release_url)}
                      className="ln-btn-primary px-2.5 py-1 text-[11px] flex items-center gap-1 shrink-0"
                    >
                      <span>{t('about.openRelease')}</span>
                      <ExternalLink size={11} />
                    </button>
                  )}
                </div>
                {updateResult.has_update && updateResult.notes.trim() && (
                  <div
                    className="text-[10.5px] whitespace-pre-wrap line-clamp-4"
                    style={{ color: 'var(--hc-text-subtle)' }}
                  >
                    {updateResult.notes.trim()}
                  </div>
                )}
              </div>
            )}
          </div>
        </div>

        {/* Developer & project */}
        <div className="ln-card divide-y divide-[var(--hc-border)]">
          <div
            className="px-3.5 py-2 text-[11px] font-medium"
            style={{ color: 'var(--hc-text-subtle)' }}
          >
            {t('about.developerSection')}
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.developer')}</div>
              <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
                ZeroFormStudio · linglitel
              </div>
            </div>
            <button
              type="button"
              onClick={() => openExternal(DEVELOPER_URL)}
              className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <span>GitHub</span>
              <ExternalLink size={11.5} />
            </button>
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.repository')}</div>
              <div
                className="text-[11px] font-mono mt-0.5 truncate selectable"
                style={{ color: 'var(--hc-text-subtle)' }}
              >
                ZeroFormStudio/HyperClix
              </div>
            </div>
            <button
              type="button"
              onClick={() => openExternal(REPO_URL)}
              className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <span>{t('about.openRepo')}</span>
              <ExternalLink size={11.5} />
            </button>
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.feedback')}</div>
              <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('about.feedbackHint')}
              </div>
            </div>
            <div className="flex items-center gap-1.5 shrink-0">
              <button
                type="button"
                onClick={() => openExternal(ISSUES_URL)}
                className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1"
              >
                <span>Issues</span>
                <ExternalLink size={11} />
              </button>
              <button
                type="button"
                onClick={() => openExternal(DISCUSSIONS_URL)}
                className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1"
              >
                <span>Discussions</span>
                <ExternalLink size={11} />
              </button>
            </div>
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.contact')}</div>
              <div
                className="text-[11px] font-mono mt-0.5 selectable"
                style={{ color: 'var(--hc-text-subtle)' }}
              >
                {CONTACT_EMAIL}
              </div>
            </div>
            <div className="flex items-center gap-1.5 shrink-0">
              <button
                type="button"
                onClick={handleCopyEmail}
                className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1"
              >
                {copiedEmail ? (
                  <Check size={11.5} style={{ color: 'var(--hc-success)' }} />
                ) : (
                  <Copy size={11.5} />
                )}
                <span>{copiedEmail ? t('about.copied') : t('common.copy')}</span>
              </button>
              <button
                type="button"
                onClick={() => openExternal(`mailto:${CONTACT_EMAIL}`)}
                className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1"
              >
                <Mail size={11.5} />
                <span>{t('about.sendEmail')}</span>
              </button>
            </div>
          </div>
        </div>

        {/* License & legal */}
        <div className="ln-card divide-y divide-[var(--hc-border)]">
          <div
            className="px-3.5 py-2 text-[11px] font-medium"
            style={{ color: 'var(--hc-text-subtle)' }}
          >
            {t('about.legalSection')}
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.license')}</div>
              <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
                MIT License · Copyright (c) 2026 linglitel
              </div>
            </div>
            <button
              type="button"
              onClick={() => openExternal(LICENSE_URL)}
              className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <span>{t('about.viewLicense')}</span>
              <ExternalLink size={11.5} />
            </button>
          </div>

          <div className="p-3.5 flex items-center justify-between gap-4">
            <div className="min-w-0">
              <div className="font-medium">{t('about.thirdPartyLicenses')}</div>
              <div className="text-[11px] mt-0.5" style={{ color: 'var(--hc-text-subtle)' }}>
                {t('about.thirdPartyLicensesHint')}
              </div>
            </div>
            <button
              type="button"
              onClick={() => openExternal(THIRD_PARTY_LICENSES_URL)}
              className="ln-btn-sec px-2.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <span>{t('about.viewThirdParty')}</span>
              <ExternalLink size={11.5} />
            </button>
          </div>

          <div className="p-3.5 space-y-2.5">
            <button
              type="button"
              onClick={() => setEulaOpen((prev) => !prev)}
              className="w-full flex items-center justify-between gap-3 text-left"
            >
              <div className="min-w-0">
                <div className="flex items-center gap-1.5 font-medium">
                  {eulaOpen ? (
                    <ChevronDown size={13} style={{ color: 'var(--hc-text-subtle)' }} />
                  ) : (
                    <ChevronRight size={13} style={{ color: 'var(--hc-text-subtle)' }} />
                  )}
                  <span>{t('about.eulaTitle')}</span>
                </div>
                <div
                  className="text-[11px] mt-0.5 pl-[18px]"
                  style={{ color: 'var(--hc-text-subtle)' }}
                >
                  {t('about.disclaimerSummary')}
                </div>
              </div>
              <span
                className="text-[11px] shrink-0"
                style={{ color: 'var(--hc-text-muted)' }}
              >
                {eulaOpen ? t('about.collapse') : t('about.expand')}
              </span>
            </button>

            {eulaOpen && (
              <div
                className="ln-sub p-3.5 space-y-2.5 text-[11.5px] leading-relaxed selectable"
                style={{ color: 'var(--hc-text-muted)' }}
              >
                <EulaClauses />
              </div>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
