package com.vectorzero.nexus.transfer

import android.content.Context
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView
import com.google.android.material.color.MaterialColors

internal fun Context.dp(v: Int): Int =
    TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v.toFloat(), resources.displayMetrics).toInt()

internal fun Context.color(attr: Int): Int = MaterialColors.getColor(this, attr, 0)

internal fun humanSize(bytes: Long): String {
    if (bytes < 1024) return "$bytes B"
    val units = arrayOf("KB", "MB", "GB", "TB")
    var v = bytes.toDouble() / 1024
    var i = 0
    while (v >= 1024 && i < units.lastIndex) { v /= 1024; i++ }
    return String.format(java.util.Locale.US, if (v < 10) "%.1f %s" else "%.0f %s", v, units[i])
}

internal fun humanTime(seconds: Long): String = when {
    seconds < 60 -> "${seconds}s"
    seconds < 3600 -> "${seconds / 60}m ${seconds % 60}s"
    else -> "${seconds / 3600}h ${(seconds % 3600) / 60}m"
}

/** A tappable row: icon, title and a line of explanation. */
internal fun Context.actionRow(icon: Int, title: String, subtitle: String, onClick: () -> Unit): View {
    val row = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        setPadding(dp(20), dp(14), dp(20), dp(14))
        val tv = TypedValue()
        theme.resolveAttribute(android.R.attr.selectableItemBackground, tv, true)
        setBackgroundResource(tv.resourceId)
        isClickable = true
        isFocusable = true
    }
    val badge = TextView(this).apply {
        setBackgroundResource(com.vectorzero.nexus.R.drawable.bg_avatar)
        setCompoundDrawablesRelativeWithIntrinsicBounds(icon, 0, 0, 0)
        compoundDrawablePadding = 0
        gravity = Gravity.CENTER
        setPadding(dp(10), 0, 0, 0)
        compoundDrawables.forEach { it?.setTint(color(com.google.android.material.R.attr.colorOnPrimaryContainer)) }
    }
    row.addView(badge, LinearLayout.LayoutParams(dp(44), dp(44)))
    val text = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
    text.addView(TextView(this).apply { this.text = title; textSize = 16f; setTextColor(color(com.google.android.material.R.attr.colorOnSurface)) })
    text.addView(TextView(this).apply { this.text = subtitle; textSize = 13f; setTextColor(color(com.google.android.material.R.attr.colorOnSurfaceVariant)) })
    row.addView(text, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { marginStart = dp(16) })
    row.setOnClickListener {
        it.performHapticFeedback(android.view.HapticFeedbackConstants.VIRTUAL_KEY)
        onClick()
    }
    return row
}

/** This phone's pairing identity (created at first pairing). */
internal fun Context.deviceId(): String {
    val prefs = getSharedPreferences("nexus_prefs", Context.MODE_PRIVATE)
    return prefs.getString("device_id", null)
        ?: java.util.UUID.randomUUID().toString().also { prefs.edit().putString("device_id", it).apply() }
}
