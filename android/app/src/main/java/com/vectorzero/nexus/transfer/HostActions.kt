package com.vectorzero.nexus.transfer

import android.app.Activity
import android.content.Intent
import android.view.Gravity
import android.widget.LinearLayout
import android.widget.TextView
import com.google.android.material.bottomsheet.BottomSheetDialog
import com.vectorzero.nexus.PairedHost
import com.vectorzero.nexus.R
import com.vectorzero.nexus.StreamActivity

/** The sheet shown when you tap a paired computer: what do you want to do with it? */
object HostActions {

    fun show(activity: Activity, host: PairedHost, onDismiss: () -> Unit = {}) {
        val sheet = BottomSheetDialog(activity)
        val col = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, activity.dp(20), 0, activity.dp(24))
        }
        col.addView(TextView(activity).apply {
            text = host.name
            textSize = 20f
            setPadding(activity.dp(20), 0, activity.dp(20), activity.dp(4))
            setTextColor(activity.color(com.google.android.material.R.attr.colorOnSurface))
        })
        col.addView(TextView(activity).apply {
            text = "What would you like to do?"
            textSize = 14f
            gravity = Gravity.START
            setPadding(activity.dp(20), 0, activity.dp(20), activity.dp(8))
            setTextColor(activity.color(com.google.android.material.R.attr.colorOnSurfaceVariant))
        })
        col.addView(activity.actionRow(R.drawable.ic_folder, "Transfer files",
            "Send phone files to it, or get files from it — you choose the folder") {
            sheet.dismiss()
            activity.startActivity(Intent(activity, TransferActivity::class.java)
                .putExtra(TransferActivity.EXTRA_HOST_ID, host.id))
        })
        col.addView(activity.actionRow(R.drawable.ic_screen, "View and control its screen",
            "See the computer's desktop on this phone") {
            sheet.dismiss()
            activity.startActivity(Intent(activity, StreamActivity::class.java)
                .putExtra(StreamActivity.EXTRA_HOST_ID, host.id))
        })
        sheet.setContentView(col)
        sheet.setOnDismissListener { onDismiss() }
        sheet.show()
    }
}
