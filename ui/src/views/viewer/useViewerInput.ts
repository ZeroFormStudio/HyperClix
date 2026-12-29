import { useEffect, useRef, useState } from 'react';
import type {
  ClipboardEvent,
  CompositionEvent,
  FormEvent,
  KeyboardEvent as ReactKeyboardEvent,
  MouseEvent,
  MutableRefObject,
  PointerEvent,
  RefObject,
  WheelEvent,
} from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api } from '../../lib/api';
import {
  MOUSE_LEFT_DOWN,
  MOUSE_LEFT_UP,
  MOUSE_MOVE,
  MOUSE_RIGHT_DOWN,
  MOUSE_RIGHT_UP,
  MOUSE_WHEEL_BACKWARD,
  MOUSE_WHEEL_FORWARD,
  MOUSE_WHEEL_LEFT,
  MOUSE_WHEEL_RIGHT,
  buildModifierFlags,
  mapClientToPhone,
  type Dimensions,
  type Point,
} from '../../lib/viewerGeometry';
import { useViewerDrop } from './useViewerDrop';

interface UseViewerInputOptions {
  streamId: string;
  isScreen: boolean;
  hasFrame: boolean;
  canvasRef: RefObject<HTMLCanvasElement | null>;
  phoneDimsRef: MutableRefObject<Dimensions>;
  isFullscreenRef: MutableRefObject<boolean>;
  setIsFullscreen: (fs: boolean) => void;
}

export function useViewerInput({
  streamId,
  isScreen,
  hasFrame,
  canvasRef,
  phoneDimsRef,
  isFullscreenRef,
  setIsFullscreen,
}: UseViewerInputOptions) {
  const imeInputRef = useRef<HTMLInputElement>(null);
  const [imePos, setImePos] = useState<Point>({ x: 16, y: 50 });
  const [preedit, setPreedit] = useState('');

  const composingRef = useRef(false);
  const lastCommittedRef = useRef<{ text: string; at: number }>({ text: '', at: 0 });
  const buttonsRef = useRef(0);
  const activeDragRef = useRef<{ pointerId: number; button: number } | null>(null);
  const lastMoveRef = useRef(0);
  const rightClickBackRef = useRef(false);

  const { dropping, dropError } = useViewerDrop({ streamId, isScreen, canvasRef, phoneDimsRef });

  const focusImeInput = () => {
    const el = imeInputRef.current;
    if (el && document.activeElement !== el) {
      el.focus({ preventScroll: true });
    }
  };

  const toPhonePoint = (clientX: number, clientY: number, clamp = false) => {
    const canvas = canvasRef.current;
    if (!canvas) return null;
    return mapClientToPhone(clientX, clientY, canvas.getBoundingClientRect(), phoneDimsRef.current, clamp);
  };

  // Load right-click-back preference and keep it synced with live settings edits.
  useEffect(() => {
    void api
      .getConfig()
      .then((cfg) => {
        rightClickBackRef.current = Boolean(cfg.viewer_right_click_back);
      })
      .catch(() => {});
    const unlistenPromise = listen<{ viewer_right_click_back?: boolean }>(
      'config://updated',
      (event) => {
        if (typeof event.payload?.viewer_right_click_back === 'boolean') {
          rightClickBackRef.current = event.payload.viewer_right_click_back;
        }
      },
    );
    return () => {
      void unlistenPromise.then((fn) => fn());
    };
  }, []);

  // Keep hidden Wayland IME input focused once the screen stream starts receiving frames.
  useEffect(() => {
    if (isScreen && hasFrame) {
      focusImeInput();
    }
  }, [isScreen, hasFrame]);

  const isSystemOrImeKey = (e: { isComposing: boolean; key: string; code: string }) =>
    composingRef.current ||
    e.isComposing ||
    e.key === 'Process' ||
    e.code === 'F11' ||
    (e.code === 'Escape' && isFullscreenRef.current) ||
    e.code.startsWith('AudioVolume') ||
    e.code.startsWith('Media') ||
    e.code.startsWith('Brightness');

  const isPlainCharKey = (e: { key: string; ctrlKey: boolean; altKey: boolean; metaKey: boolean }) =>
    e.key.length === 1 && !e.ctrlKey && !e.altKey && !e.metaKey;

  // Notify phone audio focus, keep IME focused, and provide window-level keyboard fallback.
  useEffect(() => {
    const onFocus = () => {
      if (isScreen) {
        focusImeInput();
        void api.setScreenAudioActive(streamId, true).catch(() => {});
      }
    };
    const onKeyDown = async (e: KeyboardEvent) => {
      if (e.code === 'F11' || (e.code === 'Escape' && isFullscreenRef.current)) {
        e.preventDefault();
        const win = getCurrentWindow();
        const next = e.code === 'F11' ? !(await win.isFullscreen()) : false;
        await win.setFullscreen(next);
        setIsFullscreen(next);
        return;
      }
      if (!isScreen || e.target === imeInputRef.current || isSystemOrImeKey(e)) return;
      focusImeInput();
      e.preventDefault();
      if (isPlainCharKey(e)) {
        void api.sendScreenText(streamId, e.key).catch(() => {});
      } else {
        void api
          .sendScreenKey(streamId, e.code, true, e.shiftKey, e.ctrlKey, e.altKey, e.metaKey)
          .catch(() => {});
      }
    };
    const onKeyUp = (e: KeyboardEvent) => {
      if (!isScreen || e.target === imeInputRef.current || isSystemOrImeKey(e) || isPlainCharKey(e)) {
        return;
      }
      void api
        .sendScreenKey(streamId, e.code, false, e.shiftKey, e.ctrlKey, e.altKey, e.metaKey)
        .catch(() => {});
    };
    window.addEventListener('focus', onFocus);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('keyup', onKeyUp);
    return () => {
      window.removeEventListener('focus', onFocus);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('keyup', onKeyUp);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isScreen, streamId]);

  const handleCanvasMouseDown = (e: MouseEvent<HTMLCanvasElement>) => {
    if (!isScreen) return;
    e.preventDefault();
    focusImeInput();
  };

  const handlePointerDown = (e: PointerEvent<HTMLCanvasElement>) => {
    if (!isScreen || (e.button !== 0 && e.button !== 2)) return;
    const pos = toPhonePoint(e.clientX, e.clientY, false);
    if (!pos) return;
    const maxX = Math.max(12, window.innerWidth - 16);
    const maxY = Math.max(44, window.innerHeight - 28);
    setImePos({
      x: Math.round(Math.max(8, Math.min(maxX, e.clientX))),
      y: Math.round(Math.max(42, Math.min(maxY, e.clientY))),
    });
    focusImeInput();
    if (e.button === 2 && rightClickBackRef.current) {
      void api.sendScreenNav(streamId, 'back').catch(() => {});
      return;
    }
    e.currentTarget.setPointerCapture(e.pointerId);
    activeDragRef.current = { pointerId: e.pointerId, button: e.button };
    buttonsRef.current = e.buttons;
    const action = e.button === 2 ? MOUSE_RIGHT_DOWN : MOUSE_LEFT_DOWN;
    void api
      .sendScreenMouse(streamId, action, buildModifierFlags(e.buttons, e), pos.x, pos.y, 0)
      .catch(() => {});
  };

  const handlePointerMove = (e: PointerEvent<HTMLCanvasElement>) => {
    if (!isScreen) return;
    const now = performance.now();
    if (now - lastMoveRef.current < 8) return;
    lastMoveRef.current = now;
    buttonsRef.current = e.buttons;
    const dragging = activeDragRef.current?.pointerId === e.pointerId && e.buttons !== 0;
    const pos = toPhonePoint(e.clientX, e.clientY, dragging);
    if (!pos) return;
    void api
      .sendScreenMouse(streamId, MOUSE_MOVE, buildModifierFlags(e.buttons, e), pos.x, pos.y, 0)
      .catch(() => {});
  };

  const finishPointerDrag = (e: PointerEvent<HTMLCanvasElement>) => {
    const active = activeDragRef.current;
    if (!active || active.pointerId !== e.pointerId) return;
    activeDragRef.current = null;
    if (!isScreen) return;
    focusImeInput();
    buttonsRef.current = e.buttons;
    const pos = toPhonePoint(e.clientX, e.clientY, true);
    if (!pos) return;
    const action = active.button === 2 ? MOUSE_RIGHT_UP : MOUSE_LEFT_UP;
    void api
      .sendScreenMouse(streamId, action, buildModifierFlags(e.buttons, e), pos.x, pos.y, 0)
      .catch(() => {});
  };

  const handleWheel = (e: WheelEvent<HTMLCanvasElement>) => {
    if (!isScreen) return;
    const pos = toPhonePoint(e.clientX, e.clientY, false);
    if (!pos) return;
    const isVertical = Math.abs(e.deltaY) >= Math.abs(e.deltaX);
    const rawDelta = isVertical ? e.deltaY : e.deltaX;
    if (rawDelta === 0) return;
    e.preventDefault();
    const flags = buildModifierFlags(buttonsRef.current, e);
    const action = isVertical
      ? e.deltaY < 0
        ? MOUSE_WHEEL_FORWARD
        : MOUSE_WHEEL_BACKWARD
      : e.deltaX < 0
        ? MOUSE_WHEEL_LEFT
        : MOUSE_WHEEL_RIGHT;
    // HyperOS MouseInputMsg.scroll uses Win32-like fine units (120 ≈ 0.4 cm on screen;
    // sending 1 moves only ~1/120 notch). Normalize DOM deltaMode to pixels and scale
    // so a standard 100–120 px wheel tick sends ~300–360 (~1.0–1.2 cm).
    const unitPx =
      e.deltaMode === 1 /* DOM_DELTA_LINE */
        ? 40
        : e.deltaMode === 2 /* DOM_DELTA_PAGE */
          ? 800
          : 1;
    const scroll = Math.max(
      1,
      Math.min(1200, Math.round(Math.abs(rawDelta * unitPx) * 3)),
    );
    void api.sendScreenMouse(streamId, action, flags, pos.x, pos.y, scroll).catch(() => {});
  };

  const forwardKey = (e: ReactKeyboardEvent<HTMLInputElement>, down: boolean) => {
    if (!isScreen || isSystemOrImeKey(e.nativeEvent) || isPlainCharKey(e)) return;
    if (down) e.preventDefault();
    void api
      .sendScreenKey(streamId, e.code, down, e.shiftKey, e.ctrlKey, e.altKey, e.metaKey)
      .catch(() => {});
  };

  const handleCompositionEnd = (e: CompositionEvent<HTMLInputElement>) => {
    composingRef.current = false;
    setPreedit('');
    const committed = e.data || e.currentTarget.value;
    e.currentTarget.value = '';
    if (committed && isScreen) {
      lastCommittedRef.current = { text: committed, at: performance.now() };
      void api.sendScreenText(streamId, committed).catch(() => {});
    }
  };

  const handleImeInput = (e: FormEvent<HTMLInputElement>) => {
    const native = e.nativeEvent as InputEvent;
    if (composingRef.current || native.isComposing) return;
    const val = e.currentTarget.value;
    e.currentTarget.value = '';
    if (!val || !isScreen) return;
    if (
      val === lastCommittedRef.current.text &&
      performance.now() - lastCommittedRef.current.at < 80
    ) {
      return;
    }
    void api.sendScreenText(streamId, val).catch(() => {});
  };

  const handleImePaste = (e: ClipboardEvent<HTMLInputElement>) => {
    if (!isScreen) return;
    const text = e.clipboardData?.getData('text');
    if (text) {
      e.preventDefault();
      void api.sendScreenText(streamId, text).catch(() => {});
    }
  };

  return {
    imeInputRef,
    imePos,
    preedit,
    dropping,
    dropError,
    handleCanvasMouseDown,
    handlePointerDown,
    handlePointerMove,
    finishPointerDrag,
    handleWheel,
    handleCompositionStart: () => {
      composingRef.current = true;
    },
    handleCompositionUpdate: (e: CompositionEvent<HTMLInputElement>) => setPreedit(e.data),
    handleCompositionEnd,
    handleImeInput,
    handleImePaste,
    handleImeKeyDown: (e: ReactKeyboardEvent<HTMLInputElement>) => forwardKey(e, true),
    handleImeKeyUp: (e: ReactKeyboardEvent<HTMLInputElement>) => forwardKey(e, false),
  };
}
