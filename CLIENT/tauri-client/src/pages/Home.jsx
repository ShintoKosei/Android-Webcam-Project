import "../App.css";
import { getVersion } from "@tauri-apps/api/app";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { load } from "@tauri-apps/plugin-store";
import { openUrl } from "@tauri-apps/plugin-opener";
import Preview from "../components/preview";
import { useI18n } from "../i18n";

/**
 * Parses a "1920x1080" string into { width, height }, falling back to `prev`
 * when the stored value is missing or malformed. Only landscape values are
 * persisted; the portrait camera is derived from it at runtime.
 */
function parseResolution(value, prev) {
  const [width, height] = String(value ?? "")
    .split("x")
    .map(Number);
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    return prev;
  }
  return { width, height };
}

/**
 * Every key the stats panel can read. Kept in one place and spread into the
 * poll result, because the previous version copied field by field and quietly
 * dropped whatever had been added since — which is why "encode", "frame" and
 * the decode timings showed a dash instead of a number.
 */
const EMPTY_STATS = {
  mobile_cpu_percent: null,
  mobile_battery_temp_c: null,
  mobile_battery_level_percent: null,
  mobile_is_charging: null,
  mobile_fps: null,
  mobile_bandwidth_mbps: null,
  mobile_frame_bytes: null,
  mobile_capture_fps: null,
  mobile_encode_ms: null,
  mobile_encoder: null,
  mobile_fps_range: null,
  client_cpu_percent: null,
  client_fps: null,
  client_rx_mbps: null,
  client_decode_ms: null,
  client_process_ms: null,
  client_latency_ms: null,
};

function Home() {
  const { t, language, setLanguage } = useI18n();

  //app-version
  const [appVersion, setAppVersion] = useState("");

  // connection settings
  const [mode, setMode] = useState("usb");
  const [phoneIP, setPhoneIP] = useState("127.0.0.1");
  const [preferencesLoaded, setPreferencesLoaded] = useState(false);
  const [flipH, setFlipH] = useState(false);
  const [flipV, setFlipV] = useState(false);
  const [showStats, setShowStats] = useState(true);

  // Audio output settings (WASAPI via cpal, RTSP mode only)
  const [audioEnabled, setAudioEnabled] = useState(false);
  const [audioDevices, setAudioDevices] = useState([]);
  const [audioDevice, setAudioDevice] = useState("");
  const [audioVolume, setAudioVolume] = useState(1.0);
  const [audioMuted, setAudioMuted] = useState(false);
  const [audioDelayMs, setAudioDelayMs] = useState(0);
  const [audioStats, setAudioStats] = useState(null);

  // Latency & transport settings (Low Latency Mode defaults ON)
  const [lowLatencyMode, setLowLatencyMode] = useState(true);
  const [rtspTransport, setRtspTransport] = useState("auto");
  const [showLatencyOverlay, setShowLatencyOverlay] = useState(false);
  const [latencyStats, setLatencyStats] = useState(null);

  const [streamProtocol, setStreamProtocol] = useState("mjpeg");
  const [httpPort, setHttpPort] = useState("8080");
  const [rtspPort, setRtspPort] = useState("8554");
  const [serverURL, setServerURL] = useState(`http://${phoneIP}:${httpPort}`);
  const [syncInterval, setSyncInterval] = useState(3000);
  // Upper bound on frames forwarded to the virtual camera; 0 follows the phone.
  const [frameRate, setFrameRate] = useState(0);

  // connection states and indicators
  const [toast, setToast] = useState({
    message: "",
    isError: false,
    visible: false,
  });
  // Status text is kept as a translation key (plus optional variables) so a
  // language switch also retranslates whatever the app is currently showing.
  const [status, setStatus] = useState({
    key: "status.ready",
    vars: null,
    state: "idle",
  });
  const [isConnected, setIsConnected] = useState(false);
  const [modeIndicator, setModeIndicator] = useState("standby");
  const [vc, setVc] = useState(false);
  const [previewActive, setPreviewActive] = useState(false);
  const [feedActive, setFeedActive] = useState(false);
  const [decoderMode, setDecoderMode] = useState("none");
  // What the user asked for, as opposed to `decoderMode`, which is what the
  // current session actually ended up using.
  const [decoderPref, setDecoderPref] = useState("auto");
  const [stats, setStats] = useState(EMPTY_STATS);

  // UI states
  const [connectButtonText, setConnectButtonText] = useState("common.connect");
  const [connectButtonDisable, setConnectButtonDisable] = useState(false);

  //devices
  const [devices, setDevices] = useState([]);
  const [devicesLoading, setDevicesLoading] = useState(false);
  const [wifiScanning, setWifiScanning] = useState(false);
  const [wifiDevices, setWifiDevices] = useState([]);
  const [wifiDeviceState, setWifiDeviceState] = useState({});
  const [wifiScanError, setWifiScanError] = useState("");
  const [lastWifiDevice, setLastWifiDevice] = useState(null);
  const scanSequenceRef = useRef(0);
  // settings
  const [deviceFeatures, setDeviceFeatures] = useState(null);
  const [deviceSettings, setDeviceSettings] = useState({
    focus_mode: 0,
    focus_distance: 0,
    exposure_index: 1,
    zoom: 1.0,
    stream_quality: 100,
    resolution_str: "1280x720",
    camera: "back",
  });

  const [virtualCamActive, setVirtualCamActive] = useState(false);
  // The virtual camera's real state, straight from softcam. The `vc` toggle is
  // only the user's intent: softcam refuses to create a second instance while a
  // camera application still holds the previous one, so a resolution or
  // orientation change can fail and leave no camera behind while the toggle
  // still says "started".
  const [camStatus, setCamStatus] = useState(null);
  const camRunning = camStatus?.running ?? false;
  const [streamData, setStreamData] = useState({ width: 1280, height: 720 });
  // Orientation of the virtual camera's output. The phone always streams in
  // its sensor's landscape orientation; a portrait camera is produced here by
  // swapping the dimensions and rotating every frame 90°.
  const [orientation, setOrientation] = useState("landscape");

  const [showControls, setShowControls] = useState(false);
  const [resolutions, setResolutions] = useState([]);
  const [camera, setCamera] = useState("back");
  const [isFlashOn, setFlashOn] = useState(false);
  const [manualFocus, setManualFocus] = useState(false);
  const [focusMode, setFocusMode] = useState("0");
  const [manualFocusValue, setManualFocusValue] = useState(0);
  const [exposure, setExposure] = useState({
    value: 0,
    min: 0,
    max: 0,
    disabled: true,
  });

  // A Tauri Channel is single-use: each start_sender call creates a fresh
  // channel on the Rust side (its message counter restarts at 0) and the JS
  // Channel only delivers messages in index order, then unregisters itself
  // when the Rust side drops. Reusing one JS Channel therefore worked for the
  // first sender session and silently dropped every frame after that. So we
  // make a new Channel per start_sender and forward its messages to whatever
  // handler <Preview> has registered in previewHandlerRef.
  const previewHandlerRef = useRef(null);
  const createPreviewChannel = () => {
    const channel = new Channel();
    channel.onmessage = (message) => previewHandlerRef.current?.(message);
    return channel;
  };
  const syncSettingsInterval = useRef(null);
  // Only pull the phone's frame-rate cap once per connection: the poll below
  // runs every few seconds and would otherwise fight the local dropdown.
  const fpsSyncedRef = useRef(false);
  const syncFeaturesInterval = useRef(null);
  const debounceRef = useRef(null);
  const settingsStore = useRef(null);
  const firstModeEffect = useRef(true);
  const streamConfigRef = useRef(null);
  const feedActiveRef = useRef(false);
  // Set while a resolution change is in flight: the phone refuses to resize
  // until its RTSP camera is gone, and it only lets go once nobody holds an
  // activity lease, so the demand loop has to be held off in between.
  const resizePausedRef = useRef(false);
  const feedTransitionRef = useRef(false);
  const feedSyncInFlightRef = useRef(false);
  const senderRetryAtRef = useRef(0);
  const senderRetryCountRef = useRef(0);
  const senderRetryBlockedRef = useRef(false);
  const senderStartedAtRef = useRef(0);
  const cameraUseCandidateRef = useRef(false);
  const cameraUseCandidateSinceRef = useRef(0);
  const cameraDemandRef = useRef(false);
  const lastCameraUseRef = useRef(null);
  const lastStableCameraUseRef = useRef(false);
  const lastFeedDemandRef = useRef(null);
  const previewTimerRef = useRef(null);
  const activityClientIdRef = useRef(null);
  const activityBaseRef = useRef(null);
  const activityLastSentRef = useRef(0);
  const activityLeaseActiveRef = useRef(false);
  const activityRequestRef = useRef(null);
  const phoneDisconnectingRef = useRef(false);

  const logDiagnostic = (event, details = {}) => {
    const message = JSON.stringify({ at: new Date().toISOString(), event, ...details });
    console.info("[AWC virtual camera]", message);
    invoke("write_diagnostic_log", { message }).catch((error) => {
      console.warn("Could not save virtual camera diagnostics:", error);
    });
  };

  // Tracking interaction state via refs to avoid stale closures in setInterval
  const isDraggingFocus = useRef(false);
  const isDraggingExposure = useRef(false);
  const isDraggingZoom = useRef(false);

  const toastDiv = document.getElementById("toast");

  useEffect(() => {
    getVersion().then((v) => {
      setAppVersion(v);
      getCurrentWindow().setTitle(`AWC v${v}`);
    });
  }, []);

  useEffect(() => {
    const loadPreferences = async () => {
      try {
        const store = await load("settings.json", { autoSave: false });
        settingsStore.current = store;
        const savedFlip = await store.get("flip");
        if (savedFlip && typeof savedFlip === "object") {
          setFlipH(!!savedFlip.h);
          setFlipV(!!savedFlip.v);
        }
        const savedShowStats = await store.get("showStats");
        if (typeof savedShowStats === "boolean") setShowStats(savedShowStats);
        const savedAudio = await store.get("audio");
        if (savedAudio && typeof savedAudio === "object") {
          if (typeof savedAudio.enabled === "boolean") setAudioEnabled(savedAudio.enabled);
          if (typeof savedAudio.device === "string") setAudioDevice(savedAudio.device);
          if (typeof savedAudio.volume === "number" && Number.isFinite(savedAudio.volume)) {
            setAudioVolume(savedAudio.volume);
          }
          if (typeof savedAudio.muted === "boolean") setAudioMuted(savedAudio.muted);
          if (typeof savedAudio.delayMs === "number" && Number.isFinite(savedAudio.delayMs)) {
            setAudioDelayMs(Math.round(savedAudio.delayMs));
          }
        }
        const savedLowLatency = await store.get("lowLatencyMode");
        if (typeof savedLowLatency === "boolean") setLowLatencyMode(savedLowLatency);
        const savedTransport = await store.get("rtspTransport");
        if (savedTransport === "auto" || savedTransport === "tcp" || savedTransport === "udp") {
          setRtspTransport(savedTransport);
        }
        const savedOverlay = await store.get("showLatencyOverlay");
        if (typeof savedOverlay === "boolean") setShowLatencyOverlay(savedOverlay);
        const savedOrientation = await store.get("orientation");
        if (
          savedOrientation === "portrait" ||
          savedOrientation === "portrait-reverse" ||
          savedOrientation === "landscape"
        ) {
          setOrientation(savedOrientation);
        }
        const savedCameraResolution = await store.get("cameraResolution");
        if (typeof savedCameraResolution === "string") {
          setStreamData((prev) => parseResolution(savedCameraResolution, prev));
        }
        const savedFrameRate = await store.get("frameRate");
        if (typeof savedFrameRate === "number" && savedFrameRate >= 0) {
          setFrameRate(savedFrameRate);
        }
        const savedDecoderPref = await store.get("decoderPreference");
        if (
          savedDecoderPref === "hardware" ||
          savedDecoderPref === "software" ||
          savedDecoderPref === "auto"
        ) {
          setDecoderPref(savedDecoderPref);
        }
        const savedMode = await store.get("connectionMode");
        const savedIP = await store.get("phoneIP");
        const lastWifiDevice = await store.get("lastWifiDevice");
        setLastWifiDevice(lastWifiDevice || null);
        const initialMode = savedMode === "wifi" ? "wifi" : "usb";

        setMode(initialMode);
        setPhoneIP(
          initialMode === "usb"
            ? "127.0.0.1"
            : typeof lastWifiDevice?.ip === "string" && lastWifiDevice.ip.trim()
              ? lastWifiDevice.ip
              : typeof savedIP === "string" && savedIP.trim()
                ? savedIP
                : "192.168.31.12",
        );
      } catch (error) {
        console.error("Could not load connection preferences:", error);
      } finally {
        setPreferencesLoaded(true);
      }
    };

    loadPreferences();
  }, []);

  useEffect(() => {
    if (!preferencesLoaded || !settingsStore.current) return;

    const savePreferences = async () => {
      await settingsStore.current.set("connectionMode", mode);
      await settingsStore.current.set("phoneIP", phoneIP);
      await settingsStore.current.save();
    };

    savePreferences().catch((error) =>
      console.error("Could not save connection preferences:", error),
    );
  }, [mode, phoneIP, preferencesLoaded]);

  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("set_flip", { horizontal: flipH, vertical: flipV }).catch((e) =>
      console.error("set_flip failed:", e),
    );
    const store = settingsStore.current;
    if (store) {
      store
        .set("flip", { h: flipH, v: flipV })
        .then(() => store.save())
        .catch((e) => console.error("Could not save flip settings:", e));
    }
  }, [flipH, flipV, preferencesLoaded]);

  useEffect(() => {
    if (!preferencesLoaded) return;
    const store = settingsStore.current;
    if (store) {
      store
        .set("showStats", showStats)
        .then(() => store.save())
        .catch((e) => console.error("Could not save stats visibility setting:", e));
    }
  }, [showStats, preferencesLoaded]);

  const refreshAudioDevices = async () => {
    try {
      const list = await invoke("list_audio_devices");
      setAudioDevices(Array.isArray(list) ? list : []);
    } catch (error) {
      console.error("Failed to list audio devices:", error);
    }
  };

  useEffect(() => {
    refreshAudioDevices();
  }, []);

  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("set_audio_enabled", { enabled: audioEnabled }).catch((e) =>
      console.error("set_audio_enabled failed:", e),
    );
    invoke("set_audio_device", { deviceName: audioDevice || null }).catch((e) =>
      console.error("set_audio_device failed:", e),
    );
    invoke("set_audio_volume", { volume: audioVolume }).catch((e) =>
      console.error("set_audio_volume failed:", e),
    );
    invoke("set_audio_muted", { muted: audioMuted }).catch((e) =>
      console.error("set_audio_muted failed:", e),
    );
    invoke("set_audio_delay_ms", { delayMs: audioDelayMs }).catch((e) =>
      console.error("set_audio_delay_ms failed:", e),
    );
    const store = settingsStore.current;
    if (store) {
      store
        .set("audio", {
          enabled: audioEnabled,
          device: audioDevice,
          volume: audioVolume,
          muted: audioMuted,
          delayMs: audioDelayMs,
        })
        .then(() => store.save())
        .catch((e) => console.error("Could not save audio settings:", e));
    }
  }, [audioEnabled, audioDevice, audioVolume, audioMuted, audioDelayMs, preferencesLoaded]);

  // The microphone belongs to the phone, so the toggle has to reach it too.
  // Without this the desktop switch would only control local playback while the
  // phone kept capturing (or stayed silent) on its own.
  const audioMirrorRef = useRef(null);
  useEffect(() => {
    if (!isConnected || streamProtocol !== "rtsp") {
      audioMirrorRef.current = null;
      return;
    }
    const next = { enabled: !!audioEnabled, muted: !!audioMuted };
    const previous = audioMirrorRef.current;
    if (previous && previous.enabled === next.enabled && previous.muted === next.muted) {
      return;
    }
    const base = activityBaseRef.current || serverURL;
    audioMirrorRef.current = next;
    fetchUrl(`${base}/audio`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(next),
      timeoutMs: 2000,
    }).catch(() => {
      // Phone unreachable or an older build without /audio: retry next change.
      audioMirrorRef.current = null;
    });
  }, [isConnected, streamProtocol, audioEnabled, audioMuted, serverURL]);

  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("set_low_latency_mode", { enabled: lowLatencyMode }).catch((e) =>
      console.error("set_low_latency_mode failed:", e),
    );
    invoke("set_rtsp_transport", { mode: rtspTransport }).catch((e) =>
      console.error("set_rtsp_transport failed:", e),
    );
    const store = settingsStore.current;
    if (store) {
      Promise.all([
        store.set("lowLatencyMode", lowLatencyMode),
        store.set("rtspTransport", rtspTransport),
        store.set("showLatencyOverlay", showLatencyOverlay),
      ])
        .then(() => store.save())
        .catch((e) => console.error("Could not save latency settings:", e));
    }
  }, [lowLatencyMode, rtspTransport, showLatencyOverlay, preferencesLoaded]);

  useEffect(() => {
    if (!preferencesLoaded) return;
    const store = settingsStore.current;
    if (store) {
      store
        .set("orientation", orientation)
        .then(() => store.save())
        .catch((e) => console.error("Could not save camera orientation:", e));
    }
  }, [orientation, preferencesLoaded]);

  // Remember the phone's capture size (always landscape), so the virtual camera
  // comes back at the same size next launch instead of 720p.
  useEffect(() => {
    if (!preferencesLoaded) return;
    const store = settingsStore.current;
    if (store) {
      store
        .set("cameraResolution", `${streamData.width}x${streamData.height}`)
        .then(() => store.save())
        .catch((e) => console.error("Could not save camera resolution:", e));
    }
  }, [streamData.width, streamData.height, preferencesLoaded]);

  // The cap lives in Rust so it applies to whichever sender session is
  // running and can change mid-stream without restarting the feed.
  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("set_target_fps", { fps: frameRate }).catch((e) =>
      console.error("set_target_fps failed:", e),
    );
    const store = settingsStore.current;
    if (store) {
      store
        .set("frameRate", frameRate)
        .then(() => store.save())
        .catch((e) => console.error("Could not save frame rate setting:", e));
    }
  }, [frameRate, preferencesLoaded]);

  // Decoder preference lives in Rust too: it has to be in place before the
  // next RTSP session opens its codec, and changing it re-arms the GPU attempt.
  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("set_decoder_mode", { mode: decoderPref }).catch((e) =>
      console.error("set_decoder_mode failed:", e),
    );
    const store = settingsStore.current;
    if (store) {
      store
        .set("decoderPreference", decoderPref)
        .then(() => store.save())
        .catch((e) => console.error("Could not save decoder preference:", e));
    }
  }, [decoderPref, preferencesLoaded]);

  useEffect(() => {
    let unlisten;
    listen("stats-visibility-changed", (event) => {
      setShowStats(!!event.payload?.showStats);
    }).then((stopListening) => {
      unlisten = stopListening;
    });
    return () => unlisten?.();
  }, []);

  useEffect(() => {
    if (!preferencesLoaded) return;
    const isInitialEffect = firstModeEffect.current;
    firstModeEffect.current = false;
    if (mode === "usb") {
      if (!isInitialEffect) setPhoneIP("127.0.0.1");
      setHttpPort("8080");
      handleGetDevices();
    } else if (mode === "wifi") {
      if (!isInitialEffect) setPhoneIP(lastWifiDevice?.ip || "192.168.31.12");
      setHttpPort("8080");
    }
  }, [mode, preferencesLoaded]);

  useEffect(() => {
    if (!preferencesLoaded || mode !== "wifi") {
      scanSequenceRef.current += 1;
      invoke("cancel_device_scan").catch(() => { });
      setWifiScanning(false);
      return;
    }

    let disposed = false;
    let unlisten = [];
    const addWifiDevice = (device) => {
      if (!device?.ip) return;
      setWifiDevices((current) => current.some((item) => item.ip === device.ip)
        ? current
        : [...current, device]);
    };

    const setupScan = async () => {
      const stopDeviceListener = await listen("scan-device-found", (event) => {
        if (event.payload?.requestId === scanSequenceRef.current) {
          addWifiDevice(event.payload.device);
        }
      });
      if (disposed) stopDeviceListener();
      else unlisten.push(stopDeviceListener);

      const stopFinishedListener = await listen("scan-finished", (event) => {
        if (!disposed && event.payload?.requestId === scanSequenceRef.current) {
          setWifiScanning(false);
          if (event.payload?.error) setWifiScanError(event.payload.error);
          else setWifiScanError("");
        }
      });
      if (disposed) stopFinishedListener();
      else unlisten.push(stopFinishedListener);
      if (!disposed) runWifiScan();
    };
    setupScan().catch((error) => {
      console.error("Could not listen for discovery events:", error);
      setWifiScanError("Device discovery could not start.");
      setWifiScanning(false);
    });

    return () => {
      disposed = true;
      scanSequenceRef.current += 1;
      invoke("cancel_device_scan").catch(() => { });
      unlisten.forEach((stop) => stop());
    };
  }, [mode, preferencesLoaded]);

  useEffect(() => {
    setServerURL(`http://${phoneIP}:${httpPort}`);
  }, [phoneIP, httpPort]);

  useEffect(() => {
    if (!isConnected) return;

    // Only update local UI state if the user is not actively dragging the sliders
    if (!isDraggingFocus.current) {
      setManualFocusValue(deviceSettings.focus_distance);
    }
    if (!isDraggingExposure.current) {
      setExposure((e) => ({ ...e, value: deviceSettings.exposure_index }));
    }
    setFocusMode(deviceSettings.focus_mode.toString());
  }, [deviceSettings, deviceFeatures, isConnected]);

  useEffect(() => {
    handleResolution();
  }, [deviceSettings.resolution_str]);

  // What the virtual camera advertises to other applications. `streamData` is
  // the phone's own (landscape) capture size; portrait swaps it and asks the
  // backend to rotate every frame. `camFps` uses the selected cap or 60 fps
  // in Auto mode so DirectShow never caps a 60 fps phone feed down to 30 fps.
  //
  // `orientation` is one of "landscape", "portrait" (rotate the phone's frame
  // 90° clockwise) or "portrait-reverse" (270°). A phone mounted in portrait
  // can be turned either way round, and only one of the two is upright.
  const isPortrait = orientation !== "landscape";
  const camWidth = isPortrait ? streamData.height : streamData.width;
  const camHeight = isPortrait ? streamData.width : streamData.height;
  const camRotation =
    orientation === "portrait" ? 90 : orientation === "portrait-reverse" ? 270 : 0;
  const camFps = frameRate > 0 ? frameRate : 60;

  useEffect(() => {
    if (!preferencesLoaded) return;
    invoke("init_cam", {
      on: true,
      height: camHeight,
      width: camWidth,
      rotation: camRotation,
      fps: camFps,
    }).catch((error) => {
      console.error("Failed to initialize or reconfigure the virtual camera:", error);
      updateStatus("status.vcFailed", "error");
    });
  }, [preferencesLoaded, camWidth, camHeight, camRotation, camFps]);

  useEffect(() => {
    let disposed = false;
    const poll = async () => {
      const next = await invoke("cam_status").catch(() => null);
      if (!disposed && next) setCamStatus(next);
    };
    poll();
    const timer = setInterval(poll, 1000);
    return () => {
      disposed = true;
      clearInterval(timer);
    };
  }, []);

  // Self-heal: a failed recreate is usually transient (the camera application
  // has not let go of the old instance yet), so keep asking while the user
  // wants the virtual camera and no instance exists.
  useEffect(() => {
    if (!preferencesLoaded || !vc || camRunning) return;
    const timer = setTimeout(() => {
      invoke("init_cam", {
        on: true,
        height: camHeight,
        width: camWidth,
        rotation: camRotation,
        fps: camFps,
      }).catch(() => {});
    }, 3000);
    return () => clearTimeout(timer);
  }, [preferencesLoaded, vc, camRunning, camWidth, camHeight, camRotation, camFps]);

  // Record the transitions, so a later report can say whether softcam actually
  // created the device instead of repeating the toggle's opinion.
  useEffect(() => {
    if (!camStatus) return;
    logDiagnostic("vcam-state", {
      running: camStatus.running,
      connected: camStatus.connected,
      width: camStatus.width,
      height: camStatus.height,
      rotation: camStatus.rotation,
      fps: camStatus.fps,
      error: camStatus.error,
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [camStatus?.running, camStatus?.connected, camStatus?.error]);

  // Pull from the phone only while Softcam has a consumer or the user has
  // explicitly enabled the short preview window.
  useEffect(() => {
    let disposed = false;
    const syncFeedDemand = async () => {
      if (disposed || phoneDisconnectingRef.current || feedTransitionRef.current || feedSyncInFlightRef.current) return;
      feedSyncInFlightRef.current = true;
      try {
        const config = streamConfigRef.current;
        let cameraConnectedRaw = false;
        if (isConnected && vc) {
          try { cameraConnectedRaw = await invoke("cam_client_connected"); } catch (_) { }
          if (disposed || phoneDisconnectingRef.current) return;
        }
        const now = Date.now();
        const cameraDetectionEnabled = isConnected && vc;
        if (!cameraDetectionEnabled) {
          cameraUseCandidateRef.current = false;
          cameraUseCandidateSinceRef.current = now;
          cameraDemandRef.current = false;
        } else if (cameraConnectedRaw !== cameraUseCandidateRef.current) {
          cameraUseCandidateRef.current = cameraConnectedRaw;
          cameraUseCandidateSinceRef.current = now;
        }

        const cameraStateStableFor = now - cameraUseCandidateSinceRef.current;
        if (cameraDetectionEnabled && cameraUseCandidateRef.current) {
          if (!cameraDemandRef.current && cameraStateStableFor >= 2000) {
            cameraDemandRef.current = true;
          }
        } else if (cameraDetectionEnabled) {
          cameraDemandRef.current = false;
        }

        if (lastCameraUseRef.current !== cameraConnectedRaw) {
          lastCameraUseRef.current = cameraConnectedRaw;
          logDiagnostic("softcam-consumer-state", {
            connectedToPhone: isConnected,
            virtualCameraEnabled: vc,
            rawConnected: cameraConnectedRaw,
            stableConsumerConnected: cameraDemandRef.current,
            stableForMs: cameraStateStableFor,
          });
        }
        const cameraInUse = cameraDemandRef.current;
        if (lastStableCameraUseRef.current !== cameraInUse) {
          lastStableCameraUseRef.current = cameraInUse;
          logDiagnostic("softcam-stable-consumer-state", {
            virtualCameraEnabled: vc,
            consumerConnected: cameraInUse,
            rawConnected: cameraConnectedRaw,
            stableForMs: cameraStateStableFor,
          });
        }
        // Audio comes out of the same RTSP session as the picture, so an open
        // audio output is a demand in its own right: the sender has to stay up
        // even when nothing is watching the preview and no app has the virtual
        // camera open. MJPEG carries no audio track, so it cannot trigger this.
        const audioDemand = audioEnabled && config?.source === "rtsp";
        const wanted =
          !resizePausedRef.current &&
          !!config &&
          isConnected &&
          (previewActive || cameraInUse || audioDemand);
        if (lastFeedDemandRef.current !== wanted) {
          lastFeedDemandRef.current = wanted;
          logDiagnostic("phone-feed-demand", {
            wanted,
            previewActive,
            audioEnabled,
            virtualCameraEnabled: vc,
            consumerConnected: cameraInUse,
            rawConsumerConnected: cameraConnectedRaw,
            consumerStateStableForMs: cameraStateStableFor,
            senderBelievedRunning: feedActiveRef.current,
          });
        }
        const nativeFeedRunning = await invoke("sender_is_running").catch(() => false);
        if (disposed || phoneDisconnectingRef.current) return;
        if (nativeFeedRunning) {
          const actualSize = await invoke("sender_stream_size").catch(() => null);
          if (!disposed && Array.isArray(actualSize) && actualSize[0] > 0 && actualSize[1] > 0) {
            setStreamData((prev) =>
              prev.width === actualSize[0] && prev.height === actualSize[1]
                ? prev
                : { width: actualSize[0], height: actualSize[1] },
            );
          }
        }
        if (config?.source === "rtsp" && (feedActiveRef.current || nativeFeedRunning)) {
          const mode = await invoke("sender_decoder_mode").catch(() => "starting");
          setDecoderMode(mode);
        } else {
          setDecoderMode("none");
        }
        if (feedActiveRef.current && !nativeFeedRunning) {
          feedActiveRef.current = false;
          setFeedActive(false);
          const now = Date.now();
          const hadStableRun = now - senderStartedAtRef.current >= 10_000;
          await releaseActivityLease();
          if (disposed || phoneDisconnectingRef.current) return;
          senderRetryCountRef.current = hadStableRun ? 1 : senderRetryCountRef.current + 1;
          senderStartedAtRef.current = 0;
          const endReason = await invoke("sender_last_end_reason").catch(() => "unknown");
          logDiagnostic("sender-ended", {
            wanted,
            retryCount: senderRetryCountRef.current,
            hadStableRun,
            endReason,
          });

          if (wanted && senderRetryCountRef.current >= 3) {
            senderRetryBlockedRef.current = true;
            updateStatus("status.feedStopped", "error");
          } else if (wanted) {
            const retryDelay = senderRetryCountRef.current === 1 ? 1200 : 4000;
            senderRetryAtRef.current = now + retryDelay;
            updateStatus("status.feedInterrupted", "error");
          }
        } else if (!feedActiveRef.current && nativeFeedRunning) {
          feedActiveRef.current = true;
          setFeedActive(true);
        }
        if (!wanted && activityLeaseActiveRef.current) await releaseActivityLease();
        if (disposed || phoneDisconnectingRef.current) return;
        if (wanted && feedActiveRef.current && Date.now() - activityLastSentRef.current >= 5000) {
          await requestActivityHeartbeat();
          if (disposed || phoneDisconnectingRef.current) return;
        }
        if (wanted && senderRetryBlockedRef.current) return;
        if (!feedActiveRef.current && wanted && Date.now() < senderRetryAtRef.current) return;
        if (wanted === feedActiveRef.current) return;
        const senderStopping = await invoke("sender_is_stopping").catch(() => false);
        if (disposed || phoneDisconnectingRef.current) return;
        if (wanted && senderStopping) {
          logDiagnostic("sender-start-deferred", { reason: "previous sender is still stopping" });
          return;
        }
        if (wanted && !feedActiveRef.current) {
          await requestActivityHeartbeat();
          if (disposed || phoneDisconnectingRef.current || !activityLeaseActiveRef.current) return;
        }
        feedTransitionRef.current = true;
        try {
          if (wanted) {
            logDiagnostic("sender-start-request", {
              source: config.source,
              previewActive,
              virtualCameraEnabled: vc,
              consumerConnected: cameraInUse,
            });
            const started = await invoke("start_sender", {
              source: config.source,
              url: config.url,
              onFrame: createPreviewChannel(),
            });
            if (phoneDisconnectingRef.current) {
              if (started) await invoke("stop_sender").catch(() => { });
              feedActiveRef.current = false;
              setFeedActive(false);
              return;
            }
            logDiagnostic("sender-start-result", { started });
            if (!started) {
              senderRetryAtRef.current = Date.now() + 1200;
              return;
            }
            feedActiveRef.current = true;
            setFeedActive(true);
            senderStartedAtRef.current = Date.now();
            updateStatus(previewActive ? "status.connectingPreview" : "status.connectingFeed", "idle");
          } else {
            logDiagnostic("sender-stop-request", {
              previewActive,
              virtualCameraEnabled: vc,
              consumerConnected: cameraInUse,
            });
            await invoke("stop_sender");
            feedActiveRef.current = false;
            setFeedActive(false);
            if (isConnected) updateStatus("status.connectedWaiting", "idle");
          }
        } finally {
          feedTransitionRef.current = false;
        }
      } finally {
        feedSyncInFlightRef.current = false;
      }
    };
    syncFeedDemand();
    const timer = setInterval(syncFeedDemand, 400);
    return () => { disposed = true; clearInterval(timer); };
  }, [isConnected, vc, previewActive, audioEnabled, config?.source]);

  const handleGetDevices = async () => {
    setDevicesLoading(true);
    let devices = await invoke("adb_get_devices");
    setDevices(devices);
    setDevicesLoading(false);
  };

  const handleDeviceSelect = async (e) => {
    setDevicesLoading(true);
    const device = devices.find((device) => device.id === e.target.value);
    let res = await invoke("adb_connect_device", {
      deviceId: device.id,
      deviceModel: device.model,
    });
    showToast(res, false);
    setDevicesLoading(false);
  };

  const handleVC = async () => {
    let i = vc;
    logDiagnostic("virtual-camera-toggle", { enabled: !i });
    senderRetryCountRef.current = 0;
    senderRetryBlockedRef.current = false;
    senderRetryAtRef.current = 0;
    setVc(!i);
    await invoke("set_cam_active", { active: !i });
    if (i) {
      updateStatus("status.vcStopped", "idle");
      return;
    }
    // Do not claim success on the strength of the toggle alone: ask softcam
    // whether an instance really exists. `init_cam` retries `scCreateCamera`
    // for a few seconds, so give it a moment before declaring failure.
    let status = await invoke("cam_status").catch(() => null);
    for (let attempt = 0; attempt < 10 && status && !status.running; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 200));
      status = await invoke("cam_status").catch(() => null);
    }
    if (status && !status.running) {
      showToast(status.error || t("tools.vcamNotReady"), true);
      return;
    }
    updateStatus("status.vcStarted", "active");
  };

  const showToast = (message, isError = false) => {
    // An empty message means "stay quiet" (used by the frame-rate slider).
    if (!message) return;
    setToast({ message, isError, visible: true });
    setTimeout(() => setToast((t) => ({ ...t, visible: false })), 3000);
  };

  const updateStatus = (key, state = "idle", vars = null) => {
    setStatus({ key, vars, state });
  };

  const handleToggle = () => {
    if (isConnected) {
      handleDisconnect();
    } else {
      handleConnect();
    }
  };

  const runWifiScan = async () => {
    if (mode !== "wifi") return;
    const requestId = ++scanSequenceRef.current;
    setWifiScanning(true);
    setWifiScanError("");
    setWifiDevices([]);
    setWifiDeviceState({});
    if (lastWifiDevice?.ip) {
      fetchUrl(`http://${lastWifiDevice.ip}:${lastWifiDevice.port || 8080}/features`, { timeoutMs: 700 })
        .then(async (response) => {
          if (!response.ok) return null;
          const features = await response.json();
          if (!Array.isArray(features.resolutions) || !features.stream_protocol) return null;
          return {
            ...lastWifiDevice,
            port: features.server_port || lastWifiDevice.port || 8080,
            protocol: features.stream_protocol,
          };
        })
        .then((device) => {
          if (device && requestId === scanSequenceRef.current) {
            setWifiDeviceState((current) => ({ ...current, [device.ip]: "ready" }));
            setWifiDevices((current) => current.some((item) => item.ip === device.ip)
              ? current
              : [device, ...current]);
          }
        })
        .catch(() => { });
    }
    try {
      await invoke("cancel_device_scan");
      const found = await invoke("discover_devices", { requestId });
      if (requestId === scanSequenceRef.current) {
        setWifiDevices((current) => {
          const byIp = new Map(current.map((device) => [device.ip, device]));
          (found || []).forEach((device) => byIp.set(device.ip, device));
          const values = [...byIp.values()];
          return lastWifiDevice
            ? values.sort((a, b) => Number(b.ip === lastWifiDevice.ip) - Number(a.ip === lastWifiDevice.ip))
            : values;
        });
        setWifiScanning(false);
      }
    } catch (error) {
      if (requestId === scanSequenceRef.current) {
        console.warn("WiFi discovery failed:", error);
        setWifiScanError(String(error));
        setWifiScanning(false);
      }
    }
  };

  const handleWifiDeviceSelect = async (device) => {
    setPhoneIP(device.ip);
    setHttpPort(String(device.port || 8080));
    setWifiDeviceState((current) => ({ ...current, [device.ip]: "checking" }));
    try {
      const response = await fetchUrl(`http://${device.ip}:${device.port || 8080}/features`, { timeoutMs: 1500 });
      if (!response.ok) throw new Error(`Phone returned HTTP ${response.status}`);
      const features = await response.json();
      if (!Array.isArray(features.resolutions) || !features.stream_protocol) {
        throw new Error("The device did not return valid AWA features.");
      }
      const isRtsp = String(features.stream_protocol).toUpperCase() === "H264_RTSP";
      setStreamProtocol(isRtsp ? "rtsp" : "mjpeg");
      if (features.server_port) setHttpPort(String(features.server_port));
      if (isRtsp && features.rtsp_port) setRtspPort(String(features.rtsp_port));
      setDeviceFeatures(features);
      setResolutions(features.resolutions);
      setWifiScanError("");
      setWifiDeviceState((current) => ({ ...current, [device.ip]: "ready" }));
      const selected = {
        name: device.name,
        ip: device.ip,
        port: features.server_port || device.port || 8080,
        protocol: features.stream_protocol,
      };
      setLastWifiDevice(selected);
      try {
        await settingsStore.current?.set("lastWifiDevice", selected);
        await settingsStore.current?.save();
      } catch (error) {
        console.warn("Could not persist the last AWA device:", error);
      }
    } catch (error) {
      setWifiDeviceState((current) => ({ ...current, [device.ip]: "error" }));
      showToast(t("connection.confirmFailed", { ip: device.ip, error: error.message || error }), true);
    }
  };

  const handleConnect = async () => {
    setConnectButtonDisable(true);
    setConnectButtonText("common.connecting");
    updateStatus("status.querying", "idle");
    fpsSyncedRef.current = false;

    try {
      await waitForSenderShutdown();
      phoneDisconnectingRef.current = false;
      const response = await fetchUrl(`http://${phoneIP}:${httpPort}/features`);
      const features = await response.json();

      setStreamProtocol("mjpeg");
      let targetUrl = `http://${phoneIP}:${httpPort}/video`;
      const isRtsp = String(features.stream_protocol || "").toUpperCase().includes("RTSP");

      if (isRtsp) {
        const selectedRtspPort = features.rtsp_port || Number(rtspPort) || 8554;
        setStreamProtocol("rtsp");
        setRtspPort(String(selectedRtspPort));
        targetUrl = `rtsp://${phoneIP}:${selectedRtspPort}/awa`;
      }

      streamConfigRef.current = { source: isRtsp ? "rtsp" : "mjpeg", url: targetUrl };
      if (mode === "wifi") {
        const usedDevice = {
          name: wifiDevices.find((device) => device.ip === phoneIP)?.name || `AWA device (${phoneIP})`,
          ip: phoneIP,
          port: features.server_port || Number(httpPort) || 8080,
          protocol: features.stream_protocol || (isRtsp ? "H264_RTSP" : "MJPEG"),
        };
        setLastWifiDevice(usedDevice);
        try {
          await settingsStore.current?.set("lastWifiDevice", usedDevice);
          await settingsStore.current?.save();
        } catch (error) {
          console.warn("Could not persist the last AWA device:", error);
        }
      }
      logDiagnostic("phone-connect-succeeded", { source: isRtsp ? "rtsp" : "mjpeg" });

      setIsConnected(true);
      setShowControls(true);
      setConnectButtonDisable(false);
      setConnectButtonText("common.disconnect");
      setModeIndicator("streaming");
      updateStatus("status.connectedWaiting", "idle");
      startPreviewWindow();
      activityBaseRef.current = `http://${phoneIP}:${features.server_port || Number(httpPort) || 8080}`;
      activityClientIdRef.current = globalThis.crypto?.randomUUID?.()
        || `awc-${Date.now()}-${Math.random().toString(36).slice(2)}`;
      activityLastSentRef.current = 0;
      activityLeaseActiveRef.current = false;

      if (features.resolutions) {
        setResolutions(features.resolutions);
      }

      // 4. Start background settings/features sync interval
      await initializeDeviceSync();
    } catch (err) {
      console.error("Failed to fetch features or connect:", err);
      if (mode === "wifi") {
        setWifiDeviceState((current) => ({ ...current, [phoneIP]: "error" }));
      }
      await handleDisconnect();
      updateStatus("status.connectFailed", "error");
    }
  };

  const handleDisconnect = async () => {
    phoneDisconnectingRef.current = true;
    setIsConnected(false);
    fpsSyncedRef.current = false;
    await stopActivityPolling();
    logDiagnostic("phone-disconnect-requested", {
      virtualCameraEnabled: vc,
      senderBelievedRunning: feedActiveRef.current,
    });
    setConnectButtonDisable(true);
    setConnectButtonText("common.connect");
    setShowControls(false);

    streamConfigRef.current = null;
    setPreviewActive(false);
    invoke("set_preview_enabled", { enabled: false }).catch(() => { });
    if (previewTimerRef.current) clearTimeout(previewTimerRef.current);
    previewTimerRef.current = null;
    feedActiveRef.current = false;
    setDecoderMode("none");
    senderRetryAtRef.current = 0;
    senderRetryCountRef.current = 0;
    senderRetryBlockedRef.current = false;
    senderStartedAtRef.current = 0;
    setFeedActive(false);

    // These don't depend on the sender, so do them first: if shutdown below
    // is slow or fails, we must not leave them polling a disconnected phone.
    if (syncSettingsInterval.current || syncFeaturesInterval.current) {
      clearInterval(syncSettingsInterval.current);
      clearInterval(syncFeaturesInterval.current);
      syncSettingsInterval.current = null;
      syncFeaturesInterval.current = null;
    }

    try {
      await invoke("stop_sender");
      await waitForSenderShutdown();
      updateStatus("status.disconnected", "idle");
    } catch (error) {
      // waitForSenderShutdown throws if the old feed won't stop. Still show
      // the app as disconnected and re-enable the button; Connect waits for
      // the sender again before starting a new session.
      console.error("Phone feed did not shut down cleanly:", error);
      logDiagnostic("sender-shutdown-failed", { error: String(error) });
      updateStatus("status.disconnectedClosing", "idle");
    } finally {
      setConnectButtonDisable(false);
    }
  };

  const stopActivityPolling = async () => {
    if (activityRequestRef.current) await activityRequestRef.current;
    await releaseActivityLease();
    activityClientIdRef.current = null;
    activityBaseRef.current = null;
    activityLastSentRef.current = 0;
    activityRequestRef.current = null;
  };

  const requestActivityHeartbeat = async () => {
    if (activityRequestRef.current) {
      await activityRequestRef.current;
      return;
    }
    if (activityLeaseActiveRef.current && Date.now() - activityLastSentRef.current < 5000) return;
    activityLastSentRef.current = Date.now();
    const request = heartbeatActivity().finally(() => {
      if (activityRequestRef.current === request) activityRequestRef.current = null;
    });
    activityRequestRef.current = request;
    await request;
  };

  const heartbeatActivity = async () => {
    const base = activityBaseRef.current;
    const clientId = activityClientIdRef.current;
    if (!base || !clientId) return;
    try {
      const response = await fetchUrl(`${base}/activity?client_id=${encodeURIComponent(clientId)}`, { timeoutMs: 2000 });
      if (response.status === 404) {
        // Older AWA builds do not implement /activity; allow the stream to connect directly.
        activityLeaseActiveRef.current = true;
        return;
      }
      if (!response.ok) throw new Error(`Activity endpoint returned HTTP ${response.status}`);
      activityLeaseActiveRef.current = true;
    } catch (error) {
      activityLeaseActiveRef.current = false;
      console.warn("Phone activity heartbeat failed:", error);
    }
  };

  const releaseActivityLease = async () => {
    if (activityRequestRef.current) await activityRequestRef.current;
    const base = activityBaseRef.current;
    const clientId = activityClientIdRef.current;
    if (base && clientId && activityLeaseActiveRef.current) {
      try {
        const response = await fetchUrl(`${base}/activity?client_id=${encodeURIComponent(clientId)}`, { method: "DELETE", timeoutMs: 2000 });
        if (!response.ok) throw new Error(`Activity release returned HTTP ${response.status}`);
      } catch (error) {
        console.warn("Could not release phone activity lease:", error);
      }
    }
    activityLeaseActiveRef.current = false;
    activityLastSentRef.current = 0;
  };

  const waitForSenderShutdown = async () => {
    for (let attempt = 0; attempt < 60; attempt += 1) {
      const [running, stopping] = await Promise.all([
        invoke("sender_is_running").catch(() => false),
        invoke("sender_is_stopping").catch(() => false),
      ]);
      if (!running && !stopping) return;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    throw new Error("Previous phone feed is still stopping");
  };

  const handlePreviewToggle = () => {
    if (!isConnected) return;
    startPreviewWindow();
  };

  const startPreviewWindow = () => {
    if (previewTimerRef.current) clearTimeout(previewTimerRef.current);
    senderRetryCountRef.current = 0;
    senderRetryBlockedRef.current = false;
    senderRetryAtRef.current = 0;
    invoke("set_preview_enabled", { enabled: true }).catch((error) => {
      console.error("Failed to enable preview channel:", error);
    });
    setPreviewActive(true);
    previewTimerRef.current = setTimeout(() => {
      invoke("set_preview_enabled", { enabled: false }).catch((error) => {
        console.error("Failed to pause preview channel:", error);
      });
      setPreviewActive(false);
      previewTimerRef.current = null;
    }, 30_000);
  };
  const initializeDeviceSync = async () => {
    await fetchFeatures();
    await fetchSettings();
    if (syncInterval !== 0 && !syncSettingsInterval.current) {
      syncSettingsInterval.current = setInterval(() => {
        // Pause fetching settings while the user is actively using the sliders
        if (
          !isDraggingFocus.current &&
          !isDraggingExposure.current &&
          !isDraggingZoom.current
        ) {
          fetchSettings();
        }
      }, syncInterval);
      syncFeaturesInterval.current = setInterval(fetchFeatures, syncInterval);
    }
  };

  const fetchFeatures = async () => {
    const base = serverURL;
    if (!base) return;

    try {
      const response = await fetchUrl(`${base}/features`);
      if (!response.ok) throw new Error("Failed to fetch features");

      const features = await response.json();
      setDeviceFeatures(features);
      setResolutions(features.resolutions);
      setManualFocus(features.manual_focus);
      if (
        features.exposure_lower !== undefined &&
        features.exposure_upper !== undefined
      ) {
        setExposure((e) => ({
          ...e,
          min: features.exposure_lower,
          max: features.exposure_upper,
          disabled: features.exposure_lower === features.exposure_upper,
        }));
      }
    } catch (err) {
      console.error("Failed to fetch features:", err);
      showToast(t("toast.featuresFailed"), true);
    }
  };

  const fetchSettings = async () => {
    const base = serverURL;
    if (!base) return;

    try {
      const response = await fetchUrl(`${base}/settings`);
      if (!response.ok) throw new Error("Failed to fetch settings");

      const settings = await response.json();
      setDeviceSettings(settings);
      setCamera(settings.camera);
      // Adopt the cap the phone is already using, so both sides start in sync.
      // Older app builds omit the field and keep whatever this client had.
      if (!fpsSyncedRef.current && typeof settings.fps === "number") {
        fpsSyncedRef.current = true;
        setFrameRate(settings.fps);
      }
    } catch (err) {
      console.error("Failed to fetch settings:", err);
    }
  };

  const sendControl = async (
    query,
    msg = null,
    type,
    value = null,
  ) => {
    const base = serverURL;
    if (!base) return;
    try {
      const response = await fetchUrl(`${base}/control?${query}`);
      if (response.ok) {
        showToast(msg ?? t("toast.commandSent"));
        try {
          const updated = await response.json();
          if (updated && typeof updated === "object" && typeof updated.resolution_str === "string") {
            setDeviceSettings(updated);
          }
        } catch (_) { }
      } else {
        // The phone answers a refused command with {"error": "..."} and that
        // sentence is the only thing that explains why, so show it instead of
        // a generic failure.
        let detail = null;
        try {
          detail = (await response.json())?.error ?? null;
        } catch (_) { }
        showToast(detail || t("toast.commandFailed"), true);
      }
      // Removed initializeDeviceSync() call here to prevent duplicate interval execution
    } catch (err) {
      console.error("Control failed", err);
      showToast(t("toast.commandFailed"), true);
    }
  };

  const sendControlDebounced = (query, msg) => {
    if (debounceRef.current) clearTimeout(debounceRef.current);
    debounceRef.current = setTimeout(() => {
      sendControl(query, msg);
    }, 100);
  };

  const handleFocusChange = (e) => {
    const val = e.target.value;
    setManualFocusValue(val);
    sendControlDebounced(
      `focus_mode=1&focus_distance=${val}`,
      t("toast.focusDistance", { value: val }),
    );
  };

  const handleExposureChange = (e) => {
    const val = e.target.value;
    setExposure((prev) => ({ ...prev, value: val }));
    sendControlDebounced(`exposure_index=${val}`, t("toast.exposure", { value: val }));
  };

  const handleZoomChange = (e) => {
    const val = Number(e.target.value);
    setDeviceSettings((prev) => ({ ...prev, zoom: val }));
    sendControlDebounced(`zoom=${val}`, t("toast.zoom", { value: val.toFixed(1) }));
  };

  const openAndroidAppPage = (event) => {
    event.preventDefault();
    openUrl("https://play.google.com/store/apps/details?id=com.soubhagyajit.awa").catch(
      (error) => console.error("Could not open Google Play page:", error),
    );
  };

  const handleResolution = () => {
    if (!deviceSettings.resolution_str) return;
    const [width, height] = deviceSettings.resolution_str
      .split("x")
      .map(Number);
    setStreamData((e) => ({
      ...e,
      width: width,
      height: height,
    }));
  };

  const handleSwitchCamera = () => {
    const newValue = camera === "back" ? true : false;
    setCamera(newValue ? "front" : "back");
    sendControl(
      `camera=${newValue ? "front" : "back"}`,
      t("toast.camera", { value: t(newValue ? "toast.front" : "toast.back") }),
      "camera",
      newValue,
    );
  };

  const handleFlash = () => {
    setFlashOn(!isFlashOn);
    sendControl(`flash=${!isFlashOn}`);
  };

  const fetchUrl = async (url, { timeoutMs = 3000, ...options } = {}) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);

    try {
      return await fetch(url, { ...options, signal: controller.signal });
    } finally {
      clearTimeout(timer);
    }
  };

  useEffect(() => {
    // The latency overlay polls the same endpoint, so keep the loop alive when
    // either panel is open.
    if (!isConnected || (!showStats && !showLatencyOverlay)) {
      setLatencyStats(null);
      setAudioStats(null);
      setStats(EMPTY_STATS);
      return;
    }

    let disposed = false;
    let inFlight = false;
    const pollStats = async () => {
      if (disposed || inFlight) return;
      inFlight = true;
      const base = activityBaseRef.current || serverURL;
      const [phoneStats, clientStats, aStats, lStats] = await Promise.all([
        fetchUrl(`${base}/stats`, { timeoutMs: 1500 })
          .then((response) => response.ok ? response.json() : null)
          .catch(() => null),
        invoke("sender_stats").catch(() => null),
        invoke("audio_stats").catch(() => null),
        invoke("sender_latency_stats").catch(() => null),
      ]);
      if (!disposed) {
        setAudioStats(aStats);
        setLatencyStats(lStats);
        // Spread the whole response: the phone only sends the newer fields from
        // a matching app build, and copying fields by name silently drops any
        // it added since this list was written.
        setStats({ ...EMPTY_STATS, ...(phoneStats || {}), ...(clientStats || {}) });
      }
      inFlight = false;
    };

    pollStats();
    const timer = setInterval(pollStats, 1000);
    return () => {
      disposed = true;
      clearInterval(timer);
    };
  }, [isConnected, serverURL, showStats, showLatencyOverlay]);

  const formatStat = (value, unit, digits = 1) =>
    value == null || !Number.isFinite(Number(value))
      ? "—"
      : `${Number(value).toFixed(digits)}${unit}`;

  // A stats row only earns a line if there is a number behind it. The phone
  // sends the newer fields only from a matching app build, and a column of
  // dashes is noise, so a null value drops its row instead of printing "—".
  const statText = (value, unit, digits = 1) =>
    value == null || !Number.isFinite(Number(value))
      ? null
      : `${Number(value).toFixed(digits)}${unit}`;

  const phoneRows = [
    { label: t("stats.cpu"), value: statText(stats.mobile_cpu_percent, "%") },
    { label: t("stats.batteryTemp"), value: statText(stats.mobile_battery_temp_c, "°C") },
    { label: t("stats.capture"), value: statText(stats.mobile_capture_fps, " fps") },
    {
      label: t("stats.encode"),
      value: (() => {
        const encoded = statText(stats.mobile_encode_ms, " ms");
        if (encoded == null) return null;
        const kind = stats.mobile_encoder
          ? ` · ${String(stats.mobile_encoder).split(":")[0]}`
          : "";
        return `${encoded}${kind}`;
      })(),
    },
    { label: t("stats.fps"), value: statText(stats.mobile_fps, " fps") },
    {
      label: t("stats.frame"),
      value:
        stats.mobile_frame_bytes == null
          ? null
          : `${Math.round(Number(stats.mobile_frame_bytes) / 1024)} KB`,
    },
    { label: t("stats.send"), value: statText(stats.mobile_bandwidth_mbps, " Mbps") },
  ].filter((row) => row.value != null);

  const clientRows = [
    { label: t("stats.cpu"), value: statText(stats.client_cpu_percent, "%") },
    { label: t("stats.fps"), value: statText(stats.client_fps, " fps") },
    {
      label: t("stats.latency"),
      value: statText(stats.client_latency_ms, " ms"),
      hint: t("stats.latencyHint"),
    },
    {
      label: t("stats.decode"),
      value:
        stats.client_decode_ms == null && stats.client_process_ms == null
          ? null
          : `${formatStat(stats.client_decode_ms, " ms")} / ${formatStat(stats.client_process_ms, " ms")}`,
      hint: t("stats.decodeHint"),
    },
    { label: t("stats.receive"), value: statText(stats.client_rx_mbps, " Mbps") },
  ].filter((row) => row.value != null);

  const statusStateLabel =
    {
      idle: t("status.stateIdle"),
      active: t("status.stateActive"),
      error: t("status.stateError"),
      standby: t("status.stateStandby"),
      streaming: t("status.stateStreaming"),
    }[status.state] ?? status.state;

  const decoderLabel =
    decoderMode === "hardware"
      ? t("decoder.hardware")
      : decoderMode === "software"
        ? t("decoder.software")
        : t("decoder.decoding");

  return (
    <>
      <div className="flex h-screen bg-slate-950 text-slate-200">
        {/* Sidebar */}
        {/* Fixed-height column in three bands: header, scrolling controls,
            pinned status. Scrolling the sidebar as a whole — the old layout —
            pushed the live numbers out of view exactly when the control list
            was at its tallest, which is when they matter most. */}
        <aside className="w-80 shrink-0 glass border-r border-slate-800 flex flex-col min-h-0 z-10">
          <div className="flex shrink-0 items-center justify-between gap-3 px-5 pt-5 pb-4">
            <div className="flex min-w-0 items-center gap-3">
              <div className="w-10 h-10 bg-brand-500 rounded-xl flex items-center justify-center shadow-lg shadow-brand-500/20">
                <svg
                  className="w-6 h-6 text-white"
                  fill="none"
                  stroke="currentColor"
                  viewBox="0 0 24 24"
                >
                  <path
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    strokeWidth="2"
                    d="M15 10l4.553-2.276A1 1 0 0121 8.618v6.764a1 1 0 01-1.447.894L15 14M5 18h8a2 2 0 002-2V8a2 2 0 00-2-2H5a2 2 0 00-2 2v8a2 2 0 002 2z"
                  />
                </svg>
              </div>
              <h1 className="text-xl font-bold tracking-tight text-white">
                AWC{" "}
                <span className="text-[10px] font-medium px-2 py-0.5 bg-slate-800 rounded-full text-slate-400 align-middle ml-1">
                  v{appVersion}
                </span>
              </h1>
            </div>
            <button
              type="button"
              onClick={() => setLanguage(language === "zh" ? "en" : "zh")}
              title={t("language.switchTo")}
              aria-label={t("language.switchTo")}
              className="shrink-0 rounded-lg border border-slate-700 bg-slate-800/60 px-2.5 py-1.5 text-[11px] font-semibold text-slate-300 transition-colors hover:border-brand-500/60 hover:text-white cursor-pointer"
            >
              {language === "zh" ? "EN" : "中文"}
            </button>
          </div>

          <div className="min-h-0 flex-1 space-y-5 overflow-y-auto border-t border-slate-800 px-5 py-4">

          <div className="space-y-4">
            <div className="space-y-2">

              <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                {t("connection.modeLabel")}
              </label>
              <select
                value={mode}
                onChange={(e) => {
                  setMode(e.target.value);
                }}
                id="connectionMode"
                className="w-full bg-slate-800/50 border border-slate-700 rounded-lg p-2 text-sm focus:ring-2 focus:ring-brand-500 outline-none transition-all"
              >
                <option className="bg-slate-900" value="usb">
                  {t("connection.usb")}
                </option>
                <option className="bg-slate-900" value="wifi">
                  {t("connection.wifi")}
                </option>
              </select>
              {mode === "usb" && (
                <>
                  <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                    {t("connection.deviceLabel")}
                  </label>
                  <div className="flex gap-2 items-center">
                    <select
                      id="selectDevice"
                      onChange={(e) => {
                        handleDeviceSelect(e);
                      }}
                      className="w-full bg-slate-800/50 border border-slate-700 rounded-lg p-2 text-sm focus:ring-2 focus:ring-brand-500 outline-none transition-all"
                    >
                      {devices.length > 0 ? (
                        <>
                          <option value="">{t("connection.devicePlaceholder")}</option>
                          {devices.map((device) => (
                            <option key={device.id} value={device.id}>
                              {device.model}
                            </option>
                          ))}
                        </>
                      ) : (
                        <option value="">{t("connection.noDevices")}</option>
                      )}
                    </select>
                    <button
                      onClick={() => {
                        setDevices([]);
                        handleGetDevices();
                      }}
                      className="text-xs text-brand-400 hover:text-brand-300 bg-slate-800 hover:bg-slate-700 p-2 rounded-lg transition-colors flex items-center gap-1 cursor-pointer"
                    >
                      <svg
                        className={`w-[1.4rem] h-[1.4rem] p-1 ${devicesLoading ? "animate-spin" : ""}`}
                        viewBox="0 0 16 16"
                        xmlns="http://www.w3.org/2000/svg"
                      >
                        <path fill="none" d="M0 0h16v16H0z" />
                        <path
                          fill="white"
                          d="M14 0v2.709A7.98 7.98 0 0 0 8 0C3.581 0 0 3.581 0 8s3.581 8 8 8 8-3.581 8-8h-2c0 1.603-.625 3.109-1.756 4.244S9.603 14 8 14s-3.109-.625-4.244-1.756C2.625 11.109 2 9.603 2 8s.625-3.109 1.756-4.244A5.97 5.97 0 0 1 8 2a5.97 5.97 0 0 1 4.472 2H10v2h6V0z"
                        />
                      </svg>
                    </button>
                  </div>
                </>
              )}
              {mode === "wifi" && (
                <div className="space-y-3" id="serverURL">
                  <div className="flex items-center justify-between">
                    <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                      {t("connection.networkTitle")}
                    </label>
                    <button
                      type="button"
                      onClick={runWifiScan}
                      aria-label={wifiScanning ? t("connection.rescanBusyAria") : t("connection.rescanAria")}
                      aria-busy={wifiScanning}
                      className="text-xs text-brand-400 hover:text-brand-300 transition-colors cursor-pointer"
                    >
                      <svg
                        aria-hidden="true"
                        className={`mr-1 inline-block h-3 w-3 ${wifiScanning ? "animate-spin" : ""}`}
                        fill="none"
                        stroke="currentColor"
                        viewBox="0 0 24 24"
                      >
                        <path
                          strokeLinecap="round"
                          strokeLinejoin="round"
                          strokeWidth="2"
                          d="M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15"
                        />
                      </svg>
                      {t("common.rescan")}
                    </button>
                  </div>
                  {wifiDevices.length > 0 && (
                    <div className="max-h-36 space-y-1 overflow-y-auto rounded-lg border border-slate-700/70 bg-slate-950/50 p-1">
                      {wifiDevices.map((device) => {
                        const state = wifiDeviceState[device.ip] || "new";
                        const unavailable = state === "error";
                        const checking = state === "checking";
                        return (
                          <button
                            type="button"
                            key={device.ip}
                            onClick={() => handleWifiDeviceSelect(device)}
                            disabled={unavailable || checking}
                            aria-label={t("connection.deviceAria", {
                              name: device.name || "AWA device",
                              ip: device.ip,
                              protocol: String(device.protocol || "MJPEG").toUpperCase(),
                            })}
                            className={`flex w-full items-center justify-between rounded-md border px-2.5 py-2 text-left transition-colors ${unavailable ? "border-red-500/40 bg-red-500/5 text-red-200 cursor-not-allowed" : state === "ready" ? "border-emerald-500/30 bg-emerald-500/5 hover:bg-emerald-500/10 cursor-pointer" : "border-transparent hover:bg-slate-800 cursor-pointer"} ${phoneIP === device.ip && !unavailable ? "ring-1 ring-emerald-500/40" : ""} ${checking ? "cursor-not-allowed opacity-70" : ""}`}
                          >
                            <span className="min-w-0 text-left">
                              <span className="block truncate text-xs font-medium">{device.name || "AWA device"}</span>
                              <span className={`block text-[11px] ${unavailable ? "text-red-300" : state === "ready" ? "text-emerald-300" : "text-slate-400"}`}>
                                {device.ip}:{device.port}
                                {checking ? ` · ${t("common.checking")}` : unavailable ? ` · ${t("common.failed")}` : state === "ready" ? ` · ${t("common.ready")}` : ""}
                              </span>
                            </span>
                            <span className={`ml-2 shrink-0 rounded-full px-2 py-1 text-[10px] font-semibold ${unavailable ? "bg-red-500/15 text-red-300" : state === "ready" ? "bg-emerald-500/15 text-emerald-300" : "bg-brand-500/15 text-brand-300"}`}>
                              {String(device.protocol || "MJPEG").toUpperCase()}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  )}
                  {wifiScanning && (
                    <p className="text-xs text-slate-400">{t("connection.scanning")}</p>
                  )}
                  {!wifiScanning && wifiDevices.length === 0 && (
                    <p
                      role={wifiScanError ? "alert" : "status"}
                      aria-live={wifiScanError ? "assertive" : "polite"}
                      className={`rounded-lg border p-2.5 text-xs leading-relaxed ${wifiScanError ? "border-red-500/40 bg-red-500/5 text-red-200" : "border-slate-800 bg-slate-900/50 text-slate-400"}`}
                    >
                      {t("connection.noDevicesFound")}
                      {wifiScanError ? <span className="mt-1 block font-medium text-red-300">{wifiScanError}</span> : null}
                    </p>
                  )}
                  <div className="flex items-end gap-2">
                    <div className="min-w-0 flex-1">
                      <label htmlFor="phoneIP" className="mb-1 block text-[11px] font-medium text-slate-400">{t("connection.manualIp")}</label>
                      <input
                        type="text"
                        id="phoneIP"
                        value={phoneIP}
                        onChange={(e) => setPhoneIP(e.target.value)}
                        placeholder={t("connection.manualIpPlaceholder")}
                        autoComplete="off"
                        className="w-full bg-slate-800/50 border border-slate-700 rounded-lg px-3 py-2.5 text-sm focus:ring-2 focus:ring-brand-500 outline-none transition-all"
                      />
                    </div>
                    <div className="w-24 shrink-0">
                      <label htmlFor="port" className="mb-1 block text-[11px] text-slate-400">
                        {streamProtocol === "rtsp" ? t("connection.rtspPort") : t("connection.httpPort")}
                      </label>
                      <input
                        type="number"
                        min="1"
                        max="65535"
                        value={streamProtocol === "mjpeg" ? httpPort : rtspPort}
                        id="port"
                        onChange={streamProtocol === "mjpeg"
                          ? (e) => setHttpPort(e.target.value)
                          : (e) => setRtspPort(e.target.value)}
                        className="w-full bg-slate-800/50 border border-slate-700 rounded-lg px-3 py-2.5 text-sm focus:ring-2 focus:ring-brand-500 outline-none transition-all"
                      />
                    </div>
                  </div>
                </div>
              )}
              {/* Temporarily disabled Stream Mode selector; protocol detection remains active in handleConnect and detects the correct protocol automatically.
              <div>
                <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                  Select Stream Mode (MJPEG or RTSP):
                </label>
                <select
                  value={streamProtocol}
                  onChange={(e) => {
                    setStreamProtocol(e.target.value);
                  }}
                  id="streamProtocol"
                  className="w-full bg-slate-800/50 border border-slate-700 rounded-lg p-2 text-sm focus:ring-2 focus:ring-brand-500 outline-none transition-all"
                >
                  <option className="bg-white" value="mjpeg">
                    MJPEG
                  </option>
                  <option className="" value="rtsp">
                    RTSP
                  </option>
                </select>
              </div>
              */}
            </div>

            <div className="grid grid-cols-1 gap-2">
              <button
                onClick={handleToggle}
                id="toggleConnectBtn"
                disabled={connectButtonDisable}
                className={`w-full ${connectButtonDisable ? "bg-slate-500 hover:bg-slate-600 cursor-not-allowed text-white" : isConnected ? "bg-red-500/10 hover:bg-red-500/20 border border-red-500/20 text-red-400 cursor-pointer" : "bg-brand-500 hover:bg-brand-600 text-white cursor-pointer"} font-semibold py-2.5 rounded-lg transition-all active:scale-95 flex items-center justify-center gap-2`}
              >
                <span id="toggleConnectBtnText">{t(connectButtonText)}</span>
              </button>
            </div>
          </div>

          {showControls && (
            <fieldset
              disabled={status.state === "error"}
              aria-describedby="status"
              className="min-w-0 space-y-4 border-0 p-0 pt-2 disabled:opacity-50"
            >
              <div className="flex items-center justify-between">
                <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                  {t("controls.title")}
                </label>
                <button
                  onClick={fetchSettings}
                  className="text-xs text-brand-400 hover:text-brand-300 transition-colors flex items-center gap-1 cursor-pointer"
                >
                  <svg
                    className="w-3 h-3"
                    fill="none"
                    stroke="currentColor"
                    viewBox="0 0 24 24"
                  >
                    <path
                      strokeLinecap="round"
                      strokeLinejoin="round"
                      strokeWidth="2"
                      d="M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15"
                    />
                  </svg>
                  {t("common.sync")}
                </button>
              </div>
              <div className="flex">
                <button
                  onClick={handleSwitchCamera}
                  className="w-full border border-slate-700 hover:border-brand-500/50 hover:bg-brand-500/10 text-slate-300 py-2 rounded-lg text-sm transition-all flex items-center justify-center gap-2 m-1"
                >
                  {camera === "front" ? t("controls.switchToBack") : t("controls.switchToFront")}
                </button>

                <button
                  onClick={handleFlash}
                  className="w-full border border-slate-700 hover:border-brand-500/50 hover:bg-brand-500/10 text-slate-300 py-2 rounded-lg text-sm transition-all flex items-center justify-center gap-2 m-1"
                >
                  {isFlashOn ? t("controls.flashOff") : t("controls.flashOn")}
                </button>
              </div>

              <div className="space-y-1.5">
                <div className="flex justify-between items-center">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.resolution")}
                  </span>
                  <span className="text-[9px] text-brand-400 font-mono">
                    {camWidth}×{camHeight}
                  </span>
                </div>
                <div className="grid grid-cols-2 gap-1">
                  {[
                    { key: "landscape", label: t("controls.landscape") },
                    { key: "portrait", label: t("controls.portrait") },
                  ].map((option) => {
                    const selected = option.key === "landscape" ? !isPortrait : isPortrait;
                    return (
                      <button
                        key={option.key}
                        type="button"
                        onClick={() =>
                          setOrientation(
                            option.key === "landscape"
                              ? "landscape"
                              : // Keep the chosen direction when portrait is
                                // already active; the button below flips it.
                                isPortrait
                                ? orientation
                                : "portrait",
                          )
                        }
                        aria-pressed={selected}
                        className={`py-1.5 rounded-lg text-xs border transition-all ${
                          selected
                            ? "border-brand-500/60 bg-brand-500/15 text-slate-100"
                            : "border-slate-700 text-slate-400 hover:border-brand-500/40 hover:text-slate-200"
                        }`}
                      >
                        {option.label}
                      </button>
                    );
                  })}
                </div>
                {isPortrait && (
                  // Only one of the two portrait mountings is upright, so the
                  // rotation direction has to be selectable.
                  <button
                    type="button"
                    onClick={() =>
                      setOrientation(
                        orientation === "portrait" ? "portrait-reverse" : "portrait",
                      )
                    }
                    className="w-full py-1 rounded-lg text-[10px] border border-slate-700 text-slate-400 hover:border-brand-500/40 hover:text-slate-200 transition-all"
                  >
                    {t("controls.rotateDirection")} ·{" "}
                    <span className="font-mono text-brand-400">
                      {camRotation === 90 ? "↻ 90°" : "↺ 90°"}
                    </span>
                  </button>
                )}
                <select
                  value={deviceSettings?.resolution_str || ""}
                  onChange={async (e) => {
                    const next = e.target.value;
                    senderRetryCountRef.current = 0;
                    senderRetryBlockedRef.current = false;
                    senderRetryAtRef.current = 0;
                    // The phone rejects a resize while its RTSP camera is live,
                    // and that camera only stops once no activity lease is
                    // held. Pause the feed, let the lease go, give the phone a
                    // moment to release the camera, then ask for the new size.
                    // Clearing the flag afterwards lets the demand loop bring
                    // the stream back at the new resolution.
                    const wasStreaming = feedActiveRef.current;
                    if (wasStreaming) {
                      resizePausedRef.current = true;
                      await new Promise((resolve) => setTimeout(resolve, 900));
                    }
                    await sendControl(
                      `resolution_str=${encodeURIComponent(next)}`,
                      t("toast.resolution", { value: next }),
                      "resolution",
                      next,
                    );
                    if (wasStreaming) {
                      await new Promise((resolve) => setTimeout(resolve, 300));
                      resizePausedRef.current = false;
                    }
                  }}
                  className="w-full bg-slate-800 border border-slate-700 rounded-lg px-2 py-1.5 text-xs text-slate-300 outline-none focus:ring-1 focus:ring-brand-500"
                >
                  {resolutions.map((res) => {
                    const [w, h] = res.split("x");
                    return (
                      <option key={res} value={res}>
                        {isPortrait ? `${h}×${w}` : `${w}×${h}`}
                      </option>
                    );
                  })}
                </select>
                <p className="text-[9px] leading-relaxed text-slate-500">
                  {t("controls.orientationHint")}
                </p>
              </div>

              <div className="space-y-1.5">
                <div className="flex justify-between items-center">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.frameRate")}
                  </span>
                  <span className="text-[9px] text-brand-400 font-mono">
                    {frameRate === 0 ? t("common.auto") : `${frameRate} fps`}
                  </span>
                </div>
                <select
                  value={frameRate}
                  onChange={(e) => {
                    const fps = Number(e.target.value);
                    senderRetryCountRef.current = 0;
                    senderRetryBlockedRef.current = false;
                    senderRetryAtRef.current = 0;
                    setFrameRate(fps);
                    // Send the same cap to the phone, so it stops capturing and
                    // encoding frames this client would only throw away.
                    if (isConnected) sendControl(`fps=${fps}`, "");
                  }}
                  aria-label={t("controls.frameRate")}
                  className="w-full bg-slate-800 border border-slate-700 rounded-lg px-2 py-1.5 text-xs text-slate-300 outline-none focus:ring-1 focus:ring-brand-500"
                >
                  <option value={0}>{t("common.auto")}</option>
                  {[60, 30, 25, 20, 15, 10, 5].map((fps) => (
                    <option key={fps} value={fps}>
                      {fps} fps
                    </option>
                  ))}
                </select>
                <p className="text-[9px] leading-relaxed text-slate-500">
                  {t("controls.frameRateAutoHint")}
                </p>
              </div>

              <div className="space-y-1.5">
                <div className="flex justify-between items-center">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.decoder")}
                  </span>
                  <span className="text-[9px] text-brand-400 font-mono">
                    {decoderMode === "hardware"
                      ? t("controls.decoderHardware")
                      : decoderMode === "software"
                        ? t("controls.decoderSoftware")
                        : t("common.auto")}
                  </span>
                </div>
                <select
                  value={decoderPref}
                  onChange={(e) => setDecoderPref(e.target.value)}
                  aria-label={t("controls.decoder")}
                  className="w-full bg-slate-800 border border-slate-700 rounded-lg px-2 py-1.5 text-xs text-slate-300 outline-none focus:ring-1 focus:ring-brand-500"
                >
                  <option value="auto">{t("controls.decoderAuto")}</option>
                  <option value="hardware">{t("controls.decoderHardware")}</option>
                  <option value="software">{t("controls.decoderSoftware")}</option>
                </select>
                <p className="text-[9px] leading-relaxed text-slate-500">
                  {t("controls.decoderHint")}
                </p>
              </div>

              <div className="space-y-2">
                <div className="flex justify-between items-center">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.focusMode")}
                  </span>
                  <select
                    value={focusMode}
                    onChange={(e) => {
                      setFocusMode(e.target.value);
                      sendControl(
                        `focus_mode=${e.target.value}`,
                        t("toast.focusMode", {
                          value: t(e.target.value === "0" ? "controls.auto" : "controls.manual"),
                        }),
                        "focusMode",
                      );
                    }}
                    className="bg-transparent text-[10px] text-brand-400 font-bold outline-none cursor-pointer"
                  >
                    <option value="0" className="bg-slate-900">
                      {t("controls.auto")}
                    </option>
                    <option
                      value="1"
                      className="bg-slate-900"
                      disabled={!manualFocus}
                    >
                      {t("controls.manual")}
                    </option>
                  </select>
                </div>
                <p
                  className={`text-[9px] ${manualFocus ? "text-emerald-400" : "text-red-400"}`}
                >
                  {manualFocus
                    ? t("controls.manualSupported")
                    : t("controls.fixedFocus")}
                </p>
                {focusMode === "1" && (
                  <div className="space-y-1">
                    <div className="flex justify-between items-center mb-1">
                      <span className="text-[9px] text-slate-400">
                        {t("controls.distance")}
                      </span>
                      <span className="text-[9px] text-brand-400 font-mono">
                        {manualFocusValue}
                      </span>
                    </div>
                    <input
                      type="range"
                      min="0"
                      max="1000"
                      value={manualFocusValue}
                      onChange={handleFocusChange}
                      onMouseDown={() => {
                        isDraggingFocus.current = true;
                      }}
                      onMouseUp={() => {
                        isDraggingFocus.current = false;
                      }}
                      onTouchStart={() => {
                        isDraggingFocus.current = true;
                      }}
                      onTouchEnd={() => {
                        isDraggingFocus.current = false;
                      }}
                      className="w-full h-1.5 bg-slate-700 rounded-lg appearance-none cursor-pointer accent-brand-500"
                    />
                    <div className="flex justify-between text-[8px] text-slate-400 uppercase">
                      <span>{t("controls.macro")}</span>
                      <span>{t("controls.infinity")}</span>
                    </div>
                  </div>
                )}
              </div>

              <div className="space-y-2 pt-2 border-t border-slate-800/50">
                <div className="flex justify-between items-center mb-1">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.zoom")}
                  </span>
                  <span className="text-[9px] text-brand-400 font-mono">
                    {Number(deviceSettings.zoom ?? 1).toFixed(1)}x
                  </span>
                </div>
                <input
                  type="range"
                  min={deviceFeatures?.zoom_min ?? 1}
                  max={deviceFeatures?.zoom_max ?? 1}
                  step="0.1"
                  value={deviceSettings.zoom ?? 1}
                  disabled={
                    !Number.isFinite(deviceFeatures?.zoom_min) ||
                    !Number.isFinite(deviceFeatures?.zoom_max) ||
                    deviceFeatures.zoom_min >= deviceFeatures.zoom_max
                  }
                  onChange={handleZoomChange}
                  onMouseDown={() => {
                    isDraggingZoom.current = true;
                  }}
                  onMouseUp={() => {
                    isDraggingZoom.current = false;
                  }}
                  onTouchStart={() => {
                    isDraggingZoom.current = true;
                  }}
                  onTouchEnd={() => {
                    isDraggingZoom.current = false;
                  }}
                  className="w-full h-1.5 bg-slate-700 rounded-lg appearance-none cursor-pointer accent-brand-500 disabled:opacity-30 disabled:cursor-not-allowed"
                  aria-label={t("controls.zoomAria")}
                />
                <div className="flex justify-between text-[8px] text-slate-400 uppercase">
                  <span>{deviceFeatures?.zoom_min ?? "—"}x</span>
                  <span>{deviceFeatures?.zoom_max ?? "—"}x</span>
                </div>
              </div>

              <div className="space-y-2 pt-2 border-t border-slate-800/50">
                <div className="flex justify-between items-center mb-1">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">
                    {t("controls.exposure")}
                  </span>
                  <span className="text-[9px] text-brand-400 font-mono">
                    {exposure.value}
                  </span>
                </div>
                <input
                  type="range"
                  min={exposure.min}
                  max={exposure.max}
                  value={exposure.value}
                  disabled={exposure.disabled}
                  onChange={handleExposureChange}
                  onMouseDown={() => {
                    isDraggingExposure.current = true;
                  }}
                  onMouseUp={() => {
                    isDraggingExposure.current = false;
                  }}
                  onTouchStart={() => {
                    isDraggingExposure.current = true;
                  }}
                  onTouchEnd={() => {
                    isDraggingExposure.current = false;
                  }}
                  className="w-full h-1.5 bg-slate-700 rounded-lg appearance-none cursor-pointer accent-brand-500 disabled:opacity-30 disabled:cursor-not-allowed"
                />
                <div className="flex justify-between text-[8px] text-slate-400 uppercase">
                  <span>{t("controls.darker")}</span>
                  <span>{t("controls.brighter")}</span>
                </div>
              </div>
            </fieldset>
          )}

          <div className="space-y-3 pt-2 border-t border-slate-800">
            <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
              {t("tools.title")}
            </label>
            <div className="grid grid-cols-2 gap-2 pt-2">
              <button
                onClick={() => setFlipH((active) => !active)}
                aria-pressed={flipH}
                className={`w-full border ${flipH ? "border-emerald-500 bg-emerald-500/10" : "border-slate-700"} text-slate-300 py-2 rounded-lg text-sm transition-all flex items-center justify-center gap-2`}
              >
                {t("tools.flipHorizontal")}
              </button>
              <button
                onClick={() => setFlipV((active) => !active)}
                aria-pressed={flipV}
                className={`w-full border ${flipV ? "border-emerald-500 bg-emerald-500/10" : "border-slate-700"} text-slate-300 py-2 rounded-lg text-sm transition-all flex items-center justify-center gap-2`}
              >
                {t("tools.flipVertical")}
              </button>
            </div>

            <button
              id="startVirtualCamBtn"
              disabled={false}
              onClick={() => {
                handleVC();
              }}
              className={`w-full border  ${!vc && "hover:border-emerald-500/50"} ${vc ? "border-red-500" : "border-slate-700"} ${vc && "hover:bg-red-500/10"} ${!vc && "hover:bg-emerald-500/10"}   text-slate-300 py-2 rounded-lg text-sm transition-all flex items-center justify-center gap-2 disabled:opacity-30`}
            >
              {!vc ? t("tools.startVirtualCam") : t("tools.stopVirtualCam")}
            </button>
            {vc && (
              <p
                className={`text-[10px] leading-relaxed px-1 ${
                  camRunning ? "text-emerald-400/80" : "text-amber-400/90"
                }`}
              >
                {camRunning
                  ? t(camStatus?.connected ? "tools.vcamInUse" : "tools.vcamRunning", {
                      width: camStatus?.width ?? 0,
                      height: camStatus?.height ?? 0,
                    })
                  : camStatus?.error || t("tools.vcamStarting")}
              </p>
            )}
          </div>


          <div className="space-y-3 pt-2 border-t border-slate-800">
            <div className="flex items-center justify-between">
              <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                {t("audio.title")}
              </label>
              <button
                type="button"
                onClick={() => setAudioEnabled((v) => !v)}
                aria-pressed={audioEnabled}
                className={`text-[11px] font-semibold px-2.5 py-1 rounded-full border transition-colors cursor-pointer ${audioEnabled ? "border-emerald-500/50 bg-emerald-500/15 text-emerald-300" : "border-slate-700 bg-slate-800/70 text-slate-400"}`}
              >
                {audioEnabled ? t("audio.on") : t("audio.off")}
              </button>
            </div>
            {streamProtocol === "mjpeg" && isConnected && (
              <p className="text-[11px] text-amber-300/90">
                {t("audio.mjpegNotice")}
              </p>
            )}
            <div className={`space-y-2.5 ${audioEnabled ? "" : "opacity-50"}`}>
              <div className="space-y-1">
                <div className="flex items-center justify-between">
                  <span className="text-[10px] text-slate-400 font-bold uppercase">{t("audio.device")}</span>
                  <button
                    type="button"
                    onClick={refreshAudioDevices}
                    className="text-[10px] text-brand-400 hover:text-brand-300 cursor-pointer"
                  >
                    {t("audio.refresh")}
                  </button>
                </div>
                <select
                  id="audioOutputDevice"
                  value={audioDevice}
                  onChange={(e) => setAudioDevice(e.target.value)}
                  className="w-full bg-slate-800 border border-slate-700 rounded-lg px-2 py-1.5 text-xs text-slate-200 outline-none focus:ring-1 focus:ring-brand-500"
                >
                  <option value="">{t("audio.systemDefault")}</option>
                  {audioDevices.map((dev) => (
                    <option key={dev.name} value={dev.name}>
                      {dev.name}{dev.is_default ? " (Default)" : ""}
                    </option>
                  ))}
                </select>
                <p className="text-[10px] leading-relaxed text-slate-500">{t("audio.deviceHint")}</p>
              </div>

              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => setAudioMuted((m) => !m)}
                  aria-pressed={audioMuted}
                  className={`shrink-0 px-2.5 py-1 rounded-lg border text-xs font-medium cursor-pointer transition-colors ${audioMuted ? "border-red-500/60 bg-red-500/15 text-red-300" : "border-slate-700 bg-slate-800/70 text-slate-300"}`}
                >
                  {audioMuted ? t("audio.unmute") : t("audio.mute")}
                </button>
                <div className="flex-1 space-y-0.5">
                  <div className="flex justify-between text-[10px] text-slate-400">
                    <span>{t("audio.volume")}</span>
                    <span className="font-mono text-brand-400">{Math.round(audioVolume * 100)}%</span>
                  </div>
                  <input
                    type="range"
                    min="0"
                    max="2"
                    step="0.05"
                    value={audioVolume}
                    onChange={(e) => setAudioVolume(Number(e.target.value))}
                    className="w-full h-1.5 bg-slate-700 rounded-lg appearance-none cursor-pointer accent-brand-500"
                    aria-label={t("audio.volumeAria")}
                  />
                </div>
              </div>

              <div className="space-y-0.5">
                <div className="flex justify-between text-[10px] text-slate-400">
                  <span>{t("audio.syncOffset")}</span>
                  <span className="font-mono text-brand-400">
                    {audioDelayMs > 0 ? `+${audioDelayMs}` : audioDelayMs} ms
                  </span>
                </div>
                <input
                  type="range"
                  min="-500"
                  max="500"
                  step="10"
                  value={audioDelayMs}
                  onChange={(e) => setAudioDelayMs(Number(e.target.value))}
                  className="w-full h-1.5 bg-slate-700 rounded-lg appearance-none cursor-pointer accent-brand-500"
                  aria-label={t("audio.delayAria")}
                />
                <div className="flex justify-between text-[8px] text-slate-400 uppercase">
                  <span>-500ms</span>
                  <span>0ms</span>
                  <span>+500ms</span>
                </div>
              </div>
            </div>
          </div>

          <div className="space-y-3 pt-2 border-t border-slate-800">
            <div className="flex items-center justify-between">
              <label className="text-xs font-semibold text-slate-400 uppercase tracking-wider">
                {t("latencyPanel.title")}
              </label>
              <button
                type="button"
                onClick={() => setLowLatencyMode((v) => !v)}
                aria-pressed={lowLatencyMode}
                className={`text-[11px] font-semibold px-2.5 py-1 rounded-full border transition-colors cursor-pointer ${lowLatencyMode ? "border-emerald-500/50 bg-emerald-500/15 text-emerald-300" : "border-slate-700 bg-slate-800/70 text-slate-400"}`}
              >
                {lowLatencyMode ? t("latencyPanel.on") : t("latencyPanel.off")}
              </button>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-[10px] text-slate-400 font-bold uppercase">{t("latencyPanel.transport")}</span>
              <select
                value={rtspTransport}
                onChange={(e) => setRtspTransport(e.target.value)}
                className="bg-slate-800 border border-slate-700 rounded-lg px-2 py-1 text-xs text-slate-200 outline-none focus:ring-1 focus:ring-brand-500"
              >
                <option value="auto">{t("latencyPanel.transportAuto")}</option>
                <option value="udp">{t("latencyPanel.transportUdp")}</option>
                <option value="tcp">{t("latencyPanel.transportTcp")}</option>
              </select>
            </div>
            <button
              type="button"
              onClick={() => setShowLatencyOverlay((v) => !v)}
              aria-pressed={showLatencyOverlay}
              className={`w-full border ${showLatencyOverlay ? "border-cyan-500/60 bg-cyan-500/10 text-cyan-200" : "border-slate-700 text-slate-300"} py-1.5 rounded-lg text-xs transition-all cursor-pointer`}
            >
              {showLatencyOverlay ? t("latencyPanel.hideOverlay") : t("latencyPanel.showOverlay")}
            </button>
          </div>

          </div>

          <div className="shrink-0 max-h-[50%] overflow-y-auto border-t border-slate-800 bg-slate-950/60 px-4 py-3">
            <div className="flex items-center justify-between mb-2">
              <span className="text-xs text-slate-400">{t("stats.title")}</span>
              <div className="flex items-center gap-2">
                {streamProtocol === "rtsp" && decoderMode !== "none" && (
                  <span
                    role="status"
                    aria-label={t("decoder.aria", { mode: decoderLabel })}
                    title={t("decoder.title", { mode: decoderLabel })}
                    className={`text-[10px] font-bold px-2 py-0.5 rounded-full uppercase ${decoderMode === "hardware" ? "bg-cyan-500/15 text-cyan-300" : decoderMode === "software" ? "bg-amber-500/15 text-amber-300" : "bg-slate-700 text-slate-300"}`}
                  >
                    {decoderLabel}
                  </span>
                )}
                <span
                  id="modeIndicator"
                  role="status"
                  aria-label={t("status.connectionAria", { state: statusStateLabel })}
                  className={`text-[10px] font-bold px-2 py-0.5 rounded-full uppercase ${status.state === "error" ? "bg-red-500/15 text-red-300" : status.state === "active" || isConnected ? "bg-emerald-500/15 text-emerald-300" : "bg-slate-700 text-slate-300"}`}
                >
                  {statusStateLabel}
                </span>
              </div>
            </div>
            <div
              id="status"
              role={status.state === "error" ? "alert" : "status"}
              aria-live={status.state === "error" ? "assertive" : "polite"}
              className={`text-sm font-medium italic ${status.state === "error" ? "text-red-400" : ""} ${status.state === "active" || isConnected ? "text-emerald-400" : ""} ${status.state === "idle" && !isConnected ? "text-brand-500" : ""}`}
            >
              {t(status.key, status.vars)}
            </div>
            {isConnected && showStats && (
              <div className="mt-3 space-y-2 border-t border-slate-800 pt-3 text-[11px]">
                <div className="text-[10px] font-semibold uppercase tracking-wider text-slate-400">{t("stats.live")}</div>
                <div className="space-y-1.5">
                  <div className="rounded-lg border border-slate-800/70 bg-slate-900/50 px-2.5 py-1.5">
                    <div className="mb-1 flex items-center justify-between gap-2">
                      <span className="font-semibold text-slate-300">{t("stats.phone")}</span>
                      <span
                        className="flex items-center gap-1 text-slate-300"
                        title={stats.mobile_is_charging ? t("stats.charging") : t("stats.notCharging")}
                      >
                        <svg aria-label={stats.mobile_is_charging ? t("stats.charging") : t("stats.notCharging")} role="img" viewBox="0 0 28 16" className="h-4 w-7 px-1" fill="none">
                          <rect x="1" y="2" width="22" height="12" rx="2" stroke="currentColor" strokeWidth="1.5" />
                          <rect x="3" y="4" width={`${Math.max(0, Math.min(100, Number(stats.mobile_battery_level_percent) || 0)) * 0.18}`} height="8" rx="1" fill={stats.mobile_is_charging ? "#34d399" : "currentColor"} />
                          <path d="M24.5 5.5v5" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
                          {stats.mobile_is_charging && <path d="m12 3.5-3 5h2.5l-.5 4 4-5.5h-2.7L14 3.5z" fill="#020617" />}
                        </svg>
                        {formatStat(stats.mobile_battery_level_percent, "%", 0)}
                      </span>
                    </div>
                    {phoneRows.length > 0 ? (
                      <dl className="space-y-0.5">
                        {phoneRows.map((row) => (
                          <div key={row.label} className="flex items-baseline justify-between gap-2">
                            <dt className="shrink-0 text-slate-400">{row.label}</dt>
                            <dd className="truncate font-mono tabular-nums text-slate-200">{row.value}</dd>
                          </div>
                        ))}
                      </dl>
                    ) : (
                      <p className="text-[10px] leading-relaxed text-slate-500">{t("stats.unavailable")}</p>
                    )}
                  </div>
                  <div className="rounded-lg border border-slate-800/70 bg-slate-900/50 px-2.5 py-1.5">
                    <div className="mb-1 font-semibold text-slate-300">{t("stats.client")}</div>
                    {clientRows.length > 0 ? (
                      <dl className="space-y-0.5">
                        {clientRows.map((row) => (
                          <div key={row.label} className="flex items-baseline justify-between gap-2" title={row.hint || undefined}>
                            <dt className="shrink-0 text-slate-400">{row.label}</dt>
                            <dd className="truncate font-mono tabular-nums text-slate-200">{row.value}</dd>
                          </div>
                        ))}
                      </dl>
                    ) : (
                      <p className="text-[10px] leading-relaxed text-slate-500">{t("stats.unavailable")}</p>
                    )}
                  </div>
                </div>
                {stats.mobile_encoder && String(stats.mobile_encoder).includes(":") && (
                  <p className="break-words text-[10px] leading-tight text-amber-400/80">
                    {String(stats.mobile_encoder).replace(/^sw:\s*/, "")}
                  </p>
                )}
                {stats.mobile_fps_range && (
                  <p className="break-words text-[10px] leading-tight text-sky-400/70">
                    {String(stats.mobile_fps_range)}
                  </p>
                )}
                {audioStats?.active && (
                  <div className="flex flex-wrap justify-between gap-x-3 gap-y-1 rounded-lg border border-slate-800/70 bg-slate-900/50 px-2.5 py-1.5 text-[10px] text-slate-300">
                    <span>{t("stats.audioBuffer")}: <strong className="text-emerald-300">{formatStat(audioStats.buffer_ms, " ms", 0)}</strong> / {formatStat(audioStats.target_ms, " ms", 0)}</span>
                    <span>{t("stats.avSync")}: <strong>{formatStat(audioStats.av_sync_ms, " ms", 0)}</strong></span>
                    <span>{t("stats.drift")}: <strong>{formatStat(audioStats.drift_ppm, " ppm", 0)}</strong></span>
                    <span>{t("stats.underruns")}: <strong>{audioStats.underruns}</strong></span>
                  </div>
                )}
              </div>
            )}
          </div>
        </aside>

        {/* Main */}
        <main className="flex-1 min-h-0 overflow-hidden relative flex flex-col bg-[#020617]">
          <div className="absolute top-0 left-0 w-full h-full overflow-hidden pointer-events-none">
            <div className="absolute -top-24 -right-24 w-96 h-96 bg-brand-600/10 rounded-full blur-[120px]"></div>
            <div className="absolute -bottom-24 -left-24 w-96 h-96 bg-emerald-600/5 rounded-full blur-[120px]"></div>
          </div>

          <div className="flex-1 min-h-0 flex items-center justify-center p-8">
            <div
              id="placeholder"
              className={`${isConnected || vc || previewActive ? "hidden" : "grid"} w-full max-w-2xl grid-cols-1 sm:grid-cols-[1fr_auto] items-center gap-8`}
            >
              <section>
                <p className="text-xs font-semibold uppercase tracking-[0.2em] text-brand-400">
                  {t("guide.eyebrow")}
                </p>
                <h2 className="mt-2 text-2xl font-bold text-white">
                  {t("guide.title")}
                </h2>
                <ol className="mt-6 space-y-5">
                  <li className="flex gap-3">
                    <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-brand-500/15 text-xs font-bold text-brand-400">1</span>
                    <div>
                      <p className="text-sm font-semibold text-slate-200">{t("guide.step1Title")}</p>
                      <p className="mt-1 text-xs leading-relaxed text-slate-400">{t("guide.step1Body")}</p>
                    </div>
                  </li>
                  <li className="flex gap-3">
                    <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-brand-500/15 text-xs font-bold text-brand-400">2</span>
                    <div>
                      <p className="text-sm font-semibold text-slate-200">{t("guide.step2Title")}</p>
                      <p className="mt-1 text-xs leading-relaxed text-slate-400">{t("guide.step2Body")}</p>
                    </div>
                  </li>
                  <li className="flex gap-3">
                    <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-brand-500/15 text-xs font-bold text-brand-400">3</span>
                    <div>
                      <p className="text-sm font-semibold text-slate-200">{t("guide.step3Title")}</p>
                      <p className="mt-1 text-xs leading-relaxed text-slate-400">{t("guide.step3Body")}</p>
                    </div>
                  </li>
                  <li className="flex gap-3">
                    <span className="flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-brand-500/15 text-xs font-bold text-brand-400">4</span>
                    <div>
                      <p className="text-sm font-semibold text-slate-200">{t("guide.step4Title")}</p>
                      <p className="mt-1 text-xs leading-relaxed text-slate-400">{t("guide.step4Body")}</p>
                    </div>
                  </li>
                </ol>
              </section>

              <a
                href="https://play.google.com/store/apps/details?id=com.soubhagyajit.awa"
                onClick={openAndroidAppPage}
                className="mx-auto flex w-36 flex-col items-center gap-3 rounded-2xl border border-slate-700 bg-slate-900/80 p-4 text-center transition-colors hover:border-brand-500/60 sm:mx-0"
                aria-label={t("guide.qrAria")}
              >
                <img
                  src="/awa-play-store-qr.png"
                  alt={t("guide.qrAlt")}
                  className="h-28 w-28 rounded-lg bg-white p-1"
                />
                <span className="text-xs font-semibold text-brand-400">{t("guide.qrLabel")}</span>
              </a>
            </div>

            <div
              id="videoStreamDiv"
              className={`${isConnected || vc ? "flex" : "hidden"} relative w-full h-full items-center justify-center`}
            >
              <Preview
                phoneConnected={isConnected}
                feedActive={feedActive}
                cameraEnabled={vc || previewActive}
                cameraActive={vc}
                showPreview={previewActive}
                previewExpired={isConnected && !previewActive}
                audioActive={audioEnabled && streamProtocol === "rtsp"}
                onFrameReceived={() => setStatus({ key: "status.previewActive", vars: null, state: "active" })}
                width={camWidth}
                height={camHeight}
                frameHandlerRef={previewHandlerRef}
                flipH={flipH}
                flipV={flipV}
                rotation={camRotation}
              />
            </div>
            {isConnected && (
              <button
                onClick={handlePreviewToggle}
                className="absolute top-5 right-5 z-10 rounded-lg border border-slate-700 bg-slate-900/90 px-3 py-2 text-xs text-slate-200 hover:border-brand-500/60"
              >
                {previewActive ? t("preview.showing") : t("preview.show")}
              </button>
            )}
            {isConnected && showLatencyOverlay && latencyStats && (
              <div className="absolute top-5 left-5 z-10 rounded-xl border border-cyan-500/40 bg-slate-950/85 px-3.5 py-2.5 font-mono text-[11px] text-slate-200 shadow-lg backdrop-blur-sm space-y-0.5 pointer-events-none">
                <div className="text-[10px] font-bold uppercase tracking-wider text-cyan-300">
                  {t("latencyPanel.overlayTitle")} · {latencyStats.transport?.toUpperCase() || "RTSP"} {latencyStats.low_latency_mode ? `(${t("latencyPanel.lowLat")})` : `(${t("latencyPanel.quality")})`}
                </div>
                <div>{t("latencyPanel.pipeline")}: <span className="text-emerald-300 font-bold">{formatStat(latencyStats.pipeline_ms, " ms")}</span> (dec {formatStat(latencyStats.decode_ms, " ms")} + conv {formatStat(latencyStats.convert_ms, " ms")} + vc {formatStat(latencyStats.vc_handoff_ms, " ms")})</div>
                <div>{t("latencyPanel.open")}: {formatStat(latencyStats.rtsp_open_ms, " ms", 0)} / {formatStat(latencyStats.first_frame_ms, " ms", 0)}</div>
                <div>{t("latencyPanel.frameDelta")}: {formatStat(latencyStats.inter_frame_ms, " ms")} / {formatStat(latencyStats.jitter_ms, " ms")} / {latencyStats.dropped_frames}</div>
                {audioStats?.active && (
                  <div>{t("latencyPanel.audio")}: buf {formatStat(audioStats.buffer_ms, " ms", 0)} / {formatStat(audioStats.target_ms, " ms", 0)} · A/V {formatStat(audioStats.av_sync_ms, " ms", 0)} · drift {formatStat(audioStats.drift_ppm, " ppm", 0)} · ur {audioStats.underruns}</div>
                )}
              </div>
            )}
          </div>

          <div
            id="toast"
            className={`absolute bottom-6 right-6 px-6 py-3 rounded-xl glass border-brand-500/30 text-sm font-medium opacity-0 transition-all duration-300 pointer-events-none ${toast.visible ? "translate-y-0 opacity-100" : "translate-y-20 opacity-0"} ${toast.isError ? "border-red-500/30" : "border-brand-500/30"}`}
          >
            {toast.message}
          </div>
        </main>
      </div>
    </>
  );
}

export default Home;
