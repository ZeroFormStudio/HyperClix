import { useRef, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { api, formatLinkBadge } from '../lib/api';
import { RESIZE_HANDLES, computeCanvasDisplaySize } from '../lib/viewerGeometry';
import { ViewerToolbar } from '../components/ViewerToolbar';
import { useI18n } from '../lib/i18n';
import { useViewerStream } from './viewer/useViewerStream';
import { useViewerInput } from './viewer/useViewerInput';
import { ViewerOverlays } from './viewer/ViewerOverlays';

interface ViewerWindowProps {
  streamId: string;
}

export function ViewerWindow({ streamId }: ViewerWindowProps) {
  const { t } = useI18n();
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);

  const [hudVisible, setHudVisible] = useState(false);
  const [toolbarVisible, setToolbarVisible] = useState(false);

  const stream = useViewerStream({ streamId, canvasRef, stageRef });
  const input = useViewerInput({
    streamId,
    isScreen: stream.isScreen,
    hasFrame: stream.hasFrame,
    canvasRef,
    phoneDimsRef: stream.phoneDimsRef,
    isFullscreenRef: stream.isFullscreenRef,
    setIsFullscreen: stream.setIsFullscreen,
    lastGainBpRef: stream.lastGainBpRef,
  });

  const canvasDisplaySize = computeCanvasDisplaySize(stream.viewportSize, stream.phoneDims);
  const volPercent = Math.round(stream.gainBp / 100);
  const linkBadge = formatLinkBadge(stream.bootstrap?.meta.link_kind) || null;
  const primaryTitle =
    stream.bootstrap?.meta.kind === 'screen'
      ? stream.bootstrap.meta.app_name ||
        (stream.isAppWindow ? stream.bootstrap.package : t('viewer.phoneDesktop'))
      : t('viewer.phoneCamera');
  const deviceLabel = stream.bootstrap?.device_name?.trim();
  const title =
    deviceLabel && deviceLabel.toLowerCase() !== primaryTitle.toLowerCase()
      ? `${primaryTitle} · ${deviceLabel}`
      : primaryTitle;

  return (
    <div
      onPointerMove={(e) => {
        if (stream.isFullscreen) setToolbarVisible(e.clientY <= 52);
      }}
      onMouseLeave={() => {
        if (stream.isFullscreen) setToolbarVisible(false);
      }}
      className="relative w-full h-full bg-[#08090a] overflow-hidden flex flex-col select-none"
    >
      {/* Frameless edge/corner resize handles for standard Wayland/X11 floating desktops */}
      {!stream.isFullscreen &&
        RESIZE_HANDLES.map(({ dir, className }) => (
          <div
            key={dir}
            onPointerDown={(e) => {
              if (e.button !== 0) return;
              e.stopPropagation();
              void getCurrentWindow().startResizeDragging(dir).catch(() => {});
            }}
            className={`absolute z-30 ${className}`}
          />
        ))}

      <ViewerToolbar
        visible={!stream.isFullscreen || toolbarVisible || !stream.hasFrame}
        isFullscreen={stream.isFullscreen}
        isScreen={stream.isScreen}
        title={title}
        viewportWidth={stream.viewportSize.width}
        volPercent={volPercent}
        hudVisible={hudVisible}
        onMouseEnter={() => {
          if (stream.isFullscreen) setToolbarVisible(true);
        }}
        onNav={(action) => void api.sendScreenNav(streamId, action).catch(() => {})}
        onVolume={(deltaBp) => stream.applyVolume(stream.gainBp + deltaBp)}
        onToggleMute={stream.toggleMute}
        onToggleHud={() => setHudVisible((v) => !v)}
        onToggleFullscreen={() => void stream.toggleFullscreen()}
        onClose={() => void stream.handleClose()}
      />

      <div
        ref={stageRef}
        className="relative flex-1 min-h-0 w-full flex items-center justify-center overflow-hidden"
      >
        {/* In-viewport hidden input for native Wayland CJK IME composition */}
        <input
          ref={input.imeInputRef}
          type="text"
          tabIndex={0}
          aria-label={t('viewer.imeLabel')}
          autoComplete="off"
          autoCorrect="off"
          autoCapitalize="off"
          spellCheck={false}
          className="fixed opacity-0 pointer-events-none border-0 p-0 m-0 bg-transparent text-transparent caret-transparent"
          style={{
            left: `${input.imePos.x}px`,
            top: `${input.imePos.y}px`,
            width: '2px',
            height: '20px',
            zIndex: 0,
          }}
          onCompositionStart={input.handleCompositionStart}
          onCompositionUpdate={input.handleCompositionUpdate}
          onCompositionEnd={input.handleCompositionEnd}
          onInput={input.handleImeInput}
          onPaste={input.handleImePaste}
          onKeyDown={input.handleImeKeyDown}
          onKeyUp={input.handleImeKeyUp}
        />

        {/* WebGL2 NV12/YUV420P Canvas tightly sized to exact video aspect ratio */}
        <canvas
          ref={canvasRef}
          onMouseDown={input.handleCanvasMouseDown}
          onPointerDown={input.handlePointerDown}
          onPointerMove={input.handlePointerMove}
          onPointerUp={input.finishPointerDrag}
          onPointerCancel={input.finishPointerDrag}
          onWheel={input.handleWheel}
          onContextMenu={(e) => e.preventDefault()}
          style={
            canvasDisplaySize
              ? { width: `${canvasDisplaySize.width}px`, height: `${canvasDisplaySize.height}px` }
              : { width: '100%', height: '100%' }
          }
          className="relative z-10 block shrink-0 cursor-default"
        />

        <ViewerOverlays
          hasFrame={stream.hasFrame}
          fatalError={stream.fatalError}
          preedit={input.preedit}
          hudVisible={hudVisible}
          stats={stream.stats}
          linkBadge={linkBadge}
          isScreen={stream.isScreen}
          volPercent={volPercent}
          gainBp={stream.gainBp}
          dropping={input.dropping}
          dropError={input.dropError}
          onClose={() => void stream.handleClose()}
        />
      </div>
    </div>
  );
}
