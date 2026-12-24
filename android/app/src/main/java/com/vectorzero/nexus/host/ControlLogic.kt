package com.vectorzero.nexus.host

import kotlin.math.abs
import kotlin.math.hypot

/** What the accessibility service should do for a viewer's input (ADR 0020). Coordinates are encoded-frame pixels. */
sealed class ControlAction {
    data class Tap(val x: Float, val y: Float) : ControlAction()
    data class LongPress(val x: Float, val y: Float, val durationMs: Long) : ControlAction()
    data class Swipe(val points: List<Pair<Float, Float>>, val durationMs: Long) : ControlAction()
    data class Text(val chars: String) : ControlAction()
    object Backspace : ControlAction()
    object Enter : ControlAction()
    object Back : ControlAction()
    object Home : ControlAction()
    object Recents : ControlAction()
}

/** The protocol's numbers (`stream_service.proto`). */
object Proto {
    const val KEYBOARD = 1L
    const val MOUSE = 2L
    const val TOUCH = 3L
    const val LEFT = 2L
    const val RIGHT = 3L
    const val PRESS = 1L
    const val RELEASE = 2L
    const val MOVE = 3L
    const val SCROLL = 4L
}

/**
 * Turns a viewer's pointer events into gestures. `dispatchGesture` takes a finished path, so a
 * press, its moves and its release are collected and replayed together on release.
 */
class GestureBuilder(private val nowMs: () -> Long = System::currentTimeMillis) {
    private var pressed = false
    private var startAt = 0L
    private val path = ArrayList<Pair<Float, Float>>()
    private var lastX = 0f
    private var lastY = 0f

    fun onPointer(action: Long, button: Long, x: Int, y: Int, scrollDelta: Int): ControlAction? {
        lastX = x.toFloat()
        lastY = y.toFloat()
        return when (action) {
            Proto.PRESS -> {
                if (button == Proto.RIGHT) return ControlAction.Back
                if (button != Proto.LEFT) return null
                pressed = true
                startAt = nowMs()
                path.clear()
                path += lastX to lastY
                null
            }
            Proto.MOVE -> {
                if (pressed) {
                    val last = path.last()
                    if (hypot(lastX - last.first, lastY - last.second) >= MIN_STEP) path += lastX to lastY
                }
                null
            }
            Proto.RELEASE -> {
                if (!pressed || button != Proto.LEFT) return null
                pressed = false
                finish(nowMs() - startAt)
            }
            Proto.SCROLL -> scroll(scrollDelta)
            else -> null
        }
    }

    private fun finish(heldMs: Long): ControlAction {
        // The release point counts as movement even if no move event reported it.
        val end = lastX to lastY
        if (path.last() != end) path += end
        val first = path.first()
        val moved = path.maxOf { hypot(it.first - first.first, it.second - first.second) }
        return when {
            moved < TAP_SLOP && heldMs < LONG_PRESS_MS -> ControlAction.Tap(first.first, first.second)
            moved < TAP_SLOP -> ControlAction.LongPress(first.first, first.second, heldMs.coerceAtMost(MAX_GESTURE_MS))
            else -> {
                ControlAction.Swipe(path.toList(), heldMs.coerceIn(MIN_SWIPE_MS, MAX_GESTURE_MS))
            }
        }
    }

    /** One wheel notch is a finger drag; wheel up (positive) drags down so the content moves up. */
    private fun scroll(notches: Int): ControlAction? {
        if (notches == 0) return null
        val span = (abs(notches) * SCROLL_PX).coerceAtMost(MAX_SCROLL_PX)
        val half = span / 2f
        val dir = if (notches > 0) 1f else -1f
        return ControlAction.Swipe(
            listOf(lastX to (lastY - dir * half), lastX to (lastY + dir * half)),
            SCROLL_MS,
        )
    }

    companion object {
        const val TAP_SLOP = 12f
        const val MIN_STEP = 4f
        const val LONG_PRESS_MS = 500L
        const val MIN_SWIPE_MS = 50L
        const val MAX_GESTURE_MS = 4000L
        const val SCROLL_PX = 220
        const val MAX_SCROLL_PX = 800
        const val SCROLL_MS = 220L
    }
}

/**
 * Turns Linux keycodes into edits, tracking Shift. US layout; keys with no meaning on a phone give
 * `null`.
 */
class KeyTyper {
    private var shift = false

    fun onKey(code: Int, press: Boolean): ControlAction? {
        if (code == KEY_LEFTSHIFT || code == KEY_RIGHTSHIFT) {
            shift = press
            return null
        }
        if (!press) return null
        return when (code) {
            KEY_ESC -> ControlAction.Back
            KEY_HOME -> ControlAction.Home
            KEY_END -> ControlAction.Recents
            KEY_BACKSPACE -> ControlAction.Backspace
            KEY_ENTER -> ControlAction.Enter
            else -> CHARS[code]?.let { (plain, shifted) -> ControlAction.Text((if (shift) shifted else plain).toString()) }
        }
    }

    companion object {
        const val KEY_ESC = 1
        const val KEY_BACKSPACE = 14
        const val KEY_ENTER = 28
        const val KEY_LEFTSHIFT = 42
        const val KEY_RIGHTSHIFT = 54
        const val KEY_HOME = 102
        const val KEY_END = 107

        private val CHARS: Map<Int, Pair<Char, Char>> = buildMap {
            "1234567890".zip("!@#$%^&*()").forEachIndexed { i, (a, b) -> put(2 + i, a to b) }
            put(12, '-' to '_'); put(13, '=' to '+')
            listOf("qwertyuiop" to 16, "asdfghjkl" to 30, "zxcvbnm" to 44).forEach { (row, first) ->
                row.forEachIndexed { i, c -> put(first + i, c to c.uppercaseChar()) }
            }
            put(26, '[' to '{'); put(27, ']' to '}'); put(39, ';' to ':'); put(40, '\'' to '"')
            put(41, '`' to '~'); put(43, '\\' to '|'); put(51, ',' to '<'); put(52, '.' to '>')
            put(53, '/' to '?'); put(57, ' ' to ' ')
        }
    }
}

/** Decodes the `LongArray` from `NativeHost.nextInput` and picks the builder for it. */
class InputInterpreter(
    private val gestures: GestureBuilder = GestureBuilder(),
    private val keys: KeyTyper = KeyTyper(),
) {
    /** `ev` is `[type, keyCode, x, y, button, action, scrollDelta]`. */
    fun interpret(ev: LongArray): ControlAction? {
        if (ev.size < 7) return null
        return when (ev[0]) {
            Proto.KEYBOARD -> keys.onKey(ev[1].toInt(), ev[5] == Proto.PRESS)
            Proto.MOUSE, Proto.TOUCH -> gestures.onPointer(ev[5], ev[4], ev[2].toInt(), ev[3].toInt(), ev[6].toInt())
            else -> null
        }
    }
}

/**
 * A swipe that starts or runs into the screen edge is read by Android as a system gesture (back,
 * home, notifications), so swipes are kept inside a margin. Taps may go anywhere.
 */
object SafeArea {
    const val EDGE_X = 0.04f
    const val EDGE_Y = 0.07f

    fun clamp(x: Float, y: Float, maxX: Float, maxY: Float): Pair<Float, Float> =
        x.coerceIn(maxX * EDGE_X, maxX * (1 - EDGE_X)) to y.coerceIn(maxY * EDGE_Y, maxY * (1 - EDGE_Y))
}

/**
 * Fast typing outruns the field: `ACTION_SET_TEXT` returns before the text is readable back, so a
 * second key read the old text and overwrote the first. For a moment after setting a field's
 * text, the next edit builds on what was set, not on what is read.
 */
class TypingState(private val nowMs: () -> Long = System::currentTimeMillis) {
    private var fieldKey: String? = null
    private var text = ""
    private var at = 0L

    /** The new text for the field [key] given what it reports as [current]. Remember it with the result. */
    fun apply(key: String, current: String, change: (String) -> String): String {
        val base = if (key == fieldKey && nowMs() - at < TRUST_MS) text else current
        val next = change(base)
        fieldKey = key
        text = next
        at = nowMs()
        return next
    }

    companion object {
        const val TRUST_MS = 1500L
    }
}
