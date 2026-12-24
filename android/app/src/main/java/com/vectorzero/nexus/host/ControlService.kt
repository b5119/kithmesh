package com.vectorzero.nexus.host

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.graphics.Path
import android.os.Build
import android.os.Bundle
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo

/**
 * Carries out a viewer's input on this device (ADR 0020). It only ever receives actions from
 * [ScreenShareService], which only forwards them while a share is running and the owner has
 * allowed control. The person enables the service in system settings; nothing here can do that.
 */
class ControlService : AccessibilityService() {

    private val typing = TypingState()

    override fun onServiceConnected() {
        instance = this
    }

    override fun onUnbind(intent: android.content.Intent?): Boolean {
        if (instance === this) instance = null
        return super.onUnbind(intent)
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit

    override fun onInterrupt() = Unit

    /** Performs [action]; frame pixels are scaled by [scaleX] and [scaleY] to real screen pixels. */
    fun perform(action: ControlAction, scaleX: Float, scaleY: Float) {
        val maxX = resources.displayMetrics.widthPixels - 1f
        val maxY = resources.displayMetrics.heightPixels - 1f
        fun px(p: Pair<Float, Float>) = (p.first * scaleX).coerceIn(0f, maxX) to (p.second * scaleY).coerceIn(0f, maxY)
        fun inside(p: Pair<Float, Float>) = px(p).let { (x, y) -> SafeArea.clamp(x, y, maxX, maxY) }
        when (action) {
            is ControlAction.Tap -> gesture(listOf(px(action.x to action.y)), TAP_MS)
            is ControlAction.LongPress -> gesture(listOf(px(action.x to action.y)), action.durationMs)
            is ControlAction.Swipe -> gesture(action.points.map(::inside), action.durationMs)
            is ControlAction.Text -> editText { it + action.chars }
            ControlAction.Backspace -> editText { it.dropLast(1) }
            ControlAction.Enter -> enter()
            ControlAction.Back -> performGlobalAction(GLOBAL_ACTION_BACK)
            ControlAction.Home -> performGlobalAction(GLOBAL_ACTION_HOME)
            ControlAction.Recents -> performGlobalAction(GLOBAL_ACTION_RECENTS)
        }
    }

    private fun gesture(points: List<Pair<Float, Float>>, durationMs: Long) {
        val path = Path().apply {
            moveTo(points.first().first, points.first().second)
            // A single point is a tap or a hold; a zero-length line keeps the path valid.
            if (points.size == 1) lineTo(points.first().first, points.first().second)
            points.drop(1).forEach { lineTo(it.first, it.second) }
        }
        val stroke = GestureDescription.StrokeDescription(path, 0, durationMs.coerceAtLeast(1))
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    /** Replaces the text of the focused field with `change(current)`. Does nothing if none has focus. */
    private fun editText(change: (String) -> String) {
        val node = rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return
        // A field showing only its hint reports the hint as text; that is not what is typed.
        val current = if (node.isShowingHintText) "" else node.text?.toString().orEmpty()
        val key = "${node.windowId}/${node.viewIdResourceName}/${node.className}"
        val next = typing.apply(key, current, change)
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, next)
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
    }

    private fun enter() {
        val node = rootInActiveWindow?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
        } else {
            editText { it + "\n" }
        }
    }

    companion object {
        private const val TAP_MS = 50L

        /** The connected service, or null when the person has not enabled it. */
        @Volatile var instance: ControlService? = null
    }
}
