package com.soubhagyajit.awa.viewModel

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.util.Log

/**
 * Hardware JPEG encoder on top of MediaCodec, with the caller falling back to
 * [android.graphics.YuvImage] whenever this returns null.
 *
 * YuvImage.compressToJpeg() converts YUV to RGB and then JPEG-encodes the RGB,
 * both in software. Measured on a 720p stream that is ~19 ms per frame, and
 * ~44 ms at 1080p - which by itself caps MJPEG at ~52 fps and ~22 fps no matter
 * how fast the network or the camera are. The dedicated JPEG block on the SoC
 * does the same work in a few milliseconds.
 *
 * Every failure path disables the encoder and reports null rather than throwing:
 * a device without a usable JPEG encoder must simply keep using the software
 * path it had before. The reason is kept in [lastFailure] so the desktop status
 * panel can show it instead of forcing a logcat session.
 */
class HardwareJpegEncoder private constructor(
    private val codec: MediaCodec,
    private val width: Int,
    private val height: Int,
    private val layout: Int,
    private val colorFormat: Int,
    private var quality: Int,
) {
    companion object {
        private const val TAG = "AWA"
        private const val MIME = "image/jpeg"
        private const val INPUT_TIMEOUT_US = 5_000L
        private const val OUTPUT_TIMEOUT_US = 50_000L

        /** Encoder takes I420: a Y plane followed by a full U plane, then V. */
        private const val LAYOUT_I420 = 0

        /** Encoder takes NV12: a Y plane followed by interleaved U then V. */
        private const val LAYOUT_NV12 = 1

        /** Encoder exposes an Image; planes are filled through getInputImage(). */
        private const val LAYOUT_FLEXIBLE = 2

        /**
         * Short reason the hardware path is not in use, or null when it is.
         * Shown in the status panel, so keep it to a few words.
         */
        @Volatile
        var lastFailure: String? = null
            private set

        private fun fail(reason: String): HardwareJpegEncoder? {
            lastFailure = reason
            Log.i(TAG, "Hardware JPEG encoder unavailable: $reason")
            return null
        }

        /**
         * Opens an encoder for [MIME].
         *
         * createEncoderByType() only searches the regular codec list and reports
         * NAME_NOT_FOUND when nothing matches, even on devices that do expose a
         * JPEG encoder under a name. Fall back to scanning every codec and
         * creating one by name before concluding the device has none.
         */
        private fun openJpegEncoder(): MediaCodec? {
            try {
                return MediaCodec.createEncoderByType(MIME)
            } catch (e: Exception) {
                Log.i(TAG, "createEncoderByType($MIME) failed: ${e.message}")
            }
            val candidates = runCatching {
                MediaCodecList(MediaCodecList.ALL_CODECS).codecInfos
                    .filter { it.isEncoder && it.supportedTypes.any { t -> t.equals(MIME, true) } }
                    .map { it.name }
            }.getOrDefault(emptyList())
            for (name in candidates) {
                runCatching { MediaCodec.createByCodecName(name) }.getOrNull()?.let {
                    Log.i(TAG, "Opened JPEG encoder by name: $name")
                    return it
                }
            }
            return null
        }

        /** Compact inventory of what this device can encode, for the status panel. */
        private fun describeEncoders(): String = runCatching {
            val encoders = MediaCodecList(MediaCodecList.ALL_CODECS).codecInfos
                .filter { it.isEncoder }
            val jpeg = encoders.count { info ->
                info.supportedTypes.any { it.contains("jpeg", true) }
            }
            "${encoders.size} encoders, $jpeg jpeg"
        }.getOrDefault("unknown")

        /**
         * Returns null when this device has no JPEG encoder we know how to feed.
         * The caller then keeps using the software encoder.
         *
         * Encoders advertise their input layouts differently - some only accept
         * a flexible Image, others only planar or semi-planar buffers - so every
         * advertised format is tried with a fresh codec until one configures.
         */
        fun create(width: Int, height: Int, quality: Int): HardwareJpegEncoder? {
            if (width <= 0 || height <= 0 || width % 2 != 0 || height % 2 != 0) {
                return fail("odd size ${width}x$height")
            }
            lastFailure = null

            // A codec that fails configure() is left unusable, so every attempt
            // needs its own instance.
            val probe = openJpegEncoder()
            if (probe == null) {
                return fail("no jpeg encoder (${describeEncoders()})")
            }
            val formats: IntArray = try {
                val advertised = probe.codecInfo.getCapabilitiesForType(MIME).colorFormats
                probe.release()
                advertised
            } catch (e: Exception) {
                runCatching { probe.release() }
                return fail("no capabilities: ${e.message ?: e.javaClass.simpleName}")
            }

            val candidates = buildList {
                if (formats.contains(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Planar)) {
                    add(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Planar to LAYOUT_I420)
                }
                if (formats.contains(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar)) {
                    add(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar to LAYOUT_NV12)
                }
                // Vendor NV12 variant: same interleaved UV order as SemiPlanar.
                if (formats.contains(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420PackedSemiPlanar)) {
                    add(
                        MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420PackedSemiPlanar
                                to LAYOUT_NV12
                    )
                }
                if (formats.contains(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible)) {
                    add(MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible to LAYOUT_FLEXIBLE)
                }
            }
            if (candidates.isEmpty()) {
                return fail("no yuv format [${formats.joinToString(",")}]")
            }

            var lastError: String? = null
            for ((format, layout) in candidates) {
                var codec: MediaCodec? = null
                try {
                    codec = MediaCodec.createEncoderByType(MIME)
                    val mediaFormat = MediaFormat.createVideoFormat(MIME, width, height).apply {
                        setInteger(MediaFormat.KEY_COLOR_FORMAT, format)
                        setInteger(MediaFormat.KEY_QUALITY, quality.coerceIn(10, 100))
                        // Some vendor encoders refuse to configure without these
                        // even though JPEG has no real notion of a bitrate.
                        setInteger(MediaFormat.KEY_BIT_RATE, width * height * 4)
                        setInteger(MediaFormat.KEY_FRAME_RATE, 30)
                    }
                    codec.configure(mediaFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                    codec.start()
                    Log.i(TAG, "Hardware JPEG encoder active (${width}x$height, layout=$layout)")
                    return HardwareJpegEncoder(codec, width, height, layout, format, quality)
                } catch (e: Exception) {
                    lastError = "0x${Integer.toHexString(format)}: " +
                            (e.message ?: e.javaClass.simpleName)
                    runCatching { codec?.stop() }
                    runCatching { codec?.release() }
                }
            }
            return fail("configure failed, $lastError")
        }
    }

    @Volatile
    private var broken = false

    private var framePts = 0L
    private val info = MediaCodec.BufferInfo()
    private var packed = ByteArray(0)

    /** True when this instance was built for the given frame size. */
    fun matches(frameWidth: Int, frameHeight: Int): Boolean =
        frameWidth == width && frameHeight == height

    /**
     * Encodes one NV21 frame. Returns null when the frame could not be produced,
     * in which case the caller must fall back to the software encoder.
     */
    @Synchronized
    fun encode(nv21: ByteArray, quality: Int): ByteArray? {
        if (broken) return null
        if (quality != this.quality && !reconfigure(quality)) return null

        return try {
            encodeLocked(nv21)
        } catch (e: Exception) {
            Log.w(TAG, "Hardware JPEG encode failed; disabling it", e)
            lastFailure = "encode: ${e.message ?: e.javaClass.simpleName}"
            disable()
            null
        }
    }

    @Synchronized
    fun release() {
        if (broken) return
        runCatching { codec.stop() }
        runCatching { codec.release() }
        broken = true
    }

    private fun disable() {
        runCatching { codec.stop() }
        runCatching { codec.release() }
        broken = true
    }

    private fun reconfigure(quality: Int): Boolean = try {
        codec.stop()
        val mediaFormat = MediaFormat.createVideoFormat(MIME, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, colorFormat)
            setInteger(MediaFormat.KEY_QUALITY, quality.coerceIn(10, 100))
            setInteger(MediaFormat.KEY_BIT_RATE, width * height * 4)
            setInteger(MediaFormat.KEY_FRAME_RATE, 30)
        }
        codec.configure(mediaFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        codec.start()
        this.quality = quality
        true
    } catch (e: Exception) {
        Log.w(TAG, "Hardware JPEG reconfigure failed; disabling it", e)
        lastFailure = "reconfigure: ${e.message ?: e.javaClass.simpleName}"
        disable()
        false
    }

    private fun encodeLocked(nv21: ByteArray): ByteArray? {
        val expected = width * height * 3 / 2
        if (nv21.size < expected) {
            lastFailure = "size mismatch ${nv21.size}<$expected"
            return null
        }

        val inIndex = codec.dequeueInputBuffer(INPUT_TIMEOUT_US)
        if (inIndex < 0) {
            lastFailure = "input timeout"
            return null
        }

        if (layout == LAYOUT_FLEXIBLE) {
            val image = codec.getInputImage(inIndex)
            if (image == null) {
                lastFailure = "no input image"
                return null
            }
            fillImage(image, nv21)
        } else {
            val input = codec.getInputBuffer(inIndex)
            if (input == null) {
                lastFailure = "no input buffer"
                return null
            }
            if (packed.size < expected) packed = ByteArray(expected)
            pack(nv21, packed)
            input.clear()
            input.put(packed, 0, expected)
        }
        codec.queueInputBuffer(inIndex, 0, expected, framePts++, 0)

        while (true) {
            val outIndex = codec.dequeueOutputBuffer(info, OUTPUT_TIMEOUT_US)
            when {
                outIndex >= 0 -> {
                    val out = codec.getOutputBuffer(outIndex)
                    if (out == null || info.size <= 0) {
                        codec.releaseOutputBuffer(outIndex, false)
                        lastFailure = "empty output"
                        return null
                    }
                    val jpeg = ByteArray(info.size)
                    out.position(info.offset)
                    out.get(jpeg, 0, info.size)
                    codec.releaseOutputBuffer(outIndex, false)
                    return jpeg
                }

                outIndex == MediaCodec.INFO_TRY_AGAIN_LATER -> {
                    lastFailure = "output timeout"
                    return null
                }

                // INFO_OUTPUT_FORMAT_CHANGED / INFO_OUTPUT_BUFFERS_CHANGED: retry.
                else -> Unit
            }
        }
    }

    /** NV21 (V first, interleaved) to whatever planar layout the encoder wants. */
    private fun pack(nv21: ByteArray, dst: ByteArray) {
        val ySize = width * height
        val uvSize = ySize / 4
        System.arraycopy(nv21, 0, dst, 0, ySize)
        if (layout == LAYOUT_I420) {
            var u = ySize
            var v = ySize + uvSize
            for (i in 0 until uvSize) {
                dst[u++] = nv21[ySize + i * 2 + 1]
                dst[v++] = nv21[ySize + i * 2]
            }
        } else {
            var o = ySize
            for (i in 0 until uvSize) {
                dst[o++] = nv21[ySize + i * 2 + 1]
                dst[o++] = nv21[ySize + i * 2]
            }
        }
    }

    private fun fillImage(image: android.media.Image, nv21: ByteArray) {
        val ySize = width * height
        val yPlane = image.planes[0]
        for (row in 0 until height) {
            yPlane.buffer.position(row * yPlane.rowStride)
            yPlane.buffer.put(nv21, row * width, width)
        }
        val uPlane = image.planes[1]
        val vPlane = image.planes[2]
        val uvWidth = width / 2
        for (row in 0 until height / 2) {
            val srcBase = ySize + row * width
            val uBase = row * uPlane.rowStride
            val vBase = row * vPlane.rowStride
            for (col in 0 until uvWidth) {
                uPlane.buffer.put(uBase + col * uPlane.pixelStride, nv21[srcBase + col * 2 + 1])
                vPlane.buffer.put(vBase + col * vPlane.pixelStride, nv21[srcBase + col * 2])
            }
        }
    }
}
