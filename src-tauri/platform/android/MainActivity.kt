package com.zzerfu.neardesk

import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.view.WindowManager
import android.webkit.JavascriptInterface
import android.webkit.WebSettings
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/**
 * NearDesk Android 控制端主 Activity。
 *
 * 相比默认 TauriActivity 额外提供：
 * 1. 前台持有 Wi-Fi MulticastLock，避免部分机型丢弃 UDP 9528 局域网发现回包；
 * 2. 允许 WebView 无手势限制播放远控音频与连接局域网 ws://；
 * 3. 暴露 window.__NEARDESK_ANDROID__ 桥接接口（屏幕常亮、沉浸式全屏、横竖屏锁定、状态栏明暗同步、真实设备型号）；
 * 4. 拦截系统返回键交由前端处理（收起浮层 / 退出设置 / 远控界面二次确认防误触）。
 */
class MainActivity : TauriActivity() {
  private var activeWebView: WebView? = null
  private var multicastLock: WifiManager.MulticastLock? = null
  private var isLightTheme: Boolean = false
  private var isImmersiveMode: Boolean = false

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)

    val nightMask = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
    isLightTheme = nightMask != Configuration.UI_MODE_NIGHT_YES
    applySystemBarsAppearance()

    onBackPressedDispatcher.addCallback(
      this,
      object : OnBackPressedCallback(true) {
        override fun handleOnBackPressed() {
          val wv = activeWebView
          if (wv == null) {
            moveTaskToBack(true)
            return
          }
          wv.evaluateJavascript(
            "(function(){ return window.__NEARDESK_HANDLE_BACK__ ? Boolean(window.__NEARDESK_HANDLE_BACK__()) : false; })()"
          ) { result ->
            if (result != "true") {
              runOnUiThread { moveTaskToBack(true) }
            }
          }
        }
      }
    )
  }

  @SuppressLint("SetJavaScriptEnabled")
  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    activeWebView = webView
    webView.settings.apply {
      mediaPlaybackRequiresUserGesture = false
      mixedContentMode = WebSettings.MIXED_CONTENT_ALWAYS_ALLOW
      domStorageEnabled = true
    }
    webView.addJavascriptInterface(NearDeskAndroidBridge(), "__NEARDESK_ANDROID__")
  }

  override fun onResume() {
    super.onResume()
    acquireMulticastLock()
    applySystemBarsAppearance()
  }

  override fun onWindowFocusChanged(hasFocus: Boolean) {
    super.onWindowFocusChanged(hasFocus)
    if (hasFocus) {
      applySystemBarsAppearance()
    }
  }

  override fun onPause() {
    releaseMulticastLock()
    super.onPause()
  }

  override fun onDestroy() {
    releaseMulticastLock()
    activeWebView = null
    super.onDestroy()
  }

  @Suppress("DEPRECATION")
  private fun applySystemBarsAppearance() {
    val useLightBars = isLightTheme && !isImmersiveMode
    window.clearFlags(WindowManager.LayoutParams.FLAG_TRANSLUCENT_STATUS)
    window.addFlags(WindowManager.LayoutParams.FLAG_DRAWS_SYSTEM_BAR_BACKGROUNDS)
    window.statusBarColor = when {
      isImmersiveMode -> Color.BLACK
      useLightBars -> Color.parseColor("#F7F9FC")
      else -> Color.parseColor("#10141D")
    }
    window.navigationBarColor = when {
      isImmersiveMode -> Color.BLACK
      useLightBars -> Color.parseColor("#F1F5FA")
      else -> Color.parseColor("#0B0E14")
    }
    val controller = WindowInsetsControllerCompat(window, window.decorView)
    controller.isAppearanceLightStatusBars = useLightBars
    controller.isAppearanceLightNavigationBars = useLightBars
  }

  private fun acquireMulticastLock() {
    try {
      if (multicastLock == null) {
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
        multicastLock = wifi?.createMulticastLock("NearDeskDiscovery")?.apply {
          setReferenceCounted(false)
        }
      }
      if (multicastLock?.isHeld == false) {
        multicastLock?.acquire()
      }
    } catch (_: Throwable) {
      // 某些无 Wi-Fi 硬件或模拟器环境可能抛出异常，静默降级即可。
    }
  }

  private fun releaseMulticastLock() {
    try {
      if (multicastLock?.isHeld == true) {
        multicastLock?.release()
      }
    } catch (_: Throwable) {
      // 忽略释放异常
    }
  }

  private inner class NearDeskAndroidBridge {
    @JavascriptInterface
    fun getDeviceName(): String {
      val manufacturer = Build.MANUFACTURER?.trim().orEmpty()
      val model = Build.MODEL?.trim().orEmpty()
      if (model.isEmpty()) return "Android"
      if (manufacturer.isEmpty() || model.startsWith(manufacturer, ignoreCase = true)) {
        return model
      }
      val cap = manufacturer.replaceFirstChar { it.uppercase() }
      return "$cap $model"
    }

    @JavascriptInterface
    fun setKeepScreenOn(enabled: Boolean) {
      runOnUiThread {
        if (enabled) {
          window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
          window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
      }
    }

    @JavascriptInterface
    fun setImmersive(enabled: Boolean) {
      runOnUiThread {
        isImmersiveMode = enabled
        WindowCompat.setDecorFitsSystemWindows(window, !enabled)
        val controller = WindowInsetsControllerCompat(window, window.decorView)
        if (enabled) {
          controller.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
          controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
          controller.show(WindowInsetsCompat.Type.systemBars())
        }
        applySystemBarsAppearance()
      }
    }

    @JavascriptInterface
    fun setTheme(isLight: Boolean) {
      runOnUiThread {
        isLightTheme = isLight
        applySystemBarsAppearance()
      }
    }

    @JavascriptInterface
    fun setOrientation(mode: String) {
      runOnUiThread {
        requestedOrientation = when (mode) {
          "landscape" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
          "portrait" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
          else -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
      }
    }
  }
}
