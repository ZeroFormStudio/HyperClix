import { useEffect, useRef, useState, type RefObject } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api, type ViewerBootstrap } from '../../lib/api';
import { translate } from '../../lib/i18n';
import { didOrientationFlip, type Dimensions } from '../../lib/viewerGeometry';
import { WebGlYuvRenderer } from '../../lib/webglYuv';
import { useViewerAspect } from './useViewerAspect';

export interface ViewerStats {
  width: number;
  height: number;
  decode_fps: number;
  display_fps: number;
  bitrate_mbps: number;
  hw_decoder: string | null;
  queued_frames: number;
  dropped_frames: number;
  audio_delay_ms: number | null;
  gain_basis_points: number;
  focus_muted: boolean;
  waiting_keyframe: boolean;
  error: string | null;
  audio_error: string | null;
  finished: boolean;
}

interface UseViewerStreamOptions {
  streamId: string;
  canvasRef: RefObject<HTMLCanvasElement | null>;
  stageRef: RefObject<HTMLDivElement | null>;
}

export function useViewerStream({ streamId, canvasRef, stageRef }: UseViewerStreamOptions) {
  const rendererRef = useRef<WebGlYuvRenderer | null>(null);

  const [bootstrap, setBootstrap] = useState<ViewerBootstrap | null>(null);
  const [phoneDims, setPhoneDims] = useState<Dimensions>({ width: 0, height: 0 });
  const [viewportSize, setViewportSize] = useState<Dimensions>(() => ({
    width: window.innerWidth,
    height: Math.max(140, window.innerHeight - 34),
  }));
  const [hasFrame, setHasFrame] = useState(false);
  const [stats, setStats] = useState<ViewerStats | null>(null);
  const [gainBp, setGainBp] = useState(0);
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [fatalError, setFatalError] = useState<string | null>(null);

  const lastGainBpRef = useRef(5000);
  const isFullscreenRef = useRef(false);
  isFullscreenRef.current = isFullscreen;
  const hasErrorRef = useRef(false);
  const phoneDimsRef = useRef(phoneDims);
  phoneDimsRef.current = phoneDims;
  const nativePhoneDimsRef = useRef<Dimensions>({ width: 0, height: 0 });

  const isScreen = bootstrap?.meta.kind === 'screen';
  const isAppWindow = Boolean(bootstrap?.is_app_window);

  // Load preferred unmute volume and keep it synced with config updates.
  useEffect(() => {
    void api
      .getConfig()
      .then((cfg) => {
        if (cfg.viewer_volume_bp > 0) {
          lastGainBpRef.current = Math.max(1000, Math.min(10000, cfg.viewer_volume_bp));
        }
      })
      .catch(() => {});
    const unlistenPromise = listen<{ viewer_volume_bp?: number }>('config://updated', (event) => {
      const bp = event.payload?.viewer_volume_bp;
      if (typeof bp === 'number' && bp > 0) {
        lastGainBpRef.current = Math.max(1000, Math.min(10000, bp));
      }
    });
    return () => {
      void unlistenPromise.then((fn) => fn());
    };
  }, []);

  // Track exact video stage CSS size (excluding dedicated top toolbar in normal mode).
  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const update = () => {
      const rect = el.getBoundingClientRect();
      const w = Math.round(rect.width);
      const h = Math.round(rect.height);
      setViewportSize((prev) => (prev.width === w && prev.height === h ? prev : { width: w, height: h }));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [stageRef]);

  // Load stream bootstrap metadata & connect local WebSocket NV12/YUV420P frame stream.
  useEffect(() => {
    let ws: WebSocket | null = null;
    let disposed = false;

    void api
      .getViewerBootstrap(streamId)
      .then((boot) => {
        if (disposed) return;
        setBootstrap(boot);
        if (boot.meta.kind === 'screen') {
          const w = boot.meta.width || boot.meta.real_width;
          const h = boot.meta.height || boot.meta.real_height;
          if (w > 0 && h > 0) setPhoneDims({ width: w, height: h });
          const rw = boot.meta.real_width || w;
          const rh = boot.meta.real_height || h;
          if (rw > 0 && rh > 0) nativePhoneDimsRef.current = { width: rw, height: rh };
          void api.setScreenAudioActive(streamId, true).catch(() => {});
        } else {
          setPhoneDims({ width: boot.meta.width, height: boot.meta.height });
        }

        ws = new WebSocket(boot.ws_url);
        ws.binaryType = 'arraybuffer';
        ws.onmessage = (event) => {
          if (typeof event.data === 'string') {
            try {
              const s = JSON.parse(event.data) as ViewerStats;
              setStats(s);
              if (s.error) {
                hasErrorRef.current = true;
                setFatalError(s.error);
              }
              if (s.finished && !s.error && !hasErrorRef.current) {
                void getCurrentWindow().close();
              }
            } catch {
              // ignore malformed stats
            }
            return;
          }
          if (event.data instanceof ArrayBuffer && canvasRef.current) {
            try {
              if (!rendererRef.current) {
                rendererRef.current = new WebGlYuvRenderer(canvasRef.current);
              }
              const dims = rendererRef.current.renderPacket(event.data);
              if (dims) {
                setHasFrame(true);
                const prev = phoneDimsRef.current;
                if (prev.width !== dims.width || prev.height !== dims.height) {
                  const flipped = didOrientationFlip(prev, dims);
                  phoneDimsRef.current = dims;
                  setPhoneDims(dims);
                  if (!boot.is_app_window) {
                    void api
                      .fitViewerAspect(
                        streamId,
                        dims.width,
                        dims.height,
                        flipped ? 'orientation' : 'contain',
                      )
                      .catch(() => {});
                  }
                }
              }
            } catch (err) {
              hasErrorRef.current = true;
              setFatalError(String(err));
            }
          }
        };
        ws.onclose = () => {
          if (!disposed && !hasErrorRef.current) {
            void getCurrentWindow().close();
          }
        };
        ws.onerror = () => {
          if (!disposed) {
            hasErrorRef.current = true;
            setFatalError(translate('viewer.streamDisconnected'));
          }
        };
      })
      .catch((err) => {
        if (!disposed) setFatalError(String(err));
      });

    return () => {
      disposed = true;
      ws?.close();
      rendererRef.current?.dispose();
      rendererRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [streamId]);

  useViewerAspect({
    streamId,
    bootstrap,
    hasFrame,
    isAppWindow,
    phoneDims,
    phoneDimsRef,
    nativePhoneDimsRef,
    viewportSize,
    setPhoneDims,
    setIsFullscreen,
  });

  const applyVolume = (nextBp: number) => {
    const clamped = Math.max(0, Math.min(10000, nextBp));
    if (clamped > 0) lastGainBpRef.current = clamped;
    setGainBp(clamped);
    void api.setViewerVolume(streamId, clamped).catch(() => {});
  };

  const toggleMute = () => {
    applyVolume(gainBp === 0 ? lastGainBpRef.current : 0);
  };

  const handleClose = async () => {
    try {
      await api.closeViewer(streamId);
    } catch {
      // ensure window still closes on backend error
    } finally {
      await getCurrentWindow().close();
    }
  };

  const toggleFullscreen = async () => {
    const win = getCurrentWindow();
    const fs = await win.isFullscreen();
    await win.setFullscreen(!fs);
    setIsFullscreen(!fs);
  };

  return {
    bootstrap,
    phoneDims,
    phoneDimsRef,
    viewportSize,
    hasFrame,
    stats,
    gainBp,
    isFullscreen,
    isFullscreenRef,
    setIsFullscreen,
    fatalError,
    isScreen,
    isAppWindow,
    applyVolume,
    toggleMute,
    handleClose,
    toggleFullscreen,
  };
}
