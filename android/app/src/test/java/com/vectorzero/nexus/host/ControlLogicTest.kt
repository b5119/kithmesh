package com.vectorzero.nexus.host

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ControlLogicTest {
    private var clock = 0L
    private fun builder() = GestureBuilder { clock }

    private fun GestureBuilder.press(x: Int, y: Int, button: Long = Proto.LEFT) =
        onPointer(Proto.PRESS, button, x, y, 0)
    private fun GestureBuilder.move(x: Int, y: Int) = onPointer(Proto.MOVE, 1, x, y, 0)
    private fun GestureBuilder.release(x: Int, y: Int) = onPointer(Proto.RELEASE, Proto.LEFT, x, y, 0)

    @Test
    fun aQuickPressAndReleaseIsATap() {
        val b = builder(); clock = 0
        assertNull(b.press(100, 200))
        clock = 80
        assertEquals(ControlAction.Tap(100f, 200f), b.release(101, 201))
    }

    @Test
    fun aLongStillPressIsALongPress() {
        val b = builder(); clock = 0
        b.press(50, 60)
        clock = 900
        assertEquals(ControlAction.LongPress(50f, 60f, 900), b.release(50, 60))
    }

    @Test
    fun aDragIsASwipeAlongItsPathWithItsOwnTiming() {
        val b = builder(); clock = 0
        b.press(100, 800)
        clock = 100; b.move(100, 600)
        clock = 200; b.move(100, 300)
        clock = 300
        val s = b.release(100, 300) as ControlAction.Swipe
        assertEquals(listOf(100f to 800f, 100f to 600f, 100f to 300f), s.points)
        assertEquals(300L, s.durationMs)
    }

    @Test
    fun theReleasePointEndsTheSwipeEvenWithoutAMove() {
        val b = builder(); clock = 0
        b.press(0, 0)
        clock = 120
        val s = b.release(0, 400) as ControlAction.Swipe
        assertEquals(0f to 400f, s.points.last())
    }

    @Test
    fun aReleaseWithoutAPressDoesNothing() {
        assertNull(builder().release(5, 5))
    }

    @Test
    fun aRightClickIsBack() {
        assertEquals(ControlAction.Back, builder().press(5, 5, Proto.RIGHT))
    }

    @Test
    fun wheelUpDragsTheFingerDownAndWheelDownUp() {
        val b = builder()
        val up = b.onPointer(Proto.SCROLL, 1, 300, 500, 1) as ControlAction.Swipe
        assertTrue(up.points.first().second < up.points.last().second)
        val down = b.onPointer(Proto.SCROLL, 1, 300, 500, -1) as ControlAction.Swipe
        assertTrue(down.points.first().second > down.points.last().second)
        assertEquals(300f, up.points[0].first)
    }

    @Test
    fun aHugeWheelSpinIsCapped() {
        val s = builder().onPointer(Proto.SCROLL, 1, 0, 800, 100) as ControlAction.Swipe
        assertEquals(GestureBuilder.MAX_SCROLL_PX.toFloat(), s.points.last().second - s.points.first().second, 0.5f)
    }

    @Test
    fun keysTypeWithShiftTracked() {
        val k = KeyTyper()
        assertEquals(ControlAction.Text("a"), k.onKey(30, true))
        assertNull(k.onKey(30, false))
        k.onKey(KeyTyper.KEY_LEFTSHIFT, true)
        assertEquals(ControlAction.Text("A"), k.onKey(30, true))
        assertEquals(ControlAction.Text("!"), k.onKey(2, true))
        k.onKey(KeyTyper.KEY_LEFTSHIFT, false)
        assertEquals(ControlAction.Text("1"), k.onKey(2, true))
        assertEquals(ControlAction.Text(" "), k.onKey(57, true))
    }

    @Test
    fun editingAndNavigationKeys() {
        val k = KeyTyper()
        assertEquals(ControlAction.Backspace, k.onKey(14, true))
        assertEquals(ControlAction.Enter, k.onKey(28, true))
        assertEquals(ControlAction.Back, k.onKey(1, true))
        assertEquals(ControlAction.Home, k.onKey(102, true))
        assertEquals(ControlAction.Recents, k.onKey(107, true))
        assertNull(k.onKey(999, true))
    }

    @Test
    fun theInterpreterRoutesByEventType() {
        val i = InputInterpreter(GestureBuilder { clock }, KeyTyper())
        clock = 0
        assertEquals(ControlAction.Text("q"), i.interpret(longArrayOf(Proto.KEYBOARD, 16, 0, 0, 1, Proto.PRESS, 0)))
        assertNull(i.interpret(longArrayOf(Proto.MOUSE, 0, 10, 20, Proto.LEFT, Proto.PRESS, 0)))
        clock = 50
        assertEquals(ControlAction.Tap(10f, 20f), i.interpret(longArrayOf(Proto.MOUSE, 0, 10, 20, Proto.LEFT, Proto.RELEASE, 0)))
        assertNull(i.interpret(longArrayOf(1, 2)))
    }

    @Test
    fun aSwipeIsKeptOffTheSystemGestureEdges() {
        val (x, y) = SafeArea.clamp(5f, 1919f, 1199f, 1919f)
        assertTrue(x > 5f && y < 1919f * 0.94f)
        assertEquals(600f to 960f, SafeArea.clamp(600f, 960f, 1199f, 1919f))
    }

    @Test
    fun fastTypingBuildsOnWhatWasJustSetNotOnAStaleRead() {
        var t = 0L
        val typing = TypingState { t }
        // The field still reports "" for every key because it has not caught up.
        var text = typing.apply("f", "") { it + "w" }
        t += 30; text = typing.apply("f", "") { it + "i" }
        t += 30; text = typing.apply("f", "") { it + "f" }
        t += 30; text = typing.apply("f", "") { it + "i" }
        assertEquals("wifi", text)
    }

    @Test
    fun aDifferentFieldOrALongPauseReadsTheFieldAgain() {
        var t = 0L
        val typing = TypingState { t }
        typing.apply("a", "") { it + "x" }
        assertEquals("hello!", typing.apply("b", "hello") { it + "!" })
        t += TypingState.TRUST_MS + 1
        assertEquals("edited?", typing.apply("b", "edited") { it + "?" })
    }
}
