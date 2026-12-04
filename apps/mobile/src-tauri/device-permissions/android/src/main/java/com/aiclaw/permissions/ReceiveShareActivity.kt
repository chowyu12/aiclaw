package com.aiclaw.permissions

import android.app.Activity
import android.content.ContentResolver
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID

class ReceiveShareActivity : Activity() {
    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        if (state != null || intent.action !in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) {
            finish()
            return
        }
        val incoming = intent
        Thread {
            val root = File(filesDir, "share-inbox")
            val id = UUID.randomUUID().toString()
            val stage = File(root, ".$id")
            try {
                check(stage.mkdirs())
                val uris = linkedSetOf<Uri>()
                if (incoming.action == Intent.ACTION_SEND_MULTIPLE)
                    incoming.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let { uris.addAll(it) }
                else incoming.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)?.let { uris.add(it) }
                incoming.clipData?.let { clip ->
                    for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { uris.add(it) }
                }
                require(uris.size <= 32)
                val files = JSONArray()
                uris.forEachIndexed { index, uri ->
                    require(uri.scheme == ContentResolver.SCHEME_CONTENT)
                    val owner = packageManager.resolveContentProvider(uri.authority.orEmpty(), 0)
                    require(owner?.applicationInfo?.uid != applicationInfo.uid)
                    val name = contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
                        if (it.moveToFirst()) it.getString(0) else null
                    } ?: "attachment-${index + 1}"
                    val mime = contentResolver.getType(uri) ?: "application/octet-stream"
                    val limit = (if (mime.startsWith("image/")) 32 else 25) * 1024 * 1024
                    requireNotNull(contentResolver.openInputStream(uri)).use { input ->
                        File(stage, index.toString()).outputStream().use { output ->
                            val buffer = ByteArray(65536)
                            var count = 0L
                            while (true) {
                                val n = input.read(buffer)
                                if (n < 0) break
                                count += n
                                require(count <= limit)
                                output.write(buffer, 0, n)
                            }
                            require(count > 0)
                        }
                    }
                    files.put(JSONObject().put("name", File(name).name).put("type", mime))
                }
                val text = incoming.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
                    ?: incoming.clipData?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text?.toString().orEmpty()
                require(text.isNotBlank() || files.length() > 0)
                File(stage, "manifest.json").writeText(JSONObject().put("id", id).put("text", text).put("files", files).toString())
                check(stage.renameTo(File(root, id)))
                runOnUiThread {
                    packageManager.getLaunchIntentForPackage(packageName)?.let {
                        startActivity(it.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP))
                    }
                    finish()
                }
            } catch (e: Exception) {
                stage.deleteRecursively()
                runOnUiThread {
                    val zh = resources.configuration.locales[0].language == "zh"
                    Toast.makeText(this, if (zh) "无法导入分享内容，请检查文件及大小" else "Could not import the shared items. Check their size and availability.", Toast.LENGTH_LONG).show()
                    finish()
                }
            }
        }.start()
    }
}
