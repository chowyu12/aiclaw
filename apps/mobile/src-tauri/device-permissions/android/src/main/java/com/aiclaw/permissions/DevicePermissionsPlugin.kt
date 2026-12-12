package com.aiclaw.permissions

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import app.tauri.annotation.InvokeArg
import android.speech.RecognizerIntent
import androidx.activity.result.ActivityResult
import androidx.appcompat.app.AppCompatActivity
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.PermissionState
import app.tauri.plugin.Plugin
import java.io.File

@InvokeArg
class SpeechArgs { lateinit var text: String; var locale: String = "" }

@InvokeArg
class DictationArgs { var locale: String = "" }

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
    private val main = Handler(Looper.getMainLooper())
    private var recording: Recording? = null
    private var recordingPermission: Invoke? = null

    private data class Recording(
        val call: Invoke,
        val recorder: MediaRecorder,
        val file: File,
        val dialog: AlertDialog,
        val timeout: Runnable,
    )

    @Command
    fun record(invoke: Invoke) {
        activity.runOnUiThread {
            if (recording != null || recordingPermission != null) {
                invoke.reject("录音进行中")
            } else if (getPermissionState("microphone") == PermissionState.GRANTED) {
                beginRecording(invoke)
            } else {
                recordingPermission = invoke
                requestPermissionForAlias("microphone", invoke, "recordingPermissionResult")
            }
        }
    }

    @PermissionCallback
    fun recordingPermissionResult(invoke: Invoke) {
        activity.runOnUiThread {
            if (recordingPermission !== invoke) return@runOnUiThread
            recordingPermission = null
            if (getPermissionState("microphone") == PermissionState.GRANTED) beginRecording(invoke)
            else invoke.reject("未获得麦克风权限，可在系统设置中允许")
        }
    }

    @Suppress("DEPRECATION")
    private fun beginRecording(invoke: Invoke) {
        if (activity.isFinishing || activity.isDestroyed) {
            invoke.resolve(JSObject())
            return
        }
        var file: File? = null
        var recorder: MediaRecorder? = null
        try {
            val temporary = File.createTempFile("voice-", ".m4a", activity.cacheDir)
            file = temporary
            val engine = if (Build.VERSION.SDK_INT >= 31) MediaRecorder(activity) else MediaRecorder()
            recorder = engine
            val zh = invoke.parseArgs(DictationArgs::class.java).locale.startsWith("zh")
            val dialog = AlertDialog.Builder(activity)
                .setTitle(if (zh) "录音" else "Record audio")
                .setMessage(if (zh) "完成后将录音发送给已配置的听写模型，转写结果填入草稿。" else "Finish to send the recording to the configured transcription model and fill the draft.")
                .setNegativeButton(if (zh) "取消" else "Cancel") { _, _ -> finishRecording(invoke, false) }
                .setPositiveButton(if (zh) "完成" else "Done") { _, _ -> finishRecording(invoke, true) }
                .setOnCancelListener { finishRecording(invoke, false) }
                .create()
            engine.setAudioSource(MediaRecorder.AudioSource.MIC)
            engine.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4)
            engine.setAudioEncoder(MediaRecorder.AudioEncoder.AAC)
            engine.setAudioChannels(1)
            engine.setAudioSamplingRate(16000)
            engine.setAudioEncodingBitRate(48000)
            engine.setOutputFile(temporary.absolutePath)
            engine.prepare()
            engine.start()
            val timeout = Runnable { finishRecording(invoke, true) }
            recording = Recording(invoke, engine, temporary, dialog, timeout)
            engine.setOnErrorListener { _, _, _ ->
                activity.runOnUiThread { finishRecording(invoke, false, "录音失败，请重试") }
            }
            dialog.show()
            main.postDelayed(timeout, 60000)
        } catch (_: Exception) {
            if (recording?.call === invoke) {
                finishRecording(invoke, false, "无法启动麦克风")
            } else {
                recorder?.release()
                file?.delete()
                invoke.reject("无法启动麦克风")
            }
        }
    }

    private fun finishRecording(invoke: Invoke, keep: Boolean, error: String? = null) {
        val current = recording ?: return
        if (current.call !== invoke) return
        recording = null
        main.removeCallbacks(current.timeout)
        current.dialog.dismiss()
        val stopped = runCatching { current.recorder.stop() }.isSuccess
        current.recorder.release()
        try {
            if (error != null) invoke.reject(error)
            else if (!keep) invoke.resolve(JSObject())
            else if (!stopped || current.file.length() !in 1L..(2L * 1024 * 1024)) {
                invoke.reject("录音为空或超过大小限制")
            } else {
                val encoded = android.util.Base64.encodeToString(current.file.readBytes(), android.util.Base64.NO_WRAP)
                invoke.resolve(JSObject().put("encoded", encoded))
            }
        } catch (_: Exception) {
            invoke.reject("无法读取录音")
        } finally {
            current.file.delete()
        }
    }

    override fun onPause(activity: AppCompatActivity) {
        recording?.let { finishRecording(it.call, false) }
    }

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
    fun minimize(invoke: Invoke) {
        activity.runOnUiThread {
            if (activity.moveTaskToBack(true)) invoke.resolve()
            else invoke.reject("无法将应用切到后台")
        }
    }

    @Command
    fun dictate(invoke: Invoke) {
        if (recording != null || recordingPermission != null) {
            invoke.reject("录音进行中")
            return
        }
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
