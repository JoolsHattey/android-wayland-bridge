package dev.awb

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import android.util.Log
import android.widget.Toast

/**
 * Android's folder picker for a Linux app's folder chooser (the file
 * chooser portal, native/src/filechooser.rs). Invisible: it only holds the
 * picker's result, maps the picked folder to its path in the chroot and
 * answers the compositor with [Native.folderPicked].
 */
class FolderPickerActivity : Activity() {
    private var id = 0
    private var answered = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        id = intent.getIntExtra(EXTRA_ID, 0)
        answered = savedInstanceState?.getBoolean(KEY_ANSWERED) ?: false
        if (savedInstanceState == null) pick(intent.getStringExtra(EXTRA_INITIAL).orEmpty())
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(KEY_ANSWERED, answered)
    }

    private fun pick(initial: String) {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
        uriFor(initial)?.let { intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI, it) }
        try {
            @Suppress("DEPRECATION")
            startActivityForResult(intent, REQUEST)
        } catch (e: Exception) {
            Log.e(AwbApp.TAG, "folder picker: $e")
            answer(null)
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode != REQUEST) return
        val tree = data?.data
        if (resultCode != RESULT_OK || tree == null) return answer(null)
        val path = chrootPath(tree)
        if (path == null) {
            // Cloud and removable storage aren't in the chroot: ask again.
            Log.w(AwbApp.TAG, "folder picker: $tree is not in the chroot")
            Toast.makeText(this, "Pick a folder on this device's internal storage", Toast.LENGTH_LONG).show()
            return pick("")
        }
        answer(path)
    }

    private fun answer(path: String?) {
        if (!answered) {
            answered = true
            Native.folderPicked(id, path)
        }
        finish()
    }

    override fun onDestroy() {
        // Closed some other way (its task was dismissed): a cancel.
        if (isFinishing && !answered) {
            answered = true
            Native.folderPicked(id, null)
        }
        super.onDestroy()
    }

    companion object {
        const val EXTRA_ID = "dev.awb.extra.PICK_ID"
        const val EXTRA_INITIAL = "dev.awb.extra.PICK_INITIAL"
        private const val KEY_ANSWERED = "answered"
        private const val REQUEST = 1

        private const val EXTERNAL = "com.android.externalstorage.documents"
        private const val DOWNLOADS = "com.android.providers.downloads.documents"

        /**
         * Shared storage as the chroot sees it: /data/debian/enter bind-mounts
         * this user's /data/media/<user> (Android's /storage/emulated/0)
         * at /sdcard.
         */
        private const val SDCARD = "/sdcard"
        private const val EMULATED = "/storage/emulated/0"

        /** The chroot path of a picked tree, if it is on shared storage. */
        fun chrootPath(tree: Uri): String? {
            val doc = runCatching { DocumentsContract.getTreeDocumentId(tree) }.getOrNull() ?: return null
            val path = when (tree.authority) {
                // "primary:Documents/Notes"; other volumes (SD cards, USB) are "<uuid>:…".
                EXTERNAL -> doc.removePrefix("primary:").takeIf { doc.startsWith("primary:") }?.let { "$SDCARD/$it" }
                DOWNLOADS -> when {
                    doc == "downloads" -> "$SDCARD/Download"
                    doc.startsWith("raw:$EMULATED") -> SDCARD + doc.removePrefix("raw:$EMULATED")
                    else -> null
                }
                else -> null
            } ?: return null
            // No way out of shared storage.
            return path.trimEnd('/').takeIf { p -> p.split('/').none { it == ".." } }
        }

        /** Where the picker opens for a chroot path under /sdcard. */
        private fun uriFor(path: String): Uri? {
            val rel = when {
                path == SDCARD -> ""
                path.startsWith("$SDCARD/") -> path.removePrefix("$SDCARD/").trimEnd('/')
                else -> return null
            }
            return DocumentsContract.buildDocumentUri(EXTERNAL, "primary:$rel")
        }
    }
}
