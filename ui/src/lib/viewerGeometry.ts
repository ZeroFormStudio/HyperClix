export interface Dimensions {
  width: number;
  height: number;
}

export interface Point {
  x: number;
  y: number;
}

type ResizeAnchor = 'width' | 'height' | 'contain' | 'orientation';

type ResizeDir =
  | 'East'
  | 'North'
  | 'NorthEast'
  | 'NorthWest'
  | 'South'
  | 'SouthEast'
  | 'SouthWest'
  | 'West';

// MouseAction codes matching hyperclixd/src/media.rs
export const MOUSE_LEFT_DOWN = 0;
export const MOUSE_LEFT_UP = 1;
export const MOUSE_RIGHT_DOWN = 2;
export const MOUSE_RIGHT_UP = 3;
export const MOUSE_MOVE = 5;
export const MOUSE_WHEEL_FORWARD = 6;
export const MOUSE_WHEEL_BACKWARD = 7;
export const MOUSE_WHEEL_LEFT = 8;
export const MOUSE_WHEEL_RIGHT = 9;

export const RESIZE_HANDLES: ReadonlyArray<{
  dir: ResizeDir;
  className: string;
}> = [
  { dir: 'North', className: 'top-0 left-2 right-2 h-[3px] cursor-ns-resize' },
  { dir: 'South', className: 'bottom-0 left-2 right-2 h-[3px] cursor-ns-resize' },
  { dir: 'West', className: 'left-0 top-2 bottom-2 w-[3px] cursor-ew-resize' },
  { dir: 'East', className: 'right-0 top-2 bottom-2 w-[3px] cursor-ew-resize' },
  { dir: 'NorthWest', className: 'top-0 left-0 w-2 h-2 cursor-nwse-resize' },
  { dir: 'NorthEast', className: 'top-0 right-0 w-2 h-2 cursor-nesw-resize' },
  { dir: 'SouthWest', className: 'bottom-0 left-0 w-2 h-2 cursor-nesw-resize' },
  { dir: 'SouthEast', className: 'bottom-0 right-0 w-2 h-2 cursor-nwse-resize' },
];

/** Compute exact CSS dimensions of the `<canvas>` that tightly fit `video` inside `viewport`. */
export function computeCanvasDisplaySize(
  viewport: Dimensions,
  video: Dimensions,
): Dimensions | null {
  if (viewport.width <= 0 || viewport.height <= 0 || video.width <= 0 || video.height <= 0) {
    return null;
  }
  const scale = Math.min(viewport.width / video.width, viewport.height / video.height);
  return {
    width: Math.max(1, Math.floor(video.width * scale)),
    height: Math.max(1, Math.floor(video.height * scale)),
  };
}

/**
 * Map logical CSS pointer/drop coordinates to phone display coordinates.
 * When `clamp` is false, coordinates outside the rendered video rectangle return `null`
 * so letterbox margins never leak clicks or drops into the phone screen.
 */
export function mapClientToPhone(
  clientX: number,
  clientY: number,
  rect: DOMRect,
  video: Dimensions,
  clamp = false,
): Point | null {
  if (video.width <= 0 || video.height <= 0 || rect.width <= 0 || rect.height <= 0) {
    return null;
  }
  const scale = Math.min(rect.width / video.width, rect.height / video.height);
  const drawW = video.width * scale;
  const drawH = video.height * scale;
  const offsetX = rect.left + (rect.width - drawW) / 2;
  const offsetY = rect.top + (rect.height - drawH) / 2;

  if (
    !clamp &&
    (clientX < offsetX ||
      clientX >= offsetX + drawW ||
      clientY < offsetY ||
      clientY >= offsetY + drawH)
  ) {
    return null;
  }

  return {
    x: Math.max(0, Math.min(video.width - 1, Math.round((clientX - offsetX) / scale))),
    y: Math.max(0, Math.min(video.height - 1, Math.round((clientY - offsetY) / scale))),
  };
}

export function isAspectSynced(
  viewport: Dimensions,
  video: Dimensions,
  tolerancePx = 2.5,
): boolean {
  if (video.width <= 0 || video.height <= 0 || viewport.width <= 0 || viewport.height <= 0) {
    return true;
  }
  const expectedW = (viewport.height * video.width) / video.height;
  const expectedH = (viewport.width * video.height) / video.width;
  return (
    Math.abs(viewport.width - expectedW) <= tolerancePx ||
    Math.abs(viewport.height - expectedH) <= tolerancePx
  );
}

/**
 * Compute phone-native virtual display pixels for a standalone App window resize.
 * Anchors the longer edge to the connected phone's reported physical resolution (`nativePhone`)
 * instead of desktop CSS/DPR pixels so Android's effective DPI stays constant while
 * changing aspect ratio.
 */
export function computeAppResizeDims(
  viewport: Dimensions,
  nativePhone: Dimensions,
): Dimensions | null {
  if (
    viewport.width <= 0 ||
    viewport.height <= 0 ||
    nativePhone.width <= 0 ||
    nativePhone.height <= 0
  ) {
    return null;
  }
  const baseLong = Math.max(nativePhone.width, nativePhone.height);
  const even = (v: number) => Math.floor(Math.max(320, Math.min(baseLong, Math.round(v))) / 2) * 2;
  const ratio = viewport.width / viewport.height;
  if (ratio <= 1) {
    return { width: even(baseLong * ratio), height: even(baseLong) };
  }
  return { width: even(baseLong), height: even(baseLong / ratio) };
}

export function detectResizeAnchor(
  prevViewport: Dimensions,
  curViewport: Dimensions,
): Exclude<ResizeAnchor, 'orientation'> {
  const dw = Math.abs(curViewport.width - prevViewport.width);
  const dh = Math.abs(curViewport.height - prevViewport.height);
  if (dw > dh + 4) return 'width';
  if (dh > dw + 4) return 'height';
  return 'contain';
}

export function didOrientationFlip(prev: Dimensions, next: Dimensions): boolean {
  return (
    prev.width > 0 &&
    prev.height > 0 &&
    (next.width > next.height) !== (prev.width > prev.height)
  );
}

export function buildModifierFlags(
  buttons: number,
  mods: { ctrlKey?: boolean; shiftKey?: boolean; metaKey?: boolean },
): number {
  let flags = 0;
  if (buttons & 1) flags |= 1; // LEFT_HELD
  if (buttons & 2) flags |= 512; // RIGHT_HELD
  if (mods.ctrlKey) flags |= 1024;
  if (mods.shiftKey) flags |= 2048;
  if (mods.metaKey) flags |= 16384;
  return flags;
}
