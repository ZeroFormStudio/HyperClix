import { useEffect, useRef, type MutableRefObject } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api, type ScreenConfigEventPayload, type ViewerBootstrap } from '../../lib/api';
import {
  computeAppResizeDims,
  detectResizeAnchor,
  didOrientationFlip,
  isAspectSynced,
  type Dimensions,
} from '../../lib/viewerGeometry';

interface UseViewerAspectOptions {
  streamId: string;
  bootstrap: ViewerBootstrap | null;
  hasFrame: boolean;
  isAppWindow: boolean;
  phoneDims: Dimensions;
  phoneDimsRef: MutableRefObject<Dimensions>;
  nativePhoneDimsRef: MutableRefObject<Dimensions>;
  viewportSize: Dimensions;
  setPhoneDims: (dims: Dimensions) => void;
  setIsFullscreen: (fs: boolean) => void;
}

export function useViewerAspect({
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
}: UseViewerAspectOptions) {
  const lastSettledViewportRef = useRef<Dimensions>({
    width: window.innerWidth,
    height: Math.max(140, window.innerHeight - 34),
  });
  const lastAppResizeRef = useRef<Dimensions>({ width: 0, height: 0 });

  // Rotation / resize updates pushed from phone (`ScreenConfigChanged`).
  useEffect(() => {
    const unlistenPromise = listen<ScreenConfigEventPayload>(
      'daemon://screen-config',
      (event) => {
        if (event.payload.stream_id !== streamId) return;
        const cfg = event.payload.config;
        if (cfg.real_width > 0 && cfg.real_height > 0) {
          nativePhoneDimsRef.current = { width: cfg.real_width, height: cfg.real_height };
        }
        const w = cfg.width || cfg.real_width;
        const h = cfg.height || cfg.real_height;
        if (w > 0 && h > 0) {
          const next = { width: w, height: h };
          const flipped = didOrientationFlip(phoneDimsRef.current, next);
          setPhoneDims(next);
          if (!isAppWindow) {
            void api
              .fitViewerAspect(streamId, w, h, flipped ? 'orientation' : 'contain')
              .catch(() => {});
          }
        }
      },
    );
    return () => {
      void unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, [isAppWindow, nativePhoneDimsRef, phoneDimsRef, setPhoneDims, streamId]);

  // Desktop/camera windows lock to the video aspect ratio; standalone App windows resize
  // the phone's virtual canvas freely while keeping phone-native DPI untouched.
  useEffect(() => {
    if (!bootstrap || !hasFrame) return;
    if (
      phoneDims.width <= 0 ||
      phoneDims.height <= 0 ||
      viewportSize.width <= 0 ||
      viewportSize.height <= 0
    ) {
      return;
    }

    const timer = window.setTimeout(() => {
      void (async () => {
        const win = getCurrentWindow();
        const [fs, max] = await Promise.all([
          win.isFullscreen().catch(() => false),
          win.isMaximized().catch(() => false),
        ]);
        setIsFullscreen(fs);
        if (isAppWindow) {
          if (fs) return;
          const vpRatio = viewportSize.width / viewportSize.height;
          const phoneRatio = phoneDims.width / phoneDims.height;
          // Proportional corner scaling (< 4% aspect drift): scale desktop window only without
          // touching Android's virtual display so DPI and layout remain completely untouched.
          if (Math.abs(vpRatio - phoneRatio) / phoneRatio < 0.04) {
            if (!max && !isAspectSynced(viewportSize, phoneDims)) {
              const anchor = detectResizeAnchor(lastSettledViewportRef.current, viewportSize);
              lastSettledViewportRef.current = viewportSize;
              await api
                .fitViewerAspect(streamId, phoneDims.width, phoneDims.height, anchor)
                .catch(() => {});
            } else {
              lastSettledViewportRef.current = viewportSize;
            }
            return;
          }
          const nativeDims =
            nativePhoneDimsRef.current.width > 0 ? nativePhoneDimsRef.current : phoneDims;
          const next = computeAppResizeDims(viewportSize, nativeDims);
          if (!next) return;
          const prev = lastAppResizeRef.current;
          if (
            (Math.abs(next.width - phoneDims.width) < 16 &&
              Math.abs(next.height - phoneDims.height) < 16) ||
            (prev.width > 0 &&
              Math.abs(next.width - prev.width) < 16 &&
              Math.abs(next.height - prev.height) < 16)
          ) {
            lastSettledViewportRef.current = viewportSize;
            return;
          }
          lastSettledViewportRef.current = viewportSize;
          lastAppResizeRef.current = next;
          await api
            .resizeAppScreen(streamId, bootstrap.device_id, bootstrap.package, next.width, next.height)
            .catch(() => {});
          return;
        }
        if (fs || max || isAspectSynced(viewportSize, phoneDims)) {
          lastSettledViewportRef.current = viewportSize;
          return;
        }
        const anchor = detectResizeAnchor(lastSettledViewportRef.current, viewportSize);
        lastSettledViewportRef.current = viewportSize;
        await api.fitViewerAspect(streamId, phoneDims.width, phoneDims.height, anchor).catch(() => {});
      })();
    }, isAppWindow ? 300 : 180);

    return () => window.clearTimeout(timer);
  }, [bootstrap, hasFrame, isAppWindow, nativePhoneDimsRef, phoneDims, setIsFullscreen, streamId, viewportSize]);
}
