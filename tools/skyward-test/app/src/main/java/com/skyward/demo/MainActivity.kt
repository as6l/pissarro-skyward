package com.skyward.demo

import android.app.Activity
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.os.BatteryManager
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.util.DisplayMetrics
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.os.VibrationEffect
import android.os.Vibrator
import java.io.File
import java.io.FileOutputStream
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Hosts the real Skyward UI, compiled to a native library, on an ordinary
 * Android device. Everything shown is synthetic: no partition is mounted,
 * no file is flashed, no network service is started. It exists to exercise
 * the interface and its touch handling exactly as the recovery draws them.
 */
class MainActivity : Activity() {

    private lateinit var view: SkyView
    private var vibrator: Vibrator? = null
    private var batteryRegistered = false

    /** Read the handset's real charge and hand it to the native UI. */
    private val batteryReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
            val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100)
            val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN)
            val temp = intent.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, 0)
            val voltage = intent.getIntExtra(BatteryManager.EXTRA_VOLTAGE, 0)
            val plugged = intent.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0)
            val pct = if (level >= 0 && scale > 0) level * 100 / scale else -1
            Native.nativeSetBattery(pct, status, temp, voltage, if (plugged != 0) 1 else 0)
            if (::view.isInitialized) view.invalidateFrame()
        }
    }

    /** A short motor tap at the strength the Skyward settings hold. */
    private fun tap(strength: Float) {
        val v = vibrator ?: return
        if (strength <= 0f) return
        val amplitude = (strength * 255f).toInt().coerceIn(1, 255)
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                v.vibrate(VibrationEffect.createOneShot(18L, amplitude))
            } else {
                @Suppress("DEPRECATION")
                v.vibrate(18L)
            }
        } catch (t: Throwable) {
            Log.w(TAG, "vibrate failed", t)
        }
    }

    /** The power key's two quick ticks, as strong as the system plays them. */
    private fun doubleTick() {
        val v = vibrator ?: return
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                v.vibrate(VibrationEffect.createWaveform(longArrayOf(0, 22, 45, 22), -1))
            } else {
                @Suppress("DEPRECATION")
                v.vibrate(longArrayOf(0, 22, 45, 22), -1)
            }
        } catch (t: Throwable) {
            Log.w(TAG, "vibrate ticks failed", t)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        window.setFlags(
            WindowManager.LayoutParams.FLAG_FULLSCREEN,
            WindowManager.LayoutParams.FLAG_FULLSCREEN,
        )
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        actionBar?.hide()

        val files = copyFonts()
        try {
            System.loadLibrary("skyward_android")
        } catch (t: Throwable) {
            Log.e(TAG, "cannot load native Skyward library", t)
            finish()
            return
        }

        vibrator = getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
        registerReceiver(batteryReceiver, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        batteryRegistered = true

        // Lay the UI out at the device's real pixel resolution so it is
        // pixel-for-pixel sharp and touches map 1:1 with no scaling.
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        windowManager.defaultDisplay.getRealMetrics(metrics)
        val w = metrics.widthPixels
        val h = metrics.heightPixels
        val dpi = metrics.densityDpi
        val font = File(files, "MiSansVF.ttf").absolutePath
        val mono = File(files, "KirkMono-Regular.ttf").absolutePath
        Native.nativeInit(w, h, dpi.toFloat(), font, mono)

        val packed = Native.nativeSize()
        val logicalW = (packed ushr 16) and 0xffff
        val logicalH = packed and 0xffff
        Log.i(TAG, "Skyward UI at ${logicalW}x${logicalH} dpi=$dpi")

        view = SkyView(this, logicalW, logicalH)
        setContentView(view)

        @Suppress("DEPRECATION")
        view.systemUiVisibility = (
            View.SYSTEM_UI_FLAG_FULLSCREEN
                or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                or View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                or View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                or View.SYSTEM_UI_FLAG_LAYOUT_STABLE
            )
    }

    private fun copyFonts(): File {
        val dir = File(filesDir, "fonts")
        dir.mkdirs()
        for (name in arrayOf("MiSansVF.ttf", "KirkMono-Regular.ttf")) {
            val out = File(dir, name)
            if (!out.exists()) {
                assets.open("fonts/$name").use { input ->
                    FileOutputStream(out).use { output -> input.copyTo(output) }
                }
            }
        }
        return dir
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        val mapped = when (keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> 1
            KeyEvent.KEYCODE_VOLUME_DOWN -> 2
            KeyEvent.KEYCODE_BACK -> 3
            KeyEvent.KEYCODE_POWER -> 0
            else -> -1
        }
        if (mapped >= 0) {
            Native.nativeKey(mapped, 1, SystemClock.uptimeMillis())
            return true
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        val mapped = when (keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> 1
            KeyEvent.KEYCODE_VOLUME_DOWN -> 2
            KeyEvent.KEYCODE_BACK -> 3
            KeyEvent.KEYCODE_POWER -> 0
            else -> -1
        }
        if (mapped >= 0) {
            Native.nativeKey(mapped, 0, SystemClock.uptimeMillis())
            return true
        }
        return super.onKeyUp(keyCode, event)
    }

    override fun onDestroy() {
        if (batteryRegistered) {
            unregisterReceiver(batteryReceiver)
            batteryRegistered = false
        }
        super.onDestroy()
    }

    companion object {
        const val TAG = "SkywardDemo"
    }

    /** Full-screen canvas driving the native UI. */
    inner class SkyView(
        context: Activity,
        private val w: Int,
        private val h: Int,
    ) : SurfaceView(context), SurfaceHolder.Callback, Runnable {

        private val holderRef: SurfaceHolder = holder
        private var running = false
        private val pixels = IntArray(w * h)
        private val bitmap: Bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
        // No FILTER_BITMAP_FLAG: at native resolution the bitmap is drawn 1:1.
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        private val clockFormat = SimpleDateFormat("HH:mm", Locale.getDefault())
        private var lastClock = 0L
        @Volatile private var needDraw = true

        init {
            holderRef.addCallback(this)
            isFocusable = true
            requestFocus()
        }

        override fun surfaceCreated(holder: SurfaceHolder) {
            running = true
            needDraw = true
            Thread(this, "skyward-render").start()
        }

        override fun surfaceChanged(holder: SurfaceHolder, format: Int, w: Int, h: Int) {
            needDraw = true
        }

        override fun surfaceDestroyed(holder: SurfaceHolder) {
            running = false
        }

        /** Ask for a redraw after input from the UI thread. */
        fun invalidateFrame() {
            needDraw = true
        }

        override fun run() {
            val targetFrameNs = 1_000_000_000L / 60
            var next = System.nanoTime()
            while (running) {
                val now = SystemClock.uptimeMillis()

                if (now - lastClock >= 15_000L) {
                    Native.nativeSetClock(clockFormat.format(Date()))
                    lastClock = now
                    needDraw = true
                }

                // Advance animations. The native side reports in one mask
                // whether the picture changed and whether the motor was
                // asked to tap (bit 1) or give the power-key ticks (bit 2).
                val flags = Native.nativeTick(now)
                if (flags and 2 != 0) tap(Native.nativeHapticStrength())
                if (flags and 4 != 0) doubleTick()
                val dirty = flags and 1 != 0
                if (dirty || needDraw) {
                    val count = Native.nativeRender(pixels)
                    if (count == w * h) {
                        bitmap.setPixels(pixels, 0, w, 0, 0, w, h)
                        var canvas: Canvas? = null
                        try {
                            canvas = holderRef.lockCanvas()
                            if (canvas != null) {
                                canvas.drawColor(Color.BLACK)
                                // 1:1 at native resolution. Centre just in case
                                // the surface and the panel differ by a pixel.
                                val dx = (canvas.width - w) / 2f
                                val dy = (canvas.height - h) / 2f
                                canvas.drawBitmap(bitmap, dx, dy, paint)
                            }
                        } finally {
                            if (canvas != null) holderRef.unlockCanvasAndPost(canvas)
                        }
                    }
                    needDraw = false
                }

                // Cap at ~60 fps without busy-spinning.
                next += targetFrameNs
                val sleep = (next - System.nanoTime()) / 1_000_000L
                if (sleep > 0) {
                    try { Thread.sleep(sleep) } catch (_: InterruptedException) {}
                } else {
                    next = System.nanoTime()
                }
            }
        }

        override fun onTouchEvent(event: MotionEvent): Boolean {
            // The bitmap is drawn 1:1, so screen coords map straight through.
            val now = SystemClock.uptimeMillis()
            val action = when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> 0
                MotionEvent.ACTION_MOVE -> 1
                MotionEvent.ACTION_UP -> 2
                MotionEvent.ACTION_CANCEL -> 3
                MotionEvent.ACTION_POINTER_DOWN -> 0
                MotionEvent.ACTION_POINTER_UP -> 2
                else -> -1
            }
            if (action < 0) return true

            if (event.actionMasked == MotionEvent.ACTION_MOVE) {
                for (i in 0 until event.pointerCount) {
                    Native.nativeTouch(1, event.getPointerId(i), event.getX(i), event.getY(i), now)
                }
            } else {
                val p = event.actionIndex
                Native.nativeTouch(action, event.getPointerId(p), event.getX(p), event.getY(p), now)
            }
            invalidateFrame()
            return true
        }
    }
}
