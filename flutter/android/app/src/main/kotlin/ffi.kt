// ffi.kt

package ffi

import android.content.Context
import android.view.Surface
import java.nio.ByteBuffer

import io.github.rustadministrator.rustadmin.RdClipboardManager

object FFI {
    init {
        System.loadLibrary("rustdesk")
    }

    external fun init(ctx: Context)
    external fun onAppStart(ctx: Context)
    external fun setClipboardManager(clipboardManager: RdClipboardManager)
    external fun startServer(app_dir: String, custom_client_config: String)
    external fun startService()
    external fun onVideoFrameUpdate(buf: ByteBuffer)
    external fun onAudioFrameUpdate(buf: ByteBuffer, len: Int)
    external fun translateLocale(localeName: String, input: String): String
    external fun refreshScreen()
    external fun setFrameRawEnable(name: String, value: Boolean)
    external fun setCodecInfo(info: String)
    external fun getLocalOption(key: String): String
    external fun getBuildinOption(key: String): String
    external fun onClipboardUpdate(clips: ByteBuffer)
    external fun isServiceClipboardEnabled(): Boolean
    external fun isOutgoingSessionActive(sessionId: String): Boolean
    /** The network for the traffic statistics: 1 Wi-Fi or Ethernet, 2 mobile data, 3 other. */
    external fun setNetworkKind(kind: Int)
    external fun closeOutgoingSession(sessionId: String): Boolean
    external fun logDiagnostic(level: String, message: String)
    external fun getNativeBuildInfo(): String
    external fun setRemoteVideoSurface(
        display: Int,
        surface: Surface,
        refreshPeriodNanos: Long,
    ): Boolean
    external fun clearRemoteVideoSurface(display: Int)
    external fun updateRemoteVideoRefreshPeriod(
        display: Int,
        refreshPeriodNanos: Long,
    ): Boolean
}
