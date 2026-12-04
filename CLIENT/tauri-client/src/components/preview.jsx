import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useI18n } from "../i18n";

export default function Preview({ phoneConnected, feedActive, cameraEnabled, cameraActive, showPreview, previewExpired, audioActive = false, onFrameReceived, width, height, frameHandlerRef, flipH, flipV, rotation = 0 }) {
  const { t } = useI18n();
  const videoRef = useRef(null);
  const phoneConnectedRef = useRef(phoneConnected);
  const showPreviewRef = useRef(showPreview);
  const onFrameReceivedRef = useRef(onFrameReceived);
  const rotationRef = useRef(rotation);
  const hasReportedFrameRef = useRef(false);
  const hasLiveFrameRef = useRef(false);
  // When the last frame was painted. A frozen canvas would otherwise keep
  // hiding the placeholder forever, because `hasLiveFrame` only ever goes true.
  const lastFrameAtRef = useRef(0);
  const [hasLiveFrame, setHasLiveFrame] = useState(false);

  useEffect(() => {
    phoneConnectedRef.current = phoneConnected;
  }, [phoneConnected]);

  useEffect(() => {
    rotationRef.current = rotation;
  }, [rotation]);

  useEffect(() => {
    showPreviewRef.current = showPreview;
    onFrameReceivedRef.current = onFrameReceived;
    if (!showPreview) {
      hasLiveFrameRef.current = false;
      lastFrameAtRef.current = 0;
      setHasLiveFrame(false);
      hasReportedFrameRef.current = false;
    }
  }, [showPreview, onFrameReceived]);

  // A picture that stopped arriving is not a live preview. Without this the
  // canvas would keep showing the last frame (or a blank one) and the
  // placeholder — the only thing that explains the state — would stay hidden.
  useEffect(() => {
    if (!showPreview || !hasLiveFrame) return;
    const timer = setInterval(() => {
      if (Date.now() - lastFrameAtRef.current > 3000) {
        hasLiveFrameRef.current = false;
        setHasLiveFrame(false);
      }
    }, 1000);
    return () => clearInterval(timer);
  }, [showPreview, hasLiveFrame]);

  useEffect(() => {
    if (!feedActive) {
      hasLiveFrameRef.current = false;
      setHasLiveFrame(false);
    }
  }, [feedActive]);

  useEffect(() => {
    let decoding = false;
    let disposed = false;
    let pendingFrame = null;
    let cachedCtx = null;
    let cachedCanvas = null;

    const ackFrame = (frameId) => {
      invoke("preview_frame_ack", { frameId }).catch((error) => {
        console.error("Failed to acknowledge preview frame:", error);
      });
    };

    const drainFrames = async (initialFrame) => {
      decoding = true;
      let current = initialFrame;
      try {
        while (current) {
          let bitmap;
          try {
            if (!disposed && phoneConnectedRef.current && showPreviewRef.current && current.bytes.byteLength > 4) {
              bitmap = await createImageBitmap(
                new Blob([current.bytes.subarray(4)], { type: "image/jpeg" }),
              );
              if (
                !disposed &&
                phoneConnectedRef.current &&
                showPreviewRef.current &&
                videoRef.current
              ) {
                const canvas = videoRef.current;
                // Matches the rotation the Rust side applies to the virtual
                // camera, so the preview and what other apps see agree.
                const rotation = rotationRef.current;
                const quarterTurn = rotation === 90 || rotation === 270;
                const targetW = quarterTurn ? bitmap.height : bitmap.width;
                const targetH = quarterTurn ? bitmap.width : bitmap.height;
                // A degenerate bitmap would size the canvas to nothing, which
                // looks exactly like "no picture at all" once the placeholder
                // is out of the way. Keep the placeholder in that case.
                if (targetW > 0 && targetH > 0) {
                  if (canvas.width !== targetW || canvas.height !== targetH) {
                    canvas.width = targetW;
                    canvas.height = targetH;
                  }
                  if (cachedCanvas !== canvas) {
                    cachedCanvas = canvas;
                    cachedCtx = canvas.getContext("2d", { alpha: false });
                  }
                  if (cachedCtx) {
                    if (rotation === 90) {
                      // (x, y) -> (targetW - y, x): clockwise.
                      cachedCtx.setTransform(0, 1, -1, 0, targetW, 0);
                    } else if (rotation === 270) {
                      // (x, y) -> (y, targetH - x): counter-clockwise.
                      cachedCtx.setTransform(0, -1, 1, 0, 0, targetH);
                    } else {
                      cachedCtx.setTransform(1, 0, 0, 1, 0, 0);
                    }
                    cachedCtx.drawImage(bitmap, 0, 0);
                  }
                  lastFrameAtRef.current = Date.now();
                  if (!hasLiveFrameRef.current) {
                    hasLiveFrameRef.current = true;
                    setHasLiveFrame(true);
                  }
                  if (!hasReportedFrameRef.current) {
                    hasReportedFrameRef.current = true;
                    onFrameReceivedRef.current?.();
                  }
                }
              }
            }
          } catch (error) {
            console.error("Failed to render preview frame:", error);
          } finally {
            bitmap?.close();
            ackFrame(current.frameId);
          }
          current = pendingFrame;
          pendingFrame = null;
        }
      } finally {
        decoding = false;
      }
    };

    // Home creates a new Tauri Channel for every sender session (a Channel can
    // only be used once) and forwards its messages to this handler.
    frameHandlerRef.current = (buffer) => {
      const bytes = buffer instanceof ArrayBuffer
        ? new Uint8Array(buffer)
        : new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
      if (bytes.byteLength <= 4) {
        return;
      }
      const frameId = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
        .getUint32(0, true);
      if (disposed || !phoneConnectedRef.current || !showPreviewRef.current) {
        ackFrame(frameId);
        return;
      }
      if (decoding) {
        // Keep only the newest waiting frame so we overlap decode & encode
        // without ever building a latency queue.
        if (pendingFrame) ackFrame(pendingFrame.frameId);
        pendingFrame = { frameId, bytes };
        return;
      }
      drainFrames({ frameId, bytes });
    };

    return () => {
      disposed = true;
      if (pendingFrame) {
        ackFrame(pendingFrame.frameId);
        pendingFrame = null;
      }
      frameHandlerRef.current = null;
      cachedCtx = null;
      cachedCanvas = null;
      if (videoRef.current) {
        videoRef.current.width = 0;
        videoRef.current.height = 0;
      }
    };
  }, [frameHandlerRef]);

  const placeholderTitle = previewExpired
    ? t("preview.paused")
    : phoneConnected
      ? t("preview.connecting")
      : cameraActive
        ? t("preview.vcStarted")
        : t("preview.connectPhone");
  const placeholderSubtitle = previewExpired
    ? audioActive
      ? t("preview.pausedAudioSub")
      : t("preview.pausedSub")
    : phoneConnected
      ? t("preview.waitingFeed")
      : cameraActive
        ? t("preview.cameraActive")
        : "";

  return (
    <div
      id="videoStreamDiv"
      className={`${showPreview || cameraEnabled || previewExpired ? "flex" : "hidden"} relative w-full h-full items-center justify-center`}
    >
      {/* Always mounted, and painted underneath the canvas. If the canvas is
          ever zero-sized or never painted, the reason stays on screen instead
          of leaving an unexplained black rectangle. */}
      <div className="absolute inset-0 flex items-center justify-center rounded-2xl border border-slate-700/50 bg-[#181818]">
        {!(showPreview && hasLiveFrame) && (
          <div className="w-4/5 bg-[#1b1f2b] px-6 py-5 text-center">
            <div className="text-lg font-medium text-slate-200 sm:text-2xl">
              {placeholderTitle}
            </div>
            {placeholderSubtitle && (
              <div className="mt-2 text-sm text-blue-300 sm:text-base">
                {placeholderSubtitle}
              </div>
            )}
          </div>
        )}
      </div>
      <canvas
        ref={videoRef}
        id="videoStream"
        className={`${showPreview && hasLiveFrame ? "relative z-10 block" : "hidden"} max-w-full max-h-full rounded-2xl border border-slate-700/50 video-glow object-contain transition-all duration-500`}
        style={{ transform: `scale(${flipH ? -1 : 1}, ${flipV ? -1 : 1})` }}
        aria-label={t("preview.aria")}
      />
    </div>
  );
}
