package com.soubhagyajit.awa.viewModel

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.graphics.ImageFormat
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.graphics.YuvImage
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.media.CamcorderProfile
import android.media.MediaRecorder
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.MotionEvent
import android.view.View
import androidx.camera.camera2.interop.Camera2CameraControl
import androidx.camera.camera2.interop.Camera2CameraInfo
import androidx.camera.camera2.interop.Camera2Interop
import androidx.camera.camera2.interop.CaptureRequestOptions
import androidx.camera.camera2.interop.ExperimentalCamera2Interop
import androidx.camera.core.AspectRatio
import androidx.camera.core.CameraInfo
import androidx.camera.core.CameraSelector
import androidx.camera.core.FocusMeteringAction
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.SurfaceOrientedMeteringPointFactory
import androidx.camera.core.resolutionselector.AspectRatioStrategy
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.runtime.State
import androidx.compose.runtime.mutableStateOf
import androidx.core.content.ContextCompat
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.pedro.common.ConnectChecker
import com.pedro.encoder.input.video.Camera2ApiManager
import com.pedro.encoder.utils.CodecUtil
import com.pedro.library.view.OpenGlView
import com.pedro.rtspserver.RtspServerCamera2
import com.pedro.rtspserver.server.ClientListener
import com.pedro.rtspserver.server.ServerClient
import com.soubhagyajit.awa.audio.AudioFocusController
import com.soubhagyajit.awa.server.AwaDiscovery
import com.soubhagyajit.awa.server.VideoStreamServer
import com.soubhagyajit.awa.service.StreamForegroundService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.SocketException
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

private const val RTSP_CAMERA_RESTART_DELAY_MS = 1_000L
private const val RTSP_NO_VIEWER_TIMEOUT_MS = 8_000L
private const val RTSP_LAST_VIEWER_GRACE_MS = 2_000L

class CameraViewModel : ViewModel() {

    enum class StreamMode(val label: String) {
        MJPEG("MJPEG"),
        H264_RTSP("H.264 (RTSP)")
    }

    /** A stream size. The available ones are read from the camera (see queryResolutions). */
    data class StreamResolution(val size: Size) {
        val key: String get() = "${size.width}x${size.height}"

        val label: String
            get() = when (size.width to size.height) {
                640 to 480 -> "$key (480p)"
                1280 to 720 -> "$key (720p)"
                1920 to 1080 -> "$key (1080p)"
                3840 to 2160 -> "$key (4K)"
                else -> key
            }

        /** CameraX only understands 4:3 and 16:9, so use whichever is closer. */
        val aspectRatio: Int
            get() {
                val r = size.width.toFloat() / size.height
                return if (abs(r - 4f / 3f) <= abs(r - 16f / 9f)) AspectRatio.RATIO_4_3 else AspectRatio.RATIO_16_9
            }

        companion object {
            val P720 = StreamResolution(Size(1280, 720))
            val P1080 = StreamResolution(Size(1920, 1080))
            // Used only until the camera has been queried, or if the query fails
            val FALLBACK = listOf(StreamResolution(Size(640, 480)), P720, P1080)
        }
    }

    enum class FocusMode { AUTO, MANUAL }

    data class CameraSettings(
        val resolution: StreamResolution = StreamResolution.P720,
        // CHANGED: resolutions the bound camera can actually deliver in MJPEG (CameraX) mode.
        // Defaults to everything until the first bindCamera() computes the real list.
        val supportedResolutions: List<StreamResolution> = StreamResolution.FALLBACK,
        // Size of the frames the camera is really delivering (null until the first frame arrives)
        val activeSize: Size? = null,
        // Correction for cameras whose 1080p output is stretched. 1.0 = off.
        // >1: image looks too wide (zoom vertically). <1: image looks too narrow (zoom horizontally).
        // Only applied while 1080p is selected.
        val stretchFix: Float = 1f,
        val lensFacing: Int = CameraSelector.LENS_FACING_BACK,
        val focusMode: FocusMode = FocusMode.AUTO,
        val focusDistance: Float = 0f, // 0.0 = infinity, 1.0 = closest
        val exposureIndex: Int = 0,
        val exposureRange: IntRange = 0..0,
        val jpegQuality: Int = 80,
        // Capture frame rate cap in fps; 0 = let the camera run at its default rate.
        val targetFps: Int = 0,
        val hasFlashUnit: Boolean = false,
        val isFlashEnabled: Boolean = false,
        val zoom: Float = 1.0f,
        val zoomMin: Float = 1.0f,
        val zoomMax: Float = 1.0f,
    )

    @Volatile
    var currentFrame: ByteArray? = null
        private set

    // Diagnostics: how many frames the camera/analyzer produces (only touched on the analyzer thread)
    @Volatile private var lastReportedSize: Size? = null
    private var analyzerFrames = 0
    private var analyzerBusyNs = 0L
    private var analyzerWindowStart = System.nanoTime()
    // Frame-rate limiter state (touched only on the analyzer thread).
    // Deadlines accumulate instead of being recomputed from the last accepted
    // frame: with the naive "last + interval" test, a source running at exactly
    // the cap has every other frame rejected by a few hundred microseconds of
    // jitter, so "60 fps" quietly produced ~43.
    private var nextFrameDeadlineNs = 0L
    private var limiterCap = -1
    // Set once the camera rejects an AE target range, so we stop asking for it.
    private var fpsRangeUnsupported = false
    @Volatile private var measuredMjpegFps: Float? = null
    // Frames per second arriving from the camera, counted before the frame-rate
    // limiter. Separates "the sensor only delivers 50" from "we only encode 50".
    private var sourceFrames = 0
    @Volatile private var measuredSourceFps: Float? = null
    // Rate RootEncoder actually encodes at. The configured value is a request;
    // this is the measurement, and only it can explain a shortfall.
    @Volatile private var rtspMeasuredFps: Float? = null
    // AE target range that ended up on the RTSP capture request, e.g. "[60, 60]".
    @Volatile private var rtspAppliedFpsRange: String? = null
    // Ranges the sensor advertises at the streaming size, for diagnostics.
    @Volatile private var rtspSupportedFpsRanges: String? = null
    // Camera2Base keeps its Camera2ApiManager private and exposes no getter, so
    // the field is resolved once by reflection and reused.
    private var cameraManagerField: java.lang.reflect.Field? = null
    private var cameraManagerFieldLookedUp = false
    // Reused across frames. Allocating a fresh stream per frame meant ~1 MB of
    // array copying plus a steady stream of garbage at 40+ fps.
    private var jpegStream: ByteArrayOutputStream? = null
    // Size of the last encoded frame; the desktop shows it as KB/frame.
    @Volatile private var lastJpegBytes = 0
    // Average cost of one analysed frame (conversion + JPEG encode).
    @Volatile private var measuredEncodeMs: Float? = null
    // Scratch rows for the NV21 conversion, grown on demand (analyzer thread only).
    private var uvScratchU = ByteArray(0)
    private var uvScratchV = ByteArray(0)
    // The NV21 frame itself, reused between frames (analyzer thread only).
    //
    // Nothing downstream keeps the NV21 buffer: encodeJpeg() hands it to
    // YuvImage.compressToJpeg() or to the MediaCodec input buffer, both of which
    // read it synchronously, and what gets published (currentFrame /
    // VideoStreamServer.latestFrame) is the JPEG, a separate array. So the
    // conversion can write into one buffer forever instead of allocating
    // 1.4 MB at 720p / 3.1 MB at 1080p on every single frame - at 30 fps that
    // was 42-93 MB/s of pure garbage for the collector to keep up with.
    private var nv21Scratch = ByteArray(0)
    private var correctedScratch = ByteArray(0)
    // Same idea for the stretch-correction path's per-frame helpers.
    private var correctedRowBuf = ByteArray(0)
    private var correctedSrcX = IntArray(0)
    private var correctedSrcUx = IntArray(0)
    // MediaCodec JPEG encoder; null while unused or when the device has none.
    // Only touched on the analyzer thread, except for release().
    private var hardwareJpeg: HardwareJpegEncoder? = null
    private var hardwareJpegUnsupported = false
    // Which encoder produced the current frames, for the status panel.
    @Volatile private var usingHardwareJpeg = false
    private var cpuSampleTotal: Long? = null
    private var cpuSampleBusy: Long? = null

    private var mjpegCamera: androidx.camera.core.Camera? = null
    private var rtspCamera: RtspServerCamera2? = null
    private var rtspStartRunnable: Runnable? = null
    private var rtspIdleStopRunnable: Runnable? = null
    private var rtspStoppedAtMs = 0L
    private var rtspWakeServerSocket: ServerSocket? = null
    private var rtspWakeThread: Thread? = null
    private var rtspWakeRetryRunnable: Runnable? = null
    private var rtspWakeRequested = false
    private var appContext: Context? = null
    private var lifecycleOwner: LifecycleOwner? = null
    private var previewView: PreviewView? = null

    private val _isPreviewActive = mutableStateOf(false)
    val isPreviewActive: State<Boolean> = _isPreviewActive

    private val _isServerRunning = mutableStateOf(true)
    val isServerRunning: State<Boolean> = _isServerRunning

    private val _showLocalPreview = mutableStateOf(false)
    val showLocalPreview: State<Boolean> = _showLocalPreview
    private var localPreviewPinned = false
    private var hidePreviewRunnable: Runnable? = null
    private val previewPeekDurationMs = 50000L

    private val _streamMode = mutableStateOf(StreamMode.H264_RTSP)
    val streamMode: State<StreamMode> = _streamMode

    private val _wirelessDiscoveryEnabled = mutableStateOf(true)
    val wirelessDiscoveryEnabled: State<Boolean> = _wirelessDiscoveryEnabled
    private val _statisticsEnabled = mutableStateOf(true)
    val statisticsEnabled: State<Boolean> = _statisticsEnabled
    private val _lowLatencyMode = mutableStateOf(true)
    val lowLatencyMode: State<Boolean> = _lowLatencyMode
    private val _backgroundStreamingEnabled = mutableStateOf(true)
    val backgroundStreamingEnabled: State<Boolean> = _backgroundStreamingEnabled

    private val _audioEnabled = mutableStateOf(false)
    val audioEnabled: State<Boolean> = _audioEnabled
    private val _audioMuted = mutableStateOf(false)
    val audioMuted: State<Boolean> = _audioMuted
    private val _hasAudioPermission = mutableStateOf(false)
    val hasAudioPermission: State<Boolean> = _hasAudioPermission
    private val _audioInterrupted = mutableStateOf(false)
    val audioInterrupted: State<Boolean> = _audioInterrupted
    private var audioFocusController: AudioFocusController? = null
    private var rtspAudioPrepared = false

    // Galaxy J6 (SM-J600*) delivers 1080p squeezed from the 4:3 sensor, so start with 16:9 / 4:3.
    // Adjustable at runtime from the settings panel.
    private fun defaultStretchFix(): Float =
        if (Build.MODEL.startsWith("SM-J600")) 4f / 3f else 1f

    private val _settings = mutableStateOf(CameraSettings(stretchFix = defaultStretchFix()))
    val settings: State<CameraSettings> = _settings

    private val jpegViewerCount = AtomicInteger(0)
    @Volatile private var hasActiveClient = false
    private val mainHandler = Handler(Looper.getMainLooper())
    private var cameraProvider: ProcessCameraProvider? = null
    private var cameraExecutor: ExecutorService? = null
    private var mjpegBindGeneration = 0

    private var openGlView: OpenGlView? = null
    private val rtspPort = 8554
    private val rtspAudioBitrate = 128_000 // 128 kbps AAC-LC
    private val rtspAudioSampleRate = 48_000 // 48 kHz mono

    /** Resolutions offered for the current camera and stream mode (kept up to date by refreshResolutions). */
    private fun resolutionsForCurrentMode(): List<StreamResolution> = _settings.value.supportedResolutions

    private fun isUsableSize(s: Size): Boolean {
        if (s.width < 640 || s.width > 3840 || s.height <= 0) return false
        val r = s.width.toFloat() / s.height
        return abs(r - 4f / 3f) < 0.02f || abs(r - 16f / 9f) < 0.02f
    }

    /**
     * Reads the sizes this camera can output, smallest first. Only 4:3 and 16:9 sizes that are at
     * least 640 wide are kept, because those are the shapes CameraX can be asked for.
     * Preview and video-recording sizes are always included, so sizes that are only offered for
     * video (for example 1080p on older phones) still show up.
     */
    private fun queryResolutions(lensFacing: Int, forRtsp: Boolean): List<StreamResolution> {
        val ctx = appContext ?: return StreamResolution.FALLBACK
        return try {
            val manager = ctx.getSystemService(Context.CAMERA_SERVICE) as CameraManager
            val wanted = if (lensFacing == CameraSelector.LENS_FACING_BACK)
                CameraMetadata.LENS_FACING_BACK else CameraMetadata.LENS_FACING_FRONT
            val id = manager.cameraIdList.firstOrNull {
                manager.getCameraCharacteristics(it).get(CameraCharacteristics.LENS_FACING) == wanted
            } ?: return StreamResolution.FALLBACK
            val map = manager.getCameraCharacteristics(id)
                .get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                ?: return StreamResolution.FALLBACK

            val preview = map.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
            val video = map.getOutputSizes(MediaRecorder::class.java)?.toList().orEmpty()
            val yuv = map.getOutputSizes(ImageFormat.YUV_420_888)?.toList().orEmpty()
            val hwLevel = manager.getCameraCharacteristics(id)
                .get(CameraCharacteristics.INFO_SUPPORTED_HARDWARE_LEVEL)
            Log.d(
                "AWA",
                "Camera2 sizes id=$id hwLevel=$hwLevel (0=LIMITED 1=FULL 2=LEGACY 3=LEVEL_3)\n" +
                        "  preview=${preview.joinToString()}\n  video=${video.joinToString()}\n  yuv=${yuv.joinToString()}"
            )

            // The camera lists sizes it cannot stream (for example 4128x3096 on a LIMITED camera).
            // The largest size it can stream alongside a preview is its biggest camcorder profile
            // (CameraX's "RECORD" size), so use that as the upper limit.
            val recordMax: Size? = try {
                val camId = id.toInt()
                if (CamcorderProfile.hasProfile(camId, CamcorderProfile.QUALITY_HIGH)) {
                    CamcorderProfile.get(camId, CamcorderProfile.QUALITY_HIGH)
                        ?.let { Size(it.videoFrameWidth, it.videoFrameHeight) }
                } else null
            } catch (e: Exception) {
                null
            }
            val maxArea = recordMax?.let { it.width * it.height } ?: Int.MAX_VALUE
            Log.d("AWA", "Largest streamable size (camcorder profile): $recordMax")

            val raw = HashSet<Size>()
            raw.addAll(preview)
            raw.addAll(video)
            if (!forRtsp) raw.addAll(yuv)

            val list = raw.filter { isUsableSize(it) && it.width * it.height <= maxArea }
                .map { StreamResolution(it) }
                .sortedBy { it.size.width * it.size.height }
            Log.d(
                "AWA",
                "Resolutions (${if (lensFacing == CameraSelector.LENS_FACING_BACK) "back" else "front"}, " +
                        "${if (forRtsp) "RTSP" else "MJPEG"}): ${list.joinToString { it.key }}"
            )
            list.ifEmpty { StreamResolution.FALLBACK }
        } catch (e: Exception) {
            Log.e("AWA", "Could not read camera resolutions", e)
            StreamResolution.FALLBACK
        }
    }

    /** Re-reads the resolution list for the current camera and mode, and keeps the selection valid. */
    private fun refreshResolutions() {
        val list = queryResolutions(
            _settings.value.lensFacing,
            _streamMode.value == StreamMode.H264_RTSP
        )
        val current = _settings.value.resolution
        // Don't change the size under a running RTSP stream
        val chosen = if (current in list || rtspCamera != null) {
            current
        } else {
            val area = current.size.width * current.size.height
            list.minByOrNull { abs(it.size.width * it.size.height - area) } ?: current
        }
        _settings.value = _settings.value.copy(supportedResolutions = list, resolution = chosen)
    }

    fun initialize(context: Context) {
        appContext = context.applicationContext
        refreshResolutions()

        // 1. Viewer Connection Callbacks
        VideoStreamServer.onUserConnected = {
            jpegViewerCount.incrementAndGet()
        }

        VideoStreamServer.onUserDisconnected = {
            jpegViewerCount.updateAndGet { (it - 1).coerceAtLeast(0) }
        }

        VideoStreamServer.onClientActivityChanged = { active ->
            mainHandler.post {
                // Activity events can be queued while Camera2 is stopping. Read
                // the current lease map when handling the event so an old
                // inactive notification cannot tear down a newly reacquired feed.
                val shouldBeActive = VideoStreamServer.hasActiveActivityClients
                if (active != shouldBeActive) {
                    Log.d("AWA", "Activity callback stale (event=$active current=$shouldBeActive)")
                }
                if (shouldBeActive) {
                    val wasActive = hasActiveClient
                    hasActiveClient = true
                    if (!_isServerRunning.value) return@post
                    if (_streamMode.value == StreamMode.H264_RTSP) {
                        startRtspWakeListener()
                        if (localPreviewPinned && rtspCamera == null) scheduleRtspCameraStart()
                    } else if (!wasActive || mjpegCamera == null) {
                        startActiveStream()
                    }
                } else {
                    if (!hasActiveClient) return@post
                    hasActiveClient = false
                    if (!_isServerRunning.value) return@post
                    if (_streamMode.value == StreamMode.H264_RTSP) {
                        val viewerCount = rtspCamera?.getStreamClient()?.getNumClients() ?: 0
                        if (viewerCount == 0 && !localPreviewPinned) {
                            stopRtspCamera()
                            startRtspWakeListener()
                        }
                    } else {
                        stopActiveStream()
                    }
                }
            }
        }

        // 2. Features Provider
        VideoStreamServer.featuresProvider = {
            val s = _settings.value
            val currentMode = _streamMode.value
            val maxZoom = getMaxZoom()
            val minZoom = getMinZoom()
            VideoStreamServer.FeaturesResponse(
                // CHANGED: only advertise resolutions the camera can really deliver
                resolutions = resolutionsForCurrentMode().map { it.key },
                manual_focus = true,
                exposure_lower = s.exposureRange.first,
                exposure_upper = s.exposureRange.last,
                stream_protocol = currentMode,
                server_port = 8080, // TODO - Give users option to modify it
                zoom_max = maxZoom,
                zoom_min = minZoom,
                has_zoom = maxZoom > minZoom,
                rtsp_port = if (currentMode == StreamMode.H264_RTSP) rtspPort else null,
                fps = s.targetFps
            )
        }

        // 3. Settings Provider
        VideoStreamServer.settingsProvider = {
            val s = _settings.value
            val streamSize = if (_streamMode.value == StreamMode.H264_RTSP) {
                val width = rtspCamera?.streamWidth ?: 0
                val height = rtspCamera?.streamHeight ?: 0
                if (width > 0 && height > 0) Size(width, height) else s.resolution.size
            } else {
                s.activeSize ?: s.resolution.size
            }
            VideoStreamServer.SettingsResponse(
                camera = if (s.lensFacing == CameraSelector.LENS_FACING_BACK) "back" else "front",
                // Use the active CameraX analysis size for MJPEG and the RootEncoder size for RTSP.
                resolution_str = "${streamSize.width}x${streamSize.height}",
                zoom = s.zoom,
                flash = s.isFlashEnabled,
                exposure_index = s.exposureIndex,
                focus_mode = if (s.focusMode == FocusMode.AUTO) 0 else 1,
                focus_distance = s.focusDistance*1000,
                stream_quality = s.jpegQuality,
                has_flash_unit = s.hasFlashUnit,
                fps = s.targetFps,
            )
        }

        VideoStreamServer.statsProvider = {
            if (!_statisticsEnabled.value) {
                VideoStreamServer.StatsResponse(null, null, null, null, null, null)
            } else {
            val cpuSnapshot = runCatching {
                val cpuLine = File("/proc/stat").useLines { lines -> lines.firstOrNull() }
                    ?: throw IllegalStateException("CPU statistics are unavailable")
                val values = cpuLine.trim().split(Regex("\\s+")).drop(1).map(String::toLong)
                if (values.size < 4) throw IllegalStateException("CPU statistics are incomplete")
                val total = values.sum()
                val idle = values[3] + (values.getOrNull(4) ?: 0L)
                total to (total - idle)
            }.getOrNull()
            val cpuPercent = synchronized(this) {
                val previousTotal = cpuSampleTotal
                val previousBusy = cpuSampleBusy
                cpuSampleTotal = cpuSnapshot?.first
                cpuSampleBusy = cpuSnapshot?.second
                if (cpuSnapshot == null || previousTotal == null || previousBusy == null) {
                    null
                } else {
                    val totalDelta = (cpuSnapshot.first - previousTotal).coerceAtLeast(0L)
                    val busyDelta = (cpuSnapshot.second - previousBusy).coerceAtLeast(0L)
                    if (totalDelta == 0L) null else
                        (busyDelta.toDouble() / totalDelta * 100.0).coerceIn(0.0, 100.0).toFloat()
                }
            }
            val batteryInfo = appContext
                ?.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            val batteryTempC = batteryInfo
                ?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, -1)
                ?.takeIf { it >= 0 }
                ?.div(10f)
            val batteryLevel = batteryInfo?.let { intent ->
                val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
                val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, -1)
                if (level >= 0 && scale > 0) (level * 100f / scale).toInt().coerceIn(0, 100) else null
            }
            val batteryStatus = batteryInfo?.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
            val isCharging = batteryStatus?.let { it == BatteryManager.BATTERY_STATUS_CHARGING }
            val rtspCameraActive = _streamMode.value == StreamMode.H264_RTSP && rtspCamera != null
            val configuredFps = _settings.value.targetFps.takeIf { it > 0 } ?: 30
            VideoStreamServer.StatsResponse(
                mobile_cpu_percent = cpuPercent,
                mobile_battery_temp_c = batteryTempC,
                mobile_battery_level_percent = batteryLevel,
                mobile_is_charging = isCharging,
                mobile_fps = if (_streamMode.value == StreamMode.MJPEG) measuredMjpegFps
                    else if (rtspCameraActive) (rtspMeasuredFps ?: configuredFps.toFloat()) else null,
                mobile_bandwidth_mbps = if (_streamMode.value == StreamMode.MJPEG)
                    VideoStreamServer.currentMjpegBandwidthMbps()
                    else VideoStreamServer.currentRtspBandwidthMbps(),
                mobile_frame_bytes = if (_streamMode.value == StreamMode.MJPEG)
                    lastJpegBytes.takeIf { it > 0 } else null,
                mobile_capture_fps = if (_streamMode.value == StreamMode.MJPEG) measuredSourceFps
                    else if (rtspCameraActive) rtspMeasuredFps else null,
                mobile_encode_ms = if (_streamMode.value == StreamMode.MJPEG) measuredEncodeMs else null,
                mobile_encoder = if (_streamMode.value == StreamMode.MJPEG) {
                    when {
                        usingHardwareJpeg -> "hw"
                        HardwareJpegEncoder.lastFailure != null ->
                            "sw: ${HardwareJpegEncoder.lastFailure}"
                        else -> "sw"
                    }
                } else null,
                mobile_fps_range = if (rtspCameraActive) {
                    listOfNotNull(
                        rtspAppliedFpsRange?.let { "applied=$it" },
                        rtspSupportedFpsRanges?.let { "supported=$it" }
                    ).joinToString(" ").ifEmpty { null }
                } else null
            )
            }
        }

        // 4. Remote Control Settings Callback
        VideoStreamServer.onSettingsUpdated = { update ->
            val isRtspActive = _streamMode.value == StreamMode.H264_RTSP && rtspCamera != null
            val requestedRes = update.resolution_str?.let { rs ->
                resolutionsForCurrentMode().find { it.key == rs }
            }

            if (update.resolution_str != null && isRtspActive) {
                "Cannot change resolution while RTSP stream is active. Stop the stream first."
            } else if (update.resolution_str != null && requestedRes == null) {
                // Reject sizes this camera does not offer
                "Resolution ${update.resolution_str} is not supported by this camera."
            } else {
                viewModelScope.launch(Dispatchers.Main) {
                    update.switchCamera?.let { if (it) switchCamera() }

                    update.autofocus?.let { enable ->
                        if (enable) {
                            _settings.value = _settings.value.copy(focusMode = FocusMode.AUTO)
                            cancelFocusAndMetering()
                        }
                    }
                    update.focus_distance?.let { dist ->
                        _settings.value = _settings.value.copy(focusMode = FocusMode.MANUAL)
                        val normalized = (dist.coerceIn(1f, 1000f) - 1f) / 999f
                        setFocusDistance(normalized)
                    }
                    update.focus_mode?.let {mode ->
                        Log.d("AWA","$mode")
                        if (mode == 1 ){
                            _settings.value = _settings.value.copy(focusMode = FocusMode.MANUAL)
                        }
                        else if (mode == 0){
                            _settings.value = _settings.value.copy(focusMode = FocusMode.AUTO)
                            cancelFocusAndMetering()
                        }
                    }
                    update.exposure_index?.let { setExposure(it) }

                    update.flash?.let { enable ->
                        if (_streamMode.value == StreamMode.MJPEG && mjpegCamera?.cameraInfo?.hasFlashUnit() == false) {
                            return@let
                        }
                        _settings.value = _settings.value.copy(isFlashEnabled = enable)
                        applyFlash(enable)
                    }

                    update.zoom?.let { setZoom(it) }

                    requestedRes?.let { setResolution(it) }
                    update.camera?.let { state ->
                        val requestedFacing = if (state == "back") CameraSelector.LENS_FACING_BACK else CameraSelector.LENS_FACING_FRONT
                        if (_settings.value.lensFacing != requestedFacing) {
                            setCameraFacing(back = state == "back")
                        }
                    }
                    update.stream_quality?.let { value ->
                        _settings.value = _settings.value.copy(jpegQuality = value.coerceIn(10, 100))
                    }
                    update.fps?.let { setTargetFps(it) }
                }
                null
            }
        }

        VideoStreamServer.audioProvider = {
            VideoStreamServer.AudioStateResponse(
                enabled = _audioEnabled.value && _hasAudioPermission.value,
                muted = _audioMuted.value,
                permission_granted = _hasAudioPermission.value,
                supported_in_mode = _streamMode.value == StreamMode.H264_RTSP
            )
        }

        VideoStreamServer.onAudioUpdated = { update ->
            val wantsEnable = update.enabled == true
            if (wantsEnable && !hasRecordAudioPermission()) {
                "RECORD_AUDIO permission has not been granted on the phone."
            } else {
                viewModelScope.launch(Dispatchers.Main) {
                    update.enabled?.let { setAudioEnabled(it) }
                    update.muted?.let { setAudioMuted(it) }
                }
                null
            }
        }

        VideoStreamServer.start(8080)
        val preferences = context.applicationContext.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
        val savedMode = preferences.getString("stream_mode", StreamMode.H264_RTSP.name)
        _streamMode.value = runCatching { StreamMode.valueOf(savedMode ?: StreamMode.H264_RTSP.name) }
            .getOrDefault(StreamMode.H264_RTSP)
        _wirelessDiscoveryEnabled.value = preferences.getBoolean("wireless_discovery_enabled", true)
        _statisticsEnabled.value = preferences.getBoolean("statistics_enabled", true)
        _lowLatencyMode.value = preferences.getBoolean("low_latency_mode", true)
        _backgroundStreamingEnabled.value = preferences.getBoolean("background_streaming_enabled", true)
        val micGranted = hasRecordAudioPermission()
        _hasAudioPermission.value = micGranted
        // Microphone audio starts OFF. The desktop client mirrors its own audio
        // toggle onto POST /audio, so the user opts in from the same switch they
        // use to listen — a phone that starts capturing the moment a stream
        // opens is not something to leave implicit.
        _audioEnabled.value = preferences.getBoolean("audio_enabled", false) && micGranted
        _audioMuted.value = preferences.getBoolean("audio_muted", false)
        refreshResolutions()
        StreamForegroundService.onStopRequested = {
            mainHandler.post {
                if (_isServerRunning.value) toggleServer()
            }
        }
        if (_wirelessDiscoveryEnabled.value) {
            AwaDiscovery.register(context.applicationContext, 8080, _streamMode.value.name)
        }
        if (_isServerRunning.value && _streamMode.value == StreamMode.H264_RTSP) {
            startRtspWakeListener()
            if (_backgroundStreamingEnabled.value) {
                StreamForegroundService.start(
                    context.applicationContext,
                    withMicrophone = shouldStreamAudio(),
                    isStreaming = false
                )
            }
        }
    }

    private fun hasRecordAudioPermission(): Boolean {
        val ctx = appContext ?: return false
        return ContextCompat.checkSelfPermission(
            ctx,
            Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED
    }

    /** Called by UI after runtime permission result or resume. */
    fun refreshAudioPermission(enableIfGranted: Boolean = false) {
        val granted = hasRecordAudioPermission()
        _hasAudioPermission.value = granted
        val prefs = appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
        if (!granted) {
            if (_audioEnabled.value) {
                _audioEnabled.value = false
                if (_streamMode.value == StreamMode.H264_RTSP && rtspCamera != null) {
                    restartRtspCamera("audio permission revoked")
                }
            }
            return
        }
        // Granting the permission no longer turns audio on by itself: the
        // desktop's audio switch is the control surface, and it sends the
        // explicit enable below.
        if (enableIfGranted) {
            setAudioEnabled(true)
        }
    }

    fun setAudioEnabled(enabled: Boolean) {
        val prefs = appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
        if (enabled && !hasRecordAudioPermission()) {
            _hasAudioPermission.value = false
            _audioEnabled.value = false
            return
        }
        val changed = _audioEnabled.value != enabled
        _audioEnabled.value = enabled
        prefs?.edit()?.putBoolean("audio_enabled", enabled)?.apply()
        if (changed && _streamMode.value == StreamMode.H264_RTSP && rtspCamera != null) {
            // Restart RTSP so the SDP adds/removes the AAC track cleanly.
            restartRtspCamera("audio enabled=$enabled")
        }
    }

    fun setAudioMuted(muted: Boolean) {
        _audioMuted.value = muted
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("audio_muted", muted)?.apply()
        applyAudioMuteState()
    }

    fun toggleAudioMuted() {
        setAudioMuted(!_audioMuted.value)
    }

    private fun shouldStreamAudio(): Boolean =
        _audioEnabled.value && hasRecordAudioPermission()

    private fun applyAudioMuteState() {
        val cam = rtspCamera ?: return
        if (!rtspAudioPrepared) return
        val shouldMute = _audioMuted.value || _audioInterrupted.value
        runCatching {
            if (shouldMute) {
                cam.disableAudio()
            } else {
                cam.enableAudio()
            }
        }.onFailure {
            Log.w("AWA", "Failed to apply RTSP audio mute=$shouldMute", it)
        }
    }

    fun setWirelessDiscoveryEnabled(enabled: Boolean) {
        _wirelessDiscoveryEnabled.value = enabled
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("wireless_discovery_enabled", enabled)?.apply()
        if (enabled) {
            appContext?.let { AwaDiscovery.register(it, 8080, _streamMode.value.name) }
        } else {
            AwaDiscovery.unregister()
        }
    }

    fun setStatisticsEnabled(enabled: Boolean) {
        _statisticsEnabled.value = enabled
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("statistics_enabled", enabled)?.apply()
    }

    fun setLowLatencyMode(enabled: Boolean) {
        val changed = _lowLatencyMode.value != enabled
        _lowLatencyMode.value = enabled
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("low_latency_mode", enabled)?.apply()
        if (changed && _streamMode.value == StreamMode.H264_RTSP && rtspCamera != null) {
            restartRtspCamera("low_latency_mode=$enabled")
        }
    }

    fun setBackgroundStreamingEnabled(enabled: Boolean) {
        _backgroundStreamingEnabled.value = enabled
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putBoolean("background_streaming_enabled", enabled)?.apply()
        val ctx = appContext ?: return
        if (enabled && _isServerRunning.value) {
            StreamForegroundService.start(
                ctx,
                withMicrophone = shouldStreamAudio(),
                isStreaming = rtspCamera != null || mjpegCamera != null
            )
        } else if (!enabled && rtspCamera == null && mjpegCamera == null) {
            StreamForegroundService.stop(ctx)
        }
    }

    /** Capped low-latency bitrate by resolution to avoid Wi-Fi bufferbloat. */
    private fun lowLatencyBitrateFor(size: Size): Int {
        val pixels = size.width * size.height
        return when {
            pixels >= 3840 * 2160 -> 10_000_000
            pixels >= 1920 * 1080 -> 6_000_000
            pixels >= 1280 * 720 -> 4_000_000
            else -> 2_500_000
        }
    }

    /**
     * Bitrate for normal (non-low-latency) mode, scaled by resolution.
     *
     * This used to be a flat 16 Mbps whatever the size. At 720p30 that is
     * 0.58 bits per pixel - roughly four times what the encoder can usefully
     * spend - so the excess went onto the Wi-Fi link as queueing, which shows
     * up as latency and stutter rather than as picture quality. 1080p keeps
     * the full 16 Mbps because there it is only 0.26 bpp, i.e. actually useful.
     */
    private fun qualityBitrateFor(size: Size): Int {
        val pixels = size.width * size.height
        return when {
            pixels >= 3840 * 2160 -> 20_000_000
            pixels >= 1920 * 1080 -> 16_000_000
            pixels >= 1280 * 720 -> 8_000_000
            else -> 4_000_000
        }
    }

    // --- Unified start/stop ---
    fun toggleServer() {
        if (_isServerRunning.value) {
            _isServerRunning.value = false
            stopActiveStream()
            appContext?.let { StreamForegroundService.stop(it) }
        } else {
            _isServerRunning.value = true
            if (_streamMode.value == StreamMode.H264_RTSP) {
                startRtspWakeListener()
                if (_backgroundStreamingEnabled.value) {
                    appContext?.let {
                        StreamForegroundService.start(it, withMicrophone = shouldStreamAudio(), isStreaming = false)
                    }
                }
            } else if (hasActiveClient) {
                startActiveStream()
            }
        }
    }

    fun setStreamMode(mode: StreamMode) {
        if (_streamMode.value == mode) return
        val wasRunning = _isServerRunning.value

        if (wasRunning) stopActiveStream()
        _streamMode.value = mode
        appContext?.getSharedPreferences("awa_settings", Context.MODE_PRIVATE)
            ?.edit()?.putString("stream_mode", mode.name)?.apply()
        refreshResolutions()
        if (_wirelessDiscoveryEnabled.value) {
            AwaDiscovery.unregister()
            appContext?.let { AwaDiscovery.register(it, 8080, mode.name) }
        }

        if (!wasRunning) return
        if (mode == StreamMode.H264_RTSP) {
            startRtspWakeListener()
            if (localPreviewPinned) scheduleRtspCameraStart()
        } else if (hasActiveClient) {
            startActiveStream()
        }
    }

    private fun startActiveStream() {
        when (_streamMode.value) {
            StreamMode.MJPEG -> {
                _isPreviewActive.value = true
                if (lifecycleOwner != null && previewView != null && mjpegCamera == null) bindCamera()
            }
            StreamMode.H264_RTSP -> startRtspWakeListener()
        }
    }

    private fun stopActiveStream() {
        when (_streamMode.value) {
            StreamMode.MJPEG -> {
                unbindCamera()
                _isPreviewActive.value = false
            }
            StreamMode.H264_RTSP -> {
                stopRtspWakeListener()
                stopRtspCamera()
            }
        }
        hideLocalPreview(restoreRtspWakeListener = false)
    }

    // --- Touch-driven local preview ---

    fun notifyScreenTapped() {
        if (!_isServerRunning.value) return
        localPreviewPinned = true
        _showLocalPreview.value = true
        startPreviewHideTimer()
        if (_streamMode.value == StreamMode.H264_RTSP) {
            if (rtspCamera == null) scheduleRtspCameraStart()
        }
    }

    private fun startPreviewHideTimer() {
        hidePreviewRunnable?.let { mainHandler.removeCallbacks(it) }
        val runnable = Runnable { hideLocalPreview() }
        hidePreviewRunnable = runnable
        mainHandler.postDelayed(runnable, previewPeekDurationMs)
    }

    private fun hideLocalPreview(restoreRtspWakeListener: Boolean = true) {
        hidePreviewRunnable?.let { mainHandler.removeCallbacks(it) }
        hidePreviewRunnable = null
        localPreviewPinned = false
        _showLocalPreview.value = false
        if (_streamMode.value == StreamMode.H264_RTSP &&
            (rtspCamera?.getStreamClient()?.getNumClients() ?: 0) == 0
        ) {
            stopRtspCamera()
            if (restoreRtspWakeListener && _isServerRunning.value) startRtspWakeListener()
        }
    }

    private fun buildConnectChecker() = object : ConnectChecker {
        override fun onConnectionStarted(url: String) {
            Log.d("AWA", "RTSP: connection started, url=$url")
        }
        override fun onConnectionSuccess() {
            Log.d("AWA", "RTSP: stream checker reported success")
        }
        override fun onConnectionFailed(reason: String) {
            Log.e("AWA", "RTSP: connection failed - $reason")
        }
        override fun onNewBitrate(bitrate: Long) { }
        override fun onDisconnect() {
            Log.d("AWA", "RTSP: stream checker reported disconnect")
        }
        override fun onAuthError() {
            Log.e("AWA", "RTSP: auth error")
        }
        override fun onAuthSuccess() {
            Log.d("AWA", "RTSP: auth success")
        }
    }

    fun attachPreviewSurface(context: Context, owner: LifecycleOwner, preview: PreviewView) {
        appContext = context.applicationContext
        lifecycleOwner = owner
        previewView = preview
        if (_streamMode.value == StreamMode.MJPEG && _isServerRunning.value && hasActiveClient) {
            _isPreviewActive.value = true
            bindCamera()
        }
    }

    fun attachRtspPreviewSurface(view: OpenGlView) {
        Log.d("AWA", "Attach rtsp preview called")
        openGlView = view
        try {
            rtspCamera?.replaceView(view)
            rtspCamera?.startPreview()
        } catch (e: Exception) {
            Log.e("AWA", "RTSP replaceView(view) failed", e)
        }
    }

    fun detachRtspPreviewSurface() {
        val ctx = appContext
        val wasAttached = openGlView != null
        openGlView = null
        if (ctx != null && wasAttached) {
            try {
                if (rtspCamera?.isOnPreview == true) {
                    rtspCamera?.stopPreview()
                }
                rtspCamera?.replaceView(ctx)
            } catch (e: Exception) {
                Log.e("AWA", "RTSP replaceView(context) failed", e)
            }
        }
    }

    private fun startRtspCamera() {
        rtspStartRunnable = null
        if (!_isServerRunning.value || (!rtspWakeRequested && !localPreviewPinned) ||
            _streamMode.value != StreamMode.H264_RTSP
        ) return
        if (rtspCamera != null) return
        stopRtspWakeListener(clearRequested = false)
        val ctx = appContext ?: return
        val s = _settings.value

        val camera = RtspServerCamera2(ctx, buildConnectChecker(), rtspPort)
        rtspCamera = camera
        val activeRtspClients = mutableSetOf<ServerClient>()
        val rtspClientBitrates = ConcurrentHashMap<ServerClient, Long>()
        camera.getStreamClient().setClientListener(object : ClientListener {
            override fun onClientConnected(client: ServerClient) {
                mainHandler.post {
                    if (rtspCamera !== camera) return@post
                    activeRtspClients.add(client)
                    rtspClientBitrates[client] = 0L
                    cancelRtspIdleStop()
                    rtspWakeRequested = false
                    Log.d("AWA", "RTSP: viewer connected; count=${activeRtspClients.size}")
                    _isPreviewActive.value = true
                    if (!localPreviewPinned) _showLocalPreview.value = true
                }
            }

            override fun onClientDisconnected(client: ServerClient) {
                mainHandler.post {
                    if (!activeRtspClients.remove(client) || rtspCamera !== camera) return@post
                    rtspClientBitrates.remove(client)
                    VideoStreamServer.setRtspBandwidthMbps(
                        rtspClientBitrates.values.sum() / 1_000_000f
                    )
                    val noViewersRemain = activeRtspClients.isEmpty()
                    Log.d("AWA", "RTSP: viewer disconnected; count=${activeRtspClients.size}")
                    _isPreviewActive.value = !noViewersRemain
                    if (noViewersRemain && !localPreviewPinned) {
                        _showLocalPreview.value = false
                        scheduleRtspIdleStop(camera, activeRtspClients, RTSP_LAST_VIEWER_GRACE_MS)
                    }
                }
            }

            override fun onClientNewBitrate(bitrate: Long, client: ServerClient) {
                // RootEncoder reports this per-client bitrate in bits per second.
                rtspClientBitrates[client] = bitrate.coerceAtLeast(0L)
                VideoStreamServer.setRtspBandwidthMbps(
                    rtspClientBitrates.values.sum() / 1_000_000f
                )
            }
        })

        val lowLat = _lowLatencyMode.value
        // 0 means "camera default"; RootEncoder needs an explicit rate. Keep the
        // user's choice here — the low-latency path used to hard-code 30 fps,
        // which silently capped every 60 fps stream at half the rate.
        val rtspFps = s.targetFps.takeIf { it > 0 } ?: 30
        val targetBitrate =
            if (lowLat) lowLatencyBitrateFor(s.resolution.size) else qualityBitrateFor(s.resolution.size)
        val iFrameInterval = if (lowLat) 1 else 2
        val videoOk = try {
            // Always prefer the SoC's H.264 block. RootEncoder's default is
            // FIRST_COMPATIBLE_FOUND, which hands back whichever encoder the
            // codec list happens to list first - on some devices that is the
            // software one, and a software 720p30 H.264 encode is the single
            // most expensive thing this app can do. The fallback argument keeps
            // devices without a hardware encoder working exactly as before.
            //
            // Note: avoid raw AVCProfileBaseline (profile 66 without constrained
            // flag), which Windows D3D11VA hardware decoders reject.
            camera.forceCodecType(
                CodecUtil.CodecType.HARDWARE,
                CodecUtil.CodecType.FIRST_COMPATIBLE_FOUND
            )
            if (lowLat) {
                // 1s GOP and a capped bitrate to avoid Wi-Fi/TCP bufferbloat.
                camera.prepareVideo(
                    s.resolution.size.width,
                    s.resolution.size.height,
                    rtspFps,
                    targetBitrate,
                    iFrameInterval,
                    0
                )
            } else {
                // 0 = no rotation; RootEncoder keeps its own GOP default here.
                camera.prepareVideo(s.resolution.size.width, s.resolution.size.height, rtspFps, targetBitrate, 0)
            }
        } catch (e: Exception) {
            Log.e("AWA", "RTSP prepareVideo threw", e)
            false
        }
        Log.d("AWA", "RTSP video config: lowLat=$lowLat bitrate=$targetBitrate gop=${iFrameInterval}s ok=$videoOk")
        val wantAudio = shouldStreamAudio()
        val audioOk = if (wantAudio) {
            try {
                // AAC-LC, 48 kHz, mono, 128 kbps with hardware AEC & noise suppression
                camera.prepareAudio(
                    rtspAudioBitrate,
                    rtspAudioSampleRate,
                    false, // mono
                    true,  // echoCanceler
                    true   // noiseSuppressor
                )
            } catch (e: Exception) {
                Log.e("AWA", "RTSP prepareAudio threw; continuing video-only", e)
                false
            }
        } else {
            false
        }
        rtspAudioPrepared = audioOk
        camera.getStreamClient().setOnlyVideo(!audioOk)
        Log.d("AWA", "RTSP prepareVideo=$videoOk wantAudio=$wantAudio prepareAudio=$audioOk onlyVideo=${!audioOk}")

        if (videoOk) {
            StreamForegroundService.start(ctx, withMicrophone = audioOk)
            if (audioOk) {
                audioFocusController?.stop()
                audioFocusController = AudioFocusController(ctx) { interrupted ->
                    mainHandler.post {
                        _audioInterrupted.value = interrupted
                        applyAudioMuteState()
                    }
                }.also { it.start() }
            }
            val flashAvailable = camera.cameraCharacteristics
                .get(CameraCharacteristics.FLASH_INFO_AVAILABLE) ?: false
            val minExposure = runCatching { camera.minExposure }.getOrDefault(0)
            val maxExposure = runCatching { camera.maxExposure }.getOrDefault(0)
            val currentExposure = _settings.value.exposureIndex.coerceIn(minExposure, maxExposure)
            _settings.value = _settings.value.copy(
                hasFlashUnit = flashAvailable,
                exposureRange = minExposure..maxExposure,
                exposureIndex = currentExposure
            )
            // Refresh the RTSP camera's supported zoom/exposure ranges now.
            // RootEncoder creates its Camera2 capture request asynchronously in
            // startStream(), so applying controls here would be ignored.
            val zoomRange = runCatching { camera.getZoomRange() }.getOrNull()
            val maxZoom = zoomRange?.upper ?: _settings.value.zoomMax
            val minZoom = zoomRange?.lower ?: _settings.value.zoomMin
            val currentZoom = _settings.value.zoom.coerceIn(minZoom, maxZoom)
            _settings.value = _settings.value.copy(zoomMin = minZoom, zoomMax = maxZoom, zoom = currentZoom)

            openGlView?.let { view ->
                try {
                    camera.replaceView(view)
                    camera.startPreview()
                } catch (e: Exception) {
                    Log.e("AWA", "RTSP replaceView during start failed", e)
                }
            }
            try {
                val controlsRestored = AtomicBoolean(false)
                camera.setFpsListener { measured ->
                    rtspMeasuredFps = measured.toFloat()
                    if (controlsRestored.compareAndSet(false, true)) {
                        mainHandler.post {
                            if (rtspCamera === camera) {
                                restoreRtspCameraControls(camera)
                                lockRtspFpsRange(camera, rtspFps)
                            }
                        }
                    }
                }
                rtspMeasuredFps = null
                rtspAppliedFpsRange = null
                rtspSupportedFpsRanges = null
                camera.startStream()
                applyAudioMuteState()
                rtspWakeRequested = false
                Log.d("AWA", "RTSP server started on port $rtspPort (audio=$rtspAudioPrepared)")
                if (!localPreviewPinned) {
                    scheduleRtspIdleStop(camera, activeRtspClients, RTSP_NO_VIEWER_TIMEOUT_MS)
                }
            } catch (e: Exception) {
                Log.e("AWA", "RTSP stream start failed", e)
                if (rtspCamera === camera) rtspCamera = null
                runCatching { camera.stopStream() }
                runCatching { camera.stopCamera() }
                rtspStoppedAtMs = System.currentTimeMillis()
                rtspWakeRequested = false
                startRtspWakeListener()
            }
        } else {
            Log.e("AWA", "RTSP: prepareVideo failed, not starting stream")
            rtspCamera = null
            runCatching { camera.stopStream() }
            runCatching { camera.stopCamera() }
            rtspStoppedAtMs = System.currentTimeMillis()
            rtspWakeRequested = false
            startRtspWakeListener()
        }
    }

    /** Apply saved controls after RootEncoder has produced its first camera frame. */
    private fun restoreRtspCameraControls(camera: RtspServerCamera2) {
        if (rtspCamera !== camera) return

        val settings = _settings.value
        val exposure = settings.exposureIndex.coerceIn(
            camera.minExposure,
            camera.maxExposure
        )
        camera.exposure = exposure

        val zoomRange = runCatching { camera.getZoomRange() }.getOrNull()
        val minZoom = zoomRange?.lower ?: settings.zoomMin
        val maxZoom = zoomRange?.upper ?: settings.zoomMax
        val zoom = settings.zoom.coerceIn(minZoom, maxZoom)
        _settings.value = settings.copy(
            exposureIndex = exposure,
            zoomMin = minZoom,
            zoomMax = maxZoom,
            zoom = zoom
        )
        runCatching { camera.setZoom(zoom) }
            .onFailure { Log.e("AWA", "RTSP zoom restore failed", it) }

        if (settings.focusMode == FocusMode.MANUAL) {
            applyManualFocus(settings.focusDistance)
        } else {
            val restored = runCatching { camera.enableAutoFocus() }
                .getOrElse {
                    Log.e("AWA", "RTSP autofocus restore failed", it)
                    false
                }
            if (!restored) Log.w("AWA", "RTSP autofocus restore was not accepted")
        }
        Log.d(
            "AWA",
            "RTSP controls restored after first frame: exposure=$exposure, zoom=$zoom, focus=${settings.focusMode}"
        )
    }

    /**
     * Pin the AE target frame rate instead of letting the HAL choose inside it.
     *
     * RootEncoder's own adaptFpsRange() picks the advertised range that merely
     * *contains* the requested rate and scores candidates by distance, so a
     * 60 fps request can land on a "30-60" range that the camera then runs at
     * 50 under 50 Hz lighting. Setting CONTROL_AE_TARGET_FPS_RANGE to an exact
     * [60, 60] removes that freedom. If the sensor has no exact range the
     * widest containing range is used, and the result is reported through
     * /stats so a shortfall can be attributed rather than guessed at.
     */
    private fun lockRtspFpsRange(camera: RtspServerCamera2, targetFps: Int) {
        if (rtspCamera !== camera) return
        val size = _settings.value.resolution.size
        val facing = runCatching { camera.cameraFacing }.getOrNull()
        val supported = runCatching { camera.getSupportedFps(size, facing) }
            .getOrNull()
            .orEmpty()
        rtspSupportedFpsRanges = supported
            .joinToString(" ") { "${it.lower}-${it.upper}" }
            .ifEmpty { null }
        if (supported.isEmpty()) {
            Log.w("AWA", "RTSP: camera advertises no fps ranges; leaving the request alone")
            return
        }

        val exact = supported.firstOrNull { it.lower == targetFps && it.upper == targetFps }
        val chosen = exact
            ?: supported.filter { it.lower <= targetFps && it.upper >= targetFps }
                .maxByOrNull { it.upper }
        if (chosen == null) {
            Log.w("AWA", "RTSP: no advertised range covers $targetFps fps; leaving the request alone")
            return
        }
        if (exact == null) {
            Log.i("AWA", "RTSP: sensor has no exact $targetFps fps range; using $chosen")
        }

        val manager = rtspCameraManager(camera) ?: run {
            Log.w("AWA", "RTSP: Camera2ApiManager unreachable; RootEncoder keeps the range")
            return
        }
        val applied = runCatching {
            manager.setCustomRequest { builder ->
                builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, chosen)
                rtspAppliedFpsRange = "[${chosen.lower}, ${chosen.upper}]"
            }
        }.getOrElse {
            Log.e("AWA", "RTSP: applying AE range $chosen failed", it)
            false
        }
        Log.i("AWA", "RTSP: AE target range $chosen applied=$applied")
    }

    /** Camera2Base keeps its Camera2ApiManager private and exposes no getter. */
    private fun rtspCameraManager(camera: RtspServerCamera2): Camera2ApiManager? {
        if (!cameraManagerFieldLookedUp) {
            cameraManagerFieldLookedUp = true
            var type: Class<*>? = camera.javaClass
            while (type != null && cameraManagerField == null) {
                cameraManagerField = runCatching { type.getDeclaredField("cameraManager") }
                    .getOrNull()
                    ?.apply { isAccessible = true }
                type = type.superclass
            }
        }
        return runCatching { cameraManagerField?.get(camera) as? Camera2ApiManager }
            .getOrNull()
    }

    private fun startRtspWakeListener() {
        if (!_isServerRunning.value || _streamMode.value != StreamMode.H264_RTSP ||
            rtspCamera != null || rtspWakeRequested || rtspWakeServerSocket != null
        ) return

        val socket = try {
            ServerSocket().apply {
                reuseAddress = true
                bind(InetSocketAddress(rtspPort))
            }
        } catch (e: Exception) {
            Log.w("AWA", "RTSP wake listener bind failed; retrying", e)
            if (rtspWakeRetryRunnable == null) {
                val retry = Runnable {
                    rtspWakeRetryRunnable = null
                    startRtspWakeListener()
                }
                rtspWakeRetryRunnable = retry
                mainHandler.postDelayed(retry, RTSP_CAMERA_RESTART_DELAY_MS)
            }
            return
        }

        rtspWakeServerSocket = socket
        val thread = Thread({
            try {
                socket.accept().use { /* AWC retries after this wake-up connection. */ }
                mainHandler.post {
                    if (rtspWakeServerSocket !== socket) return@post
                    stopRtspWakeListener(clearRequested = false)
                    if (_isServerRunning.value && _streamMode.value == StreamMode.H264_RTSP) {
                        rtspWakeRequested = true
                        Log.d("AWA", "RTSP client detected; starting camera")
                        scheduleRtspCameraStart()
                    }
                }
            } catch (e: SocketException) {
                if (!socket.isClosed) Log.e("AWA", "RTSP wake listener failed", e)
            } catch (e: Exception) {
                Log.e("AWA", "RTSP wake listener failed", e)
                mainHandler.post {
                    if (rtspWakeServerSocket === socket) {
                        stopRtspWakeListener()
                        startRtspWakeListener()
                    }
                }
            }
        }, "AWA-RTSP-Wake").apply {
            isDaemon = true
            start()
        }
        rtspWakeThread = thread
    }

    private fun stopRtspWakeListener(clearRequested: Boolean = true) {
        rtspWakeRetryRunnable?.let { mainHandler.removeCallbacks(it) }
        rtspWakeRetryRunnable = null
        val socket = rtspWakeServerSocket
        rtspWakeServerSocket = null
        rtspWakeThread = null
        runCatching { socket?.close() }
        if (clearRequested) rtspWakeRequested = false
    }

    private fun cancelRtspIdleStop() {
        rtspIdleStopRunnable?.let { mainHandler.removeCallbacks(it) }
        rtspIdleStopRunnable = null
    }

    private fun scheduleRtspIdleStop(
        camera: RtspServerCamera2,
        clients: Set<ServerClient>,
        delayMs: Long
    ) {
        cancelRtspIdleStop()
        val idleStop = Runnable {
            rtspIdleStopRunnable = null
            if (rtspCamera !== camera || clients.isNotEmpty() || localPreviewPinned ||
                !_isServerRunning.value || _streamMode.value != StreamMode.H264_RTSP
            ) return@Runnable

            Log.d("AWA", "No RTSP viewers; releasing camera and waiting for the next connection")
            stopRtspCamera()
            startRtspWakeListener()
        }
        rtspIdleStopRunnable = idleStop
        mainHandler.postDelayed(idleStop, delayMs)
    }

    private fun scheduleRtspCameraStart() {
        if (!_isServerRunning.value || (!rtspWakeRequested && !localPreviewPinned) ||
            _streamMode.value != StreamMode.H264_RTSP
        ) return
        if (rtspCamera != null) return
        rtspStartRunnable?.let { mainHandler.removeCallbacks(it) }
        val start = Runnable {
            rtspStartRunnable = null
            if (_isServerRunning.value && (rtspWakeRequested || localPreviewPinned) &&
                _streamMode.value == StreamMode.H264_RTSP && rtspCamera == null
            ) {
                startRtspCamera()
            }
        }
        rtspStartRunnable = start
        val elapsedSinceStop = System.currentTimeMillis() - rtspStoppedAtMs
        val delayMs = (RTSP_CAMERA_RESTART_DELAY_MS - elapsedSinceStop).coerceAtLeast(0L)
        mainHandler.postDelayed(start, delayMs)
    }

    private fun stopRtspCamera() {
        VideoStreamServer.setRtspBandwidthMbps(null)
        rtspStartRunnable?.let { mainHandler.removeCallbacks(it) }
        rtspStartRunnable = null
        cancelRtspIdleStop()
        audioFocusController?.stop()
        audioFocusController = null
        _audioInterrupted.value = false
        rtspAudioPrepared = false
        val camera = rtspCamera
        rtspCamera = null
        runCatching { camera?.stopStream() }
            .onFailure { Log.e("AWA", "RTSP stream stop failed", it) }
        runCatching { camera?.stopCamera() }
            .onFailure { Log.e("AWA", "RTSP camera stop failed", it) }
        if (camera != null) {
            rtspStoppedAtMs = System.currentTimeMillis()
            appContext?.let { ctx ->
                if (_backgroundStreamingEnabled.value && _isServerRunning.value) {
                    StreamForegroundService.start(ctx, withMicrophone = shouldStreamAudio(), isStreaming = false)
                } else {
                    StreamForegroundService.stop(ctx)
                }
            }
        }
        _isPreviewActive.value = false
    }

    private fun restartRtspCamera(reason: String) {
        if (rtspCamera == null) return
        Log.d("AWA", "Restarting RTSP camera — reason: $reason")

        // Every caller of this happens with a viewer attached: the mic was
        // toggled, low-latency mode flipped, resolution or frame rate changed.
        // The old code released the camera and fell back to the wake listener,
        // which parks a bare ServerSocket on 8554 and accepts exactly one
        // connection before closing it - so the client's reconnect was eaten,
        // it failed, waited a second, and only the second attempt got a stream.
        // That is a 1-2 s dead gap for a settings change that should just work.
        // Coming back on our own means the client's first reconnect succeeds.
        stopRtspCamera()
        rtspWakeRequested = true
        scheduleRtspCameraStart()
    }

    // --- MJPEG (CameraX) pipeline ---

    @OptIn(ExperimentalCamera2Interop::class)
    private fun bindCamera() {
        val ctx = appContext ?: return
        val owner = lifecycleOwner ?: return
        val preview = previewView ?: return
        val generation = ++mjpegBindGeneration
        val s = _settings.value

        val providerFuture = ProcessCameraProvider.getInstance(ctx)
        providerFuture.addListener({
            if (generation != mjpegBindGeneration || !_isServerRunning.value || !hasActiveClient || _streamMode.value != StreamMode.MJPEG) {
                return@addListener
            }
            val provider = providerFuture.get()
            cameraProvider = provider

            val cameraSelector = CameraSelector.Builder()
                .requireLensFacing(s.lensFacing)
                .build()

            val activeRes = s.resolution
            lastReportedSize = null
            nextFrameDeadlineNs = 0L
            limiterCap = -1
            sourceFrames = 0
            analyzerFrames = 0
            analyzerBusyNs = 0L
            analyzerWindowStart = System.nanoTime()
            measuredSourceFps = null
            measuredMjpegFps = null
            measuredEncodeMs = null
            // A MediaCodec JPEG encoder is bound to one frame size, and a
            // previous failure must not stop us retrying at a new resolution.
            releaseHardwareJpeg()
            _settings.value = _settings.value.copy(activeSize = null)

            // Selector for ImageAnalysis (the stream that is sent to the PC)
            val resSelector = ResolutionSelector.Builder()
                .setAspectRatioStrategy(
                    AspectRatioStrategy(activeRes.aspectRatio, AspectRatioStrategy.FALLBACK_RULE_AUTO)
                )
                .setResolutionStrategy(
                    ResolutionStrategy(activeRes.size, ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER)
                )
                .build()

            // CHANGED: Preview is back to CameraX's default size. Giving it the same 1080p selector
            // as ImageAnalysis (earlier change) made the J6 pipeline much slower and did not fix the stretch.
            val previewUseCase = Preview.Builder()
                .build().also {
                    it.setSurfaceProvider(preview.surfaceProvider)
                }

            val executor = cameraExecutor ?: Executors.newSingleThreadExecutor().also { cameraExecutor = it }

            val analysisBuilder = ImageAnalysis.Builder()
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .setResolutionSelector(resSelector)

            // The rate cap is enforced in the analyzer below rather than through
            // ImageAnalysis.Builder: CameraX 1.4 has no setTargetFrameRate(), and
            // throttling there would still run the camera at full speed. Dropping
            // frames before the NV21 conversion and JPEG encode is what actually
            // saves CPU, heat and bandwidth.
            //
            // Gating can only lower the rate, though. Above 30 fps the sensor
            // itself has to be asked to run faster, otherwise it stays on its
            // 30 fps default and "60 fps" just means "forward all 30". CameraX
            // exposes no direct API for that, so set the Camera2 AE range.
            if (s.targetFps > 30 && !fpsRangeUnsupported) {
                // Only ask for a rate the camera actually advertises: an
                // unsupported AE range can leave the session running while
                // delivering nothing at all.
                val advertised = runCatching {
                    cameraSelector.filter(provider.getAvailableCameraInfos())
                        .firstOrNull()
                        ?.let { Camera2CameraInfo.from(it) }
                        ?.getCameraCharacteristic(
                            CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES
                        )
                }.getOrNull()
                val fastest = advertised?.maxByOrNull { it.upper }
                if (fastest != null && fastest.upper >= s.targetFps) {
                    try {
                        Camera2Interop.Extender(analysisBuilder).setCaptureRequestOption(
                            CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE,
                            Range(fastest.upper, fastest.upper),
                        )
                    } catch (e: Exception) {
                        Log.w("AWA", "Could not request ${s.targetFps} fps from the camera", e)
                    }
                } else {
                    Log.i(
                        "AWA",
                        "Camera tops out at ${fastest?.upper ?: 30} fps; ${s.targetFps} fps is capped there"
                    )
                }
            }

            val imageAnalysis = analysisBuilder
                .build()
                .also {
                    it.setAnalyzer(executor) { imageProxy ->
                        val frameStart = System.nanoTime()
                        // Counted before the limiter, so this is the rate frames
                        // actually arrive at, not the rate we choose to keep.
                        sourceFrames++

                        if (!allowFrame(frameStart)) {
                            imageProxy.close()
                            return@setAnalyzer
                        }

                        try {
                            val width = imageProxy.width
                            val height = imageProxy.height
                            val fix = effectiveStretchFix()
                            val nv21 = if (kotlin.math.abs(fix - 1f) > 0.01f) {
                                imageProxyToNv21Corrected(imageProxy, fix)
                            } else {
                                imageProxyToNv21(imageProxy)
                            }

                            if (jpegViewerCount.get() > 0) {
                                try {
                                    val jpegQuality = _settings.value.jpegQuality
                                    val jpegBytes = encodeJpeg(nv21, width, height, jpegQuality)
                                    if (jpegBytes != null) {
                                        lastJpegBytes = jpegBytes.size
                                        currentFrame = jpegBytes
                                        VideoStreamServer.latestFrame = jpegBytes
                                        VideoStreamServer.notifyFrameAvailable()
                                    }
                                } catch (e: Exception) {
                                    Log.e("AWA", "JPEG compression failed", e)
                                }
                            }
                        } catch (e: Exception) {
                            Log.e("AWA", "Analyzer callback failed", e)
                        } finally {
                            val fw = imageProxy.width
                            val fh = imageProxy.height
                            imageProxy.close()
                            val nowNs = System.nanoTime()
                            if (lastReportedSize?.let { it.width != fw || it.height != fh } != false) {
                                val real = Size(fw, fh)
                                lastReportedSize = real
                                mainHandler.post { _settings.value = _settings.value.copy(activeSize = real) }
                            }
                            analyzerFrames++
                            analyzerBusyNs += nowNs - frameStart
                            if (nowNs - analyzerWindowStart >= 2_000_000_000L) {
                                val secs = (nowNs - analyzerWindowStart) / 1e9
                                measuredMjpegFps = (analyzerFrames / secs).toFloat()
                                measuredSourceFps = (sourceFrames / secs).toFloat()
                                measuredEncodeMs =
                                    (analyzerBusyNs.toFloat() / analyzerFrames / 1_000_000f)
                                VideoStreamServer.setMobileFps(measuredMjpegFps)
                                Log.d(
                                    "AWA",
                                    "Analyzer in: ${"%.1f".format(sourceFrames / secs)} fps, " +
                                            "kept ${"%.1f".format(analyzerFrames / secs)} fps, " +
                                            "busy ${analyzerBusyNs / analyzerFrames / 1_000_000} ms/frame, " +
                                            "${lastJpegBytes / 1024} KB/frame, size=${fw}x${fh}"
                                )
                                analyzerFrames = 0
                                sourceFrames = 0
                                analyzerBusyNs = 0L
                                analyzerWindowStart = nowNs
                            }
                        }
                    }
                }

            provider.unbindAll()
            val camera = try {
                provider.bindToLifecycle(owner, cameraSelector, previewUseCase, imageAnalysis)
            } catch (e: Exception) {
                // The selected resolution may not support the requested rate at
                // all (e.g. 1080p on a 720p60 sensor). Rebind without the hint
                // rather than leaving the user with a dead camera.
                if (fpsRangeUnsupported || s.targetFps <= 30) throw e
                fpsRangeUnsupported = true
                Log.w(
                    "AWA",
                    "Camera refused ${s.targetFps} fps at ${activeRes.label}; rebinding at its default rate",
                    e
                )
                null
            }
            if (camera == null) {
                bindCamera()
                return@addListener
            }
            mjpegCamera = camera
            StreamForegroundService.start(ctx, withMicrophone = false)
            Log.d(
                "AWA",
                "Requested ${activeRes.label} | preview=${previewUseCase.resolutionInfo?.resolution} " +
                        "analysis=${imageAnalysis.resolutionInfo?.resolution}"
            )
            val exposureState = camera.cameraInfo.exposureState
            val exposureRange = exposureState.exposureCompensationRange.lower..
                exposureState.exposureCompensationRange.upper
            val settingsToRestore = _settings.value
            val exposureToRestore = settingsToRestore.exposureIndex.coerceIn(
                exposureRange.first,
                exposureRange.last
            )
            _settings.value = settingsToRestore.copy(
                exposureRange = exposureRange,
                exposureIndex = exposureToRestore
            )
            if (exposureToRestore != exposureState.exposureCompensationIndex) {
                camera.cameraControl.setExposureCompensationIndex(exposureToRestore)
            }
            _settings.value = _settings.value.copy(
                hasFlashUnit = camera.cameraInfo.hasFlashUnit()  // add this field to CameraSettings
            )

            // Refresh zoom range for the bound camera and re-apply stored zoom
            val zoomState = camera.cameraInfo.zoomState.value
            val maxZoom = zoomState?.maxZoomRatio ?: _settings.value.zoomMax
            val minZoom = zoomState?.minZoomRatio ?: _settings.value.zoomMin
            val currentZoom = _settings.value.zoom.coerceIn(minZoom, maxZoom)
            _settings.value = _settings.value.copy(zoomMin = minZoom, zoomMax = maxZoom, zoom = currentZoom)
            if (currentZoom != 1f) {
                runCatching { camera.cameraControl.setZoomRatio(currentZoom) }
                    .onFailure { Log.e("AWA", "MJPEG zoom reapply failed", it) }
            }
            if (_settings.value.focusMode == FocusMode.MANUAL) {
                applyManualFocus(_settings.value.focusDistance)
            } else {
                cancelFocusAndMetering()
            }
        }, ContextCompat.getMainExecutor(ctx))
    }

    private fun unbindCamera() {
        mjpegBindGeneration++
        cameraProvider?.unbindAll()
        cameraExecutor?.shutdown()
        cameraExecutor = null
        cameraProvider = null
        currentFrame = null
        mjpegCamera = null
        releaseHardwareJpeg()
        VideoStreamServer.latestFrame = null
        appContext?.let { StreamForegroundService.stop(it) }
    }

    private fun releaseHardwareJpeg() {
        hardwareJpeg?.release()
        hardwareJpeg = null
        hardwareJpegUnsupported = false
    }

    /**
     * Deadline-accumulator rate limiter, the same scheme the desktop client uses.
     *
     * Comparing against the previous accepted frame (`now - last < interval`)
     * looks correct but quantises hard: when the camera delivers frames at
     * exactly the cap, jitter makes the measured interval a little short on
     * roughly every other frame, so half the frames are thrown away. 60 fps
     * turns into ~30, and 43.6 fps in practice. Advancing a deadline by exactly
     * one interval per accepted frame averages the jitter out instead.
     */
    private fun allowFrame(nowNs: Long): Boolean {
        val cap = _settings.value.targetFps
        if (cap != limiterCap) {
            limiterCap = cap
            nextFrameDeadlineNs = 0L
        }
        if (cap <= 0) return true

        val interval = 1_000_000_000L / cap
        val deadline = nextFrameDeadlineNs
        if (deadline == 0L) {
            nextFrameDeadlineNs = nowNs + interval
            return true
        }
        if (nowNs < deadline) return false
        // More than a whole interval late (stall, rebind, GC pause): resync
        // rather than trying to catch up with a burst of frames.
        nextFrameDeadlineNs =
            if (nowNs - deadline > interval) nowNs + interval else deadline + interval
        return true
    }

    /**
     * Encodes one NV21 frame as JPEG, preferring the SoC's JPEG block.
     *
     * The software path costs ~19 ms for 720p and ~44 ms for 1080p, which is
     * what limited MJPEG to ~52 and ~22 fps; the hardware path does the same
     * work in a couple of milliseconds. If the device has no usable encoder, or
     * it fails at any point, this falls back to the software path permanently
     * for the current binding so behaviour never regresses.
     */
    private fun encodeJpeg(nv21: ByteArray, width: Int, height: Int, quality: Int): ByteArray? {
        // A MediaCodec encoder is built for one frame size. Rebinding at a
        // different resolution must not reuse the old one: its input size check
        // would reject every frame and silently disable the hardware path.
        val current = hardwareJpeg
        if (current != null && !current.matches(width, height)) {
            current.release()
            hardwareJpeg = null
            hardwareJpegUnsupported = false
        }

        if (hardwareJpeg == null && !hardwareJpegUnsupported) {
            hardwareJpeg = HardwareJpegEncoder.create(width, height, quality)
            if (hardwareJpeg == null) hardwareJpegUnsupported = true
        }

        val hardware = hardwareJpeg
        if (hardware != null) {
            val encoded = hardware.encode(nv21, quality)
            if (encoded != null) {
                usingHardwareJpeg = true
                return encoded
            }
            if (!hardware.usable) {
                // The codec itself is gone (bad size, configure failure, or a
                // run of misses): stop trying and stay on software.
                Log.i("AWA", "Hardware JPEG encoder failed; back to software")
                hardwareJpeg = null
                hardwareJpegUnsupported = true
            } else {
                // One missed frame is scheduling noise, not a broken encoder.
                // Encoding this frame in software and trying hardware again on
                // the next one keeps the fast path alive; disabling it here is
                // what used to turn a single hiccup into ~19 ms per frame.
                Log.d(
                    "AWA",
                    "Hardware JPEG missed this frame (${HardwareJpegEncoder.lastFailure}); " +
                            "encoding it in software"
                )
            }
        }

        usingHardwareJpeg = false
        val yuvImage = YuvImage(nv21, ImageFormat.NV21, width, height, null)
        // Reuse one stream: reset() keeps the grown buffer, so a steady
        // 40-60 fps no longer re-allocates and re-copies the whole JPEG.
        val out = jpegStream ?: ByteArrayOutputStream(width * height / 4).also { jpegStream = it }
        out.reset()
        yuvImage.compressToJpeg(Rect(0, 0, width, height), quality, out)
        return out.toByteArray()
    }

    private fun imageProxyToNv21(image: androidx.camera.core.ImageProxy): ByteArray {
        val width = image.width
        val height = image.height
        val ySize = width * height
        val uvSize = width * height / 2
        // Reused across frames; see nv21Scratch. A buffer left over from a larger
        // resolution is fine - every consumer reads only the first
        // width*height*3/2 bytes.
        val needed = ySize + uvSize
        val nv21 = if (nv21Scratch.size >= needed) {
            nv21Scratch
        } else {
            ByteArray(needed).also { nv21Scratch = it }
        }

        val yBuffer = image.planes[0].buffer
        val uBuffer = image.planes[1].buffer
        val vBuffer = image.planes[2].buffer

        val yRowStride = image.planes[0].rowStride
        val uvRowStride = image.planes[1].rowStride
        val uvPixelStride = image.planes[1].pixelStride

        var outputOffset = 0
        if (yRowStride == width) {
            yBuffer.get(nv21, 0, ySize)
            outputOffset = ySize
        } else {
            var yOffset = 0
            for (i in 0 until height) {
                yBuffer.position(yOffset)
                yBuffer.get(nv21, outputOffset, width)
                outputOffset += width
                yOffset += yRowStride
            }
        }

        val uvHeight = height / 2
        val uvWidth = width / 2

        // The old loop called ByteBuffer.get() twice per chroma sample, i.e.
        // ~460k virtual calls for a single 720p frame (~2M at 1080p). Reading
        // each row in one bulk copy and then interleaving inside a plain
        // ByteArray is several times cheaper and allocates nothing per frame.
        val rowBytes = uvWidth * uvPixelStride
        val uRowStride = image.planes[1].rowStride
        val vRowStride = image.planes[2].rowStride
        val uLimit = uBuffer.limit()
        val vLimit = vBuffer.limit()

        // Anything unexpected about the layout falls back to the slow but
        // always-correct per-sample read.
        val fastUv = uvPixelStride in 1..2 &&
                uRowStride >= rowBytes && vRowStride >= rowBytes &&
                (uvHeight - 1) * uRowStride + rowBytes <= uLimit &&
                (uvHeight - 1) * vRowStride + rowBytes <= vLimit

        if (!fastUv) {
            for (row in 0 until uvHeight) {
                for (col in 0 until uvWidth) {
                    val uvIndex = row * uvRowStride + col * uvPixelStride
                    nv21[outputOffset++] = vBuffer.get(uvIndex)
                    nv21[outputOffset++] = uBuffer.get(uvIndex)
                }
            }
            return nv21
        }

        if (uvScratchU.size < rowBytes) uvScratchU = ByteArray(rowBytes)
        if (uvScratchV.size < rowBytes) uvScratchV = ByteArray(rowBytes)
        val uRow = uvScratchU
        val vRow = uvScratchV

        for (row in 0 until uvHeight) {
            uBuffer.position(row * uRowStride)
            uBuffer.get(uRow, 0, rowBytes)
            vBuffer.position(row * vRowStride)
            vBuffer.get(vRow, 0, rowBytes)
            if (uvPixelStride == 1) {
                // Planar (I420): the two rows are already contiguous.
                for (col in 0 until uvWidth) {
                    nv21[outputOffset++] = vRow[col]
                    nv21[outputOffset++] = uRow[col]
                }
            } else {
                // Semi-planar: step over the interleaved samples.
                var i = 0
                for (col in 0 until uvWidth) {
                    nv21[outputOffset++] = vRow[i]
                    nv21[outputOffset++] = uRow[i]
                    i += uvPixelStride
                }
            }
        }

        return nv21
    }

    /**
     * Same as imageProxyToNv21, but corrects a stretched frame by zooming in on the centre
     * and resampling (nearest neighbour) back to the original size.
     * fix > 1: frame looks too wide  -> crop rows (zoom vertically)
     * fix < 1: frame looks too narrow -> crop columns (zoom horizontally)
     */
    private fun imageProxyToNv21Corrected(image: androidx.camera.core.ImageProxy, fix: Float): ByteArray {
        val width = image.width
        val height = image.height
        val ySize = width * height
        val needed = ySize + width * height / 2
        val nv21 = if (correctedScratch.size >= needed) {
            correctedScratch
        } else {
            ByteArray(needed).also { correctedScratch = it }
        }

        val yBuffer = image.planes[0].buffer
        val uBuffer = image.planes[1].buffer
        val vBuffer = image.planes[2].buffer
        val yRowStride = image.planes[0].rowStride
        val uvRowStride = image.planes[1].rowStride
        val uvPixelStride = image.planes[1].pixelStride

        val rowZoom = maxOf(1f, fix)
        val colZoom = maxOf(1f, 1f / fix)
        val cropH = height / rowZoom
        val cropTop = (height - cropH) / 2f
        val cropW = width / colZoom
        val cropLeft = (width - cropW) / 2f

        // All four of these used to be allocated per frame, on a path that runs
        // at 30 fps. They depend only on the frame size, which the encoder's
        // matches() check already pins.
        if (correctedSrcX.size != width) correctedSrcX = IntArray(width)
        val srcX = correctedSrcX
        for (x in 0 until width) {
            srcX[x] = (cropLeft + (x + 0.5f) * cropW / width).toInt().coerceIn(0, width - 1)
        }
        if (correctedRowBuf.size < width) correctedRowBuf = ByteArray(width)
        val rowBuf = correctedRowBuf
        var out = 0
        for (y in 0 until height) {
            val srcY = (cropTop + (y + 0.5f) * cropH / height).toInt().coerceIn(0, height - 1)
            yBuffer.position(srcY * yRowStride)
            yBuffer.get(rowBuf, 0, width)
            if (colZoom == 1f) {
                System.arraycopy(rowBuf, 0, nv21, out, width)
                out += width
            } else {
                for (x in 0 until width) nv21[out++] = rowBuf[srcX[x]]
            }
        }

        val uvHeight = height / 2
        val uvWidth = width / 2
        if (correctedSrcUx.size != uvWidth) correctedSrcUx = IntArray(uvWidth)
        val srcUx = correctedSrcUx
        for (x in 0 until uvWidth) {
            srcUx[x] = ((cropLeft / 2f) + (x + 0.5f) * (cropW / 2f) / uvWidth)
                .toInt()
                .coerceIn(0, uvWidth - 1)
        }
        for (row in 0 until uvHeight) {
            val srcRow = ((cropTop / 2f) + (row + 0.5f) * (cropH / 2f) / uvHeight).toInt().coerceIn(0, uvHeight - 1)
            val rowBase = srcRow * uvRowStride
            for (col in 0 until uvWidth) {
                val idx = rowBase + srcUx[col] * uvPixelStride
                nv21[out++] = vBuffer.get(idx)
                nv21[out++] = uBuffer.get(idx)
            }
        }
        return nv21
    }

    // --- Focus ---

    fun toggleFocusMode() {
        val newMode = if (_settings.value.focusMode == FocusMode.AUTO) FocusMode.MANUAL else FocusMode.AUTO
        _settings.value = _settings.value.copy(focusMode = newMode)
        if (newMode == FocusMode.MANUAL) {
            applyManualFocus(_settings.value.focusDistance)
        } else {
            cancelFocusAndMetering()
        }
    }

    fun setFocusDistance(distance: Float) {
        _settings.value = _settings.value.copy(focusDistance = distance)
        if (_settings.value.focusMode == FocusMode.MANUAL) {
            applyManualFocus(distance)
        }
    }

    @OptIn(ExperimentalCamera2Interop::class)
    private fun applyManualFocus(dist: Float) {
        Log.d("AWA","$dist")
        val distance = 1f - dist
        if (_streamMode.value == StreamMode.MJPEG) {
            val currentCamera = mjpegCamera ?: return
            val camera2Info = Camera2CameraInfo.from(currentCamera.cameraInfo)
            val minFocusDistance = camera2Info.getCameraCharacteristic(
                CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE
            ) ?: 0f

            if (minFocusDistance == 0f) return

            val focusDiopters = distance * minFocusDistance
            val camera2Control = Camera2CameraControl.from(currentCamera.cameraControl)
            val options = CaptureRequestOptions.Builder()
                .setCaptureRequestOption(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_OFF)
                .setCaptureRequestOption(CaptureRequest.LENS_FOCUS_DISTANCE, focusDiopters)
                .build()

            camera2Control.setCaptureRequestOptions(options)
        } else {
            val currentCamera = rtspCamera ?: return
            val minFocusDistance = currentCamera.cameraCharacteristics.get(
                CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE
            ) ?: 0f

            if (minFocusDistance == 0f) return

            if (currentCamera.isAutoFocusEnabled) {
                currentCamera.disableAutoFocus()
            }
            Log.d("AWA", "AutoFocus state: ${currentCamera.isAutoFocusEnabled}")
            currentCamera.setFocusDistance(distance * minFocusDistance)
        }
    }

    @OptIn(ExperimentalCamera2Interop::class)
    private fun cancelFocusAndMetering() {
        if (_streamMode.value == StreamMode.MJPEG) {
            val currentCamera = mjpegCamera ?: return
            val camera2Control = Camera2CameraControl.from(currentCamera.cameraControl)
            camera2Control.clearCaptureRequestOptions()
            currentCamera.cameraControl.cancelFocusAndMetering()
        } else {
            var focus = rtspCamera?.isAutoFocusEnabled
            Log.d("AWA", "RTSP cancel manual , Autofocus before : $focus")
            rtspCamera?.enableAutoFocus()
            focus = rtspCamera?.isAutoFocusEnabled
            Log.d("AWA", "RTSP cancel manual , Autofocus after: $focus")
        }
    }

    fun tapToFocus(x: Float, y: Float, width: Float, height: Float) {
        val cameraControl = mjpegCamera?.cameraControl ?: return
        _settings.value = _settings.value.copy(focusMode = FocusMode.AUTO)

        val factory = SurfaceOrientedMeteringPointFactory(width, height)
        val point = factory.createPoint(x, y)
        val action = FocusMeteringAction.Builder(point, FocusMeteringAction.FLAG_AF)
            .setAutoCancelDuration(3, TimeUnit.SECONDS)
            .build()

        cameraControl.startFocusAndMetering(action)
    }

    fun tapToFocus(view: View, event: MotionEvent) {
        _settings.value = _settings.value.copy(focusMode = FocusMode.AUTO)
        rtspCamera?.tapToFocus(view, event)
    }

    fun switchCamera() {
        val newFacing = if (_settings.value.lensFacing == CameraSelector.LENS_FACING_BACK)
            CameraSelector.LENS_FACING_FRONT else CameraSelector.LENS_FACING_BACK
        _settings.value = _settings.value.copy(lensFacing = newFacing)
        refreshResolutions()

        when (_streamMode.value) {
            StreamMode.MJPEG -> bindCamera() // already re-derives hasFlashUnit via its callback
            StreamMode.H264_RTSP -> {
                try {
                    rtspCamera?.switchCamera()
                    val flashAvailable = rtspCamera?.cameraCharacteristics
                        ?.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) ?: false
                    _settings.value = _settings.value.copy(hasFlashUnit = flashAvailable)
                    Log.d("AWA", "RTSP switchCamera successful")
                } catch (e: Exception) {
                    Log.e("AWA", "RTSP switchCamera failed", e)
                }
            }
        }
    }

    fun setCameraFacing(back: Boolean) {
        val target = if (back) CameraSelector.LENS_FACING_BACK else CameraSelector.LENS_FACING_FRONT
        if (_settings.value.lensFacing == target) return
        applyCameraFacing(target)
    }

    private fun applyCameraFacing(facing: Int) {
        _settings.value = _settings.value.copy(lensFacing = facing)
        refreshResolutions()
        when (_streamMode.value) {
            StreamMode.MJPEG -> bindCamera()
            StreamMode.H264_RTSP -> {
                try {
                    rtspCamera?.switchCamera()
                } catch (e: Exception) {
                    Log.e("AWA", "RTSP switchCamera failed", e)
                }
            }
        }
    }

    fun toggleFlash() {
        val targetState = !_settings.value.isFlashEnabled
        _settings.value = _settings.value.copy(isFlashEnabled = targetState)
        applyFlash(targetState)
    }

    fun applyFlash(enable: Boolean) {
        when (_streamMode.value) {
            StreamMode.MJPEG -> {
                mjpegCamera?.let { camera ->
                    if (camera.cameraInfo.hasFlashUnit()) {
                        camera.cameraControl.enableTorch(enable)
                    } else {
                        Log.w("AWA", "MJPEG: Device has no flash unit")
                    }
                }
            }

            StreamMode.H264_RTSP -> {
                rtspCamera?.let { camera ->
                    try {
                        if (enable) {
                            camera.enableLantern()
                        } else {
                            camera.disableLantern()
                        }
                        Log.d("AWA", "RTSP Lantern active: ${camera.isLanternEnabled}")
                    } catch (e: Exception) {
                        Log.e("AWA", "Failed to toggle RTSP lantern", e)
                    }
                }
            }
        }
    }

    fun setResolution(res: StreamResolution) {
        // CHANGED: ignore sizes this camera can't deliver in MJPEG mode
        if (res !in resolutionsForCurrentMode()) {
            Log.w("AWA", "Resolution ${res.label} not supported by this camera, ignoring")
            return
        }
        _settings.value = _settings.value.copy(resolution = res)
        // A different resolution has different supported frame rates.
        fpsRangeUnsupported = false
        when (_streamMode.value) {
            StreamMode.MJPEG -> {
                if (cameraProvider != null) bindCamera()
            }
            StreamMode.H264_RTSP -> restartRtspCamera("resolution changed to ${res.label}")
        }
    }

    /** Stretch correction actually in effect (only while 1080p is selected). */
    fun effectiveStretchFix(): Float {
        val s = _settings.value
        return if (s.resolution == StreamResolution.P1080) s.stretchFix else 1f
    }

    fun setStretchFix(value: Float) {
        _settings.value = _settings.value.copy(stretchFix = value.coerceIn(0.67f, 1.5f))
    }

    fun setQuality(quality: Int) {
        _settings.value = _settings.value.copy(jpegQuality = quality)
    }

    /**
     * Caps the capture rate at the source. This is what actually lowers phone
     * CPU/heat and network bandwidth — the desktop client can only drop frames
     * after the phone has already captured, encoded and sent them.
     * 0 restores the camera's own default rate.
     */
    fun setTargetFps(fps: Int) {
        val clamped = if (fps <= 0) 0 else fps.coerceIn(1, 120)
        if (_settings.value.targetFps == clamped) return
        _settings.value = _settings.value.copy(targetFps = clamped)
        // Anything above 30 fps has to be requested when the use cases are bound,
        // so the camera is rebound. Clearing the flag re-tests whether the camera
        // accepts the new range.
        fpsRangeUnsupported = false
        when (_streamMode.value) {
            StreamMode.MJPEG -> if (cameraProvider != null) bindCamera()
            // RootEncoder bakes the rate into prepareVideo, so the stream must restart.
            StreamMode.H264_RTSP -> if (rtspCamera != null) restartRtspCamera("frame rate changed to $clamped")
        }
    }

    fun setZoom(zoom: Float) {
        val (minZoom, maxZoom) = getZoomRange()
        val clamped = zoom.coerceIn(minZoom, maxZoom)
        if (_settings.value.zoom == clamped) return
        _settings.value = _settings.value.copy(zoom = clamped)
        applyZoom(clamped)
    }

    fun pinchZoom(zoomChange: Float) {
        if (zoomChange <= 0f || zoomChange.isNaN()) return
        setZoom(_settings.value.zoom * zoomChange)
    }

    fun getMaxZoom(): Float {
        val live = when (_streamMode.value) {
            StreamMode.MJPEG -> mjpegCamera?.cameraInfo?.zoomState?.value?.maxZoomRatio
            StreamMode.H264_RTSP -> runCatching { rtspCamera?.getZoomRange()?.upper }.getOrNull()
        }
        val resolved = live ?: _settings.value.zoomMax
        return if (resolved > 1f) resolved else _settings.value.zoomMax
    }

    fun getMinZoom(): Float {
        val live = when (_streamMode.value) {
            StreamMode.MJPEG -> mjpegCamera?.cameraInfo?.zoomState?.value?.minZoomRatio
            StreamMode.H264_RTSP -> runCatching { rtspCamera?.getZoomRange()?.lower }.getOrNull()
        }
        val resolved = live ?: _settings.value.zoomMin
        return if (resolved <= 1f) resolved else 1f
    }

    fun getZoomRange(): Pair<Float, Float> {
        val min = getMinZoom()
        val max = getMaxZoom()
        return min to maxOf(max, min)
    }

    private fun applyZoom(zoom: Float) {
        when (_streamMode.value) {
            StreamMode.MJPEG -> runCatching {
                mjpegCamera?.cameraControl?.setZoomRatio(zoom)
            }.onFailure { Log.e("AWA", "MJPEG setZoomRatio failed", it) }
            StreamMode.H264_RTSP -> runCatching {
                rtspCamera?.setZoom(zoom)
            }.onFailure { Log.e("AWA", "RTSP setZoom failed", it) }
        }
    }

    fun setExposure(index: Int) {
        val range = _settings.value.exposureRange
        val clampedIndex = index.coerceIn(range.first, range.last)
        if (_streamMode.value == StreamMode.MJPEG) {
            mjpegCamera?.cameraControl?.setExposureCompensationIndex(clampedIndex)
        } else {
            rtspCamera?.exposure = clampedIndex
        }
        _settings.value = _settings.value.copy(exposureIndex = clampedIndex)
    }

    override fun onCleared() {
        stopRtspWakeListener()
        hideLocalPreview(restoreRtspWakeListener = false)
        unbindCamera()
        stopRtspCamera()
        AwaDiscovery.unregister()
    }
}
