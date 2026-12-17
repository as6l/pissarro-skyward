package com.skyward.demo

/** Thin wrapper over the JNI entry points exported by libskyward_android.so. */
internal object Native {
    external fun nativeInit(w: Int, h: Int, dpi: Float, fontPath: String, monoPath: String)
    external fun nativeSetClock(clock: String)
    external fun nativeSetDark(dark: Int)
    external fun nativeTouch(action: Int, finger: Int, x: Float, y: Float, now: Long)
    external fun nativeKey(key: Int, down: Int, now: Long)

    /** Bit 0: frame changed; bit 1: short motor tap; bit 2: power-key ticks. */
    external fun nativeTick(now: Long): Int
    external fun nativeHapticStrength(): Float
    external fun nativeSetBattery(level: Int, status: Int, temp: Int, voltage: Int, plugged: Int)

    external fun nativeRender(out: IntArray): Int
    external fun nativeSize(): Int
}
