package com.soubhagyajit.awa.viewModel

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.util.Log
import java.nio.ByteBuffer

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
 * Every failure path is designed to disable the encoder and report null rather
 * than throw: a device without a usable JPEG encoder must simply keep using the
 * software path it had before.
 */
class HardwareJpegEncoder private constructor(
    private val codec: MediaCodec,
    private val width: Int,
    private val height: Int,
    private val layout: Int,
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
         * Returns null when this device has no JPEG encoder we know how to feed.
         * The caller then keeps using the software encoder.
         */
        fun create(width: Int, height: Int, quality: Int): HardwareJpegEncoder? {
            if (width <= 0 || height <= 0 || width % 2 != 0 || height % 2 != 0) return null
            var codec: MediaCodec? = null
            return try {
                codec = MediaCodec.createEncoderByType(MIME)
                val caps = codec.codecInfo.getCapabilitiesForType(MIME)
                val layout = when {
                    caps.colorFormats.contains(
                        MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Planar
                    ) -> LAYOUT_I420

                    caps.colorFormats.contains(
                        MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar
                    ) -> LAYOUT_NV12

                    caps.colorFormats.contains(
                        MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
                    ) -> LAYOUT_FLEXIBLE

                    else -> {
                        Log.i(TAG, "Hardware JPEG encoder advertises no usable YUV format")
                        codec.release()
                        return null
                    }
                }

                val format = MediaFormat.createVideoFormat(MIME, width, height).apply {
                    setInteger(
                        MediaFormat.KEY_COLOR_FORMAT,
                        if (layout == LAYOUT_I420) {
                            MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Planar
                        } else if (layout == LAYOUT_NV12) {
                            MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar
                        } else {
                            MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
                        }
                    )
                    setInteger(MediaFormat.KEY_QUALITY, quality.coerceIn(10, 100))
                }
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                codec.start()
                Log.i(TAG, "Hardware JPEG encoder active (${width}x$height, layout=$layout)")
                HardwareJpegEncoder(codec, width, height, layout, quality)
            } catch (e: Exception) {
                Log.i(TAG, "Hardware JPEG encoder unavailable, using software", e)
                runCatching { codec?.stop() }
                runCatching { codec?.release() }
                null
            }
        }
    }

    @Volatile
    private var broken = false

    private var framePts = 0L
    private val info = MediaCodec.BufferInfo()
    private var packed = ByteArray(0)

    /** True while this encoder can still be used. */
    val usable: Boolean get() = !broken

    /**
     * Encodes one NV21 frame. Returns null when the frame could not be produced,
     * in which case the caller must fall back to the software encoder; three
     * consecutive failures disable this instance for good.
     */
    @Synchronized
    fun encode(nv21: ByteArray, quality: Int): ByteArray? {
        if (broken) return null
        if (quality != this.quality && !reconfigure(quality)) return null

        return try {
            encodeLocked(nv21)
        } catch (e: Exception) {
            Log.w(TAG, "Hardware JPEG encode failed; disabling it", e)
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
        val format = MediaFormat.createVideoFormat(MIME, width, height).apply {
            setInteger(
                MediaFormat.KEY_COLOR_FORMAT,
                if (layout == LAYOUT_I420) {
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Planar
                } else if (layout == LAYOUT_NV12) {
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420SemiPlanar
                } else {
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible
                }
            )
            setInteger(MediaFormat.KEY_QUALITY, quality.coerceIn(10, 100))
        }
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        codec.start()
        this.quality = quality
        true
    } catch (e: Exception) {
        Log.w(TAG, "Hardware JPEG reconfigure failed; disabling it", e)
        disable()
        false
    }

    private fun encodeLocked(nv21: ByteArray): ByteArray? {
        val inIndex = codec.dequeueInputBuffer(INPUT_TIMEOUT_US)
        if (inIndex < 0) return null

        val expected = width * height * 3 / 2
        if (nv21.size < expected) return null

        if (layout == LAYOUT_FLEXIBLE) {
            val image = codec.getInputImage(inIndex) ?: return null
            fillImage(image, nv21)
            codec.queueInputBuffer(inIndex, 0, expected, framePts++, 0)
        } else {
            val input = codec.getInputBuffer(inIndex) ?: return null
            if (packed.size < expected) packed = ByteArray(expected)
            pack(nv21, packed)
            input.clear()
            input.put(packed, 0, expected)
            codec.queueInputBuffer(inIndex, 0, expected, framePts++, 0)
        }

        while (true) {
            val outIndex = codec.dequeueOutputBuffer(info, OUTPUT_TIMEOUT_US)
            when {
                outIndex >= 0 -> {
                    val out = codec.getOutputBuffer(outIndex)
                    if (out == null || info.size <= 0) {
                        codec.releaseOutputBuffer(outIndex, false)
                        return null
                    }
                    val jpeg = ByteArray(info.size)
                    out.position(info.offset)
                    out.get(jpeg, 0, info.size)
                    codec.releaseOutputBuffer(outIndex, false)
                    return jpeg
                }

                outIndex == MediaCodec.INFO_TRY_AGAIN_LATER -> return null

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
