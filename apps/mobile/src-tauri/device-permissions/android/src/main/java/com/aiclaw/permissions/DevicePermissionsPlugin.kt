package com.aiclaw.permissions

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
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

@TauriPlugin(permissions = [Permission(strings = [Manifest.permission.RECORD_AUDIO], alias = "microphone")])
class DevicePermissionsPlugin(private val activity: Activity) : Plugin(activity) {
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
