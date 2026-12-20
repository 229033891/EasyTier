package com.kkrainbow.easytier

import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.util.Log
import androidx.activity.OnBackPressedCallback

class MainActivity : TauriActivity() {
    companion object {
        private const val TAG = "MainActivity"

        /**
         * Install application Context into Rust `ndk-context` so hickory
         * system DNS does not abort (hickory-resolver 0.26 / panic=abort).
         * Must run after the native library is loaded (`super.onCreate`).
         */
        @JvmStatic
        private external fun initNdkContext(context: Context)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        try {
            initNdkContext(applicationContext)
        } catch (t: Throwable) {
            // Keep going on built-in DNS fallback; Rust side warns once.
            Log.e(TAG, "initNdkContext failed; DNS will use built-in fallback", t)
        }
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                moveTaskToBack(true)
            }
        })
        initService()
    }

    private fun initService() {
        val serviceIntent = Intent(this, MainForegroundService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            startForegroundService(serviceIntent)
        } else {
            startService(serviceIntent)
        }
    }
}
