package com.stablechannels.app.services

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import com.stablechannels.app.R

class LdkBackgroundService : Service() {

    companion object {
        private const val TAG = "LdkBackgroundService"
        private const val NOTIFICATION_ID = 2002
        private const val CHANNEL_ID = "ldk_background_channel"
        const val EXTRA_REASON = "reason"
        const val REASON_PAYMENT = "payment"
        const val REASON_SPLICE = "splice"
        const val REASON_LSP_SPLICE = "lsp_splice"
        const val REASON_CHANNEL_OPEN = "channel_open"

        fun start(context: Context, reason: String = REASON_PAYMENT) {
            Log.d(TAG, "Starting LdkBackgroundService (reason=$reason)")
            val intent =
                Intent(context, LdkBackgroundService::class.java).putExtra(EXTRA_REASON, reason)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stop(context: Context) {
            Log.d(TAG, "Stopping LdkBackgroundService")
            val intent = Intent(context, LdkBackgroundService::class.java)
            context.stopService(intent)
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val contentText =
            when (intent?.getStringExtra(EXTRA_REASON)) {
                REASON_SPLICE -> "Stable Channels is completing your on-chain move..."
                REASON_LSP_SPLICE -> "Stable Channels is updating your channel..."
                REASON_CHANNEL_OPEN -> "Stable Channels is creating your channel..."
                else -> "Stable Channels is waiting for your payment to complete..."
            }
        val notification =
            NotificationCompat.Builder(this, CHANNEL_ID)
                .setContentTitle("Keeping connection active")
                .setContentText(contentText)
                .setSmallIcon(R.mipmap.ic_launcher)
                .setOngoing(true)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }

        return START_NOT_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel =
                NotificationChannel(
                        CHANNEL_ID,
                        "LDK Background Sync",
                        NotificationManager.IMPORTANCE_HIGH,
                    )
                    .apply {
                        description =
                            "Keeps LDK network connection active to receive background payments"
                    }
            val manager = getSystemService(NotificationManager::class.java)
            manager?.createNotificationChannel(channel)
        }
    }
}
