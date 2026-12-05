package com.aiclaw.permissions

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import app.tauri.annotation.InvokeArg
import android.speech.RecognizerIntent
import androidx.activity.result.ActivityResult
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.PermissionState
import app.tauri.plugin.Plugin

@InvokeArg
class SpeechArgs { lateinit var text: String; var locale: String = "" }

@InvokeArg
class DictationArgs { var locale: String = "" }

@InvokeArg
class HistoryEdgeArgs { var enabled: Boolean = false }

@InvokeArg
class InboxArgs { lateinit var id: String; var index: Int = -1 }

@TauriPlugin(permissions = [Permission(strings = [Manifest.permission.RECORD_AUDIO], alias = "microphone")])
class DevicePermissionsPlugin(private val activity: Activity) : Plugin(activity) {
    private val inboxRoot get() = java.io.File(activity.filesDir, "share-inbox")
    private fun envelope(args: InboxArgs): java.io.File {
        require(java.util.UUID.fromString(args.id).toString() == args.id)
        return java.io.File(inboxRoot, args.id)
    }

    @Command
    fun inbox(invoke: Invoke) {
        try {
            val next = inboxRoot.listFiles()?.filter { java.io.File(it, "manifest.json").isFile && !it.name.startsWith(".") }
                ?.minByOrNull { it.lastModified() }
            invoke.resolve(JSObject().put("manifest", next?.let { java.io.File(it, "manifest.json").readText() }))
        } catch (e: Exception) { invoke.reject(e.message ?: "Cannot open shared content") }
    }

    @Command
    fun sharedfile(invoke: Invoke) {
        try {
            val args = invoke.parseArgs(InboxArgs::class.java)
            require(args.index in 0..31)
            val data = java.io.File(envelope(args), args.index.toString()).readBytes()
            invoke.resolve(JSObject().put("encoded", android.util.Base64.encodeToString(data, android.util.Base64.NO_WRAP)))
        } catch (e: Exception) { invoke.reject(e.message ?: "Cannot read shared file") }
    }

    @Command
    fun ackshare(invoke: Invoke) {
        try {
            val dir = envelope(invoke.parseArgs(InboxArgs::class.java))
            require(!dir.exists() || dir.deleteRecursively())
            invoke.resolve()
        } catch (e: Exception) { invoke.reject(e.message ?: "Cannot remove shared content") }
    }

    private var voice: TextToSpeech? = null
    private var speaking: Invoke? = null

    private fun finishSpeech(call: Invoke, error: String? = null) {
        if (speaking !== call) return
        speaking = null
        voice?.stop()
        voice?.shutdown()
        voice = null
        if (error == null) call.resolve() else call.reject(error)
    }

    @Command
    fun silence(invoke: Invoke) {
        activity.runOnUiThread {
            speaking?.let { finishSpeech(it) }
            invoke.resolve()
        }
    }

    @Command
    fun speak(invoke: Invoke) {
        val args = invoke.parseArgs(SpeechArgs::class.java)
        activity.runOnUiThread {
            speaking?.let { finishSpeech(it) }
            speaking = invoke
            voice = TextToSpeech(activity.applicationContext) { status ->
                activity.runOnUiThread {
                    if (speaking === invoke) {
                        val engine = voice
                        if (status != TextToSpeech.SUCCESS || engine == null) {
                            finishSpeech(invoke, "系统朗读引擎不可用")
                        } else {
                            if (args.locale.isNotEmpty()) engine.language = java.util.Locale.forLanguageTag(args.locale)
                            engine.setOnUtteranceProgressListener(object : UtteranceProgressListener() {
                                override fun onStart(id: String?) {}
                                override fun onDone(id: String?) { activity.runOnUiThread { finishSpeech(invoke) } }
                                override fun onError(id: String?) { activity.runOnUiThread { finishSpeech(invoke, "朗读失败") } }
                            })
                            if (engine.speak(args.text, TextToSpeech.QUEUE_FLUSH, null, "reply") == TextToSpeech.ERROR)
                                finishSpeech(invoke, "无法开始朗读")
                        }
                    }
                }
            }
        }
    }

    @Command
    fun historyedge(invoke: Invoke) {
        val enabled = invoke.parseArgs(HistoryEdgeArgs::class.java).enabled
        activity.runOnUiThread {
            if (android.os.Build.VERSION.SDK_INT >= 29) {
                val view = activity.window.decorView
                val density = view.resources.displayMetrics.density
                val top = view.rootWindowInsets?.stableInsetTop ?: 0
                view.systemGestureExclusionRects = if (enabled) listOf(
                    android.graphics.Rect(0, top, (48 * density).toInt(), top + (200 * density).toInt())
                ) else emptyList()
            }
            invoke.resolve()
        }
    }

    @Command
    fun minimize(invoke: Invoke) {
        activity.runOnUiThread {
            if (activity.moveTaskToBack(true)) invoke.resolve()
            else invoke.reject("无法将应用切到后台")
        }
    }

    @Command
    fun dictate(invoke: Invoke) {
        if (getPermissionState("microphone") == PermissionState.GRANTED) launchDictation(invoke)
        else requestPermissionForAlias("microphone", invoke, "microphoneResult")
    }

    @PermissionCallback
    fun microphoneResult(invoke: Invoke) {
        if (getPermissionState("microphone") == PermissionState.GRANTED) launchDictation(invoke)
        else invoke.reject("未获得麦克风权限，可在系统设置中允许")
    }

    private fun launchDictation(invoke: Invoke) {
        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
            .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
        val locale = invoke.parseArgs(DictationArgs::class.java).locale
        if (locale.isNotEmpty()) intent.putExtra(RecognizerIntent.EXTRA_LANGUAGE, locale)
        if (intent.resolveActivity(activity.packageManager) == null) {
            invoke.reject("设备未安装语音识别服务")
            return
        }
        try { startActivityForResult(invoke, intent, "dictationResult") }
        catch (_: ActivityNotFoundException) { invoke.reject("设备未安装语音识别服务") }
    }

    @ActivityCallback
    fun dictationResult(invoke: Invoke, result: ActivityResult) {
        val text = if (result.resultCode == Activity.RESULT_OK)
            result.data?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)?.firstOrNull() else null
        invoke.resolve(JSObject().put("text", text.orEmpty()))
    }
}
