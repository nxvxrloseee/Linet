package org.linet

import android.os.Looper
import org.robolectric.Shadows.shadowOf
import android.content.DialogInterface
import android.content.Intent
import android.content.Context
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.shadows.ShadowAlertDialog

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [29], manifest = Config.NONE, instrumentedPackages = ["org.linet"], shadows = [ShadowHandoff::class])
class ShareActivityTest {
    @Test
    fun hiddenSecondLineUrlIsShownAndOnlySentAfterConfirmation() {
        ShadowHandoff.sentUrl = null
        val url = "https://phishing.example"
        val payload = "a".repeat(500) + "\n" + url
        val intent = Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, payload)
        val controller = Robolectric.buildActivity(ShareActivity::class.java, intent).setup()
        val dialog = ShadowAlertDialog.getLatestAlertDialog()
        assertEquals(url, shadowOf(dialog).message.toString())
        assertNull(ShadowHandoff.sentUrl)
        dialog.getButton(DialogInterface.BUTTON_POSITIVE).performClick()
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals(url, ShadowHandoff.sentUrl)
        assertTrue(controller.get().isFinishing)
    }

    @Test
    fun truncatedTextShowsLengthAndDestroyDismissesDialog() {
        val text = "a".repeat(501)
        val intent = Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, text)
        val controller = Robolectric.buildActivity(ShareActivity::class.java, intent).setup()
        val dialog = ShadowAlertDialog.getLatestAlertDialog()
        assertEquals("${text.take(500)}… (501 симв.)", shadowOf(dialog).message.toString())
        controller.pause().stop().destroy()
        assertFalse(dialog.isShowing)
    }

    @Test
    fun externalTextRequiresConfirmationAndCanBeCancelled() {
        val intent = Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, "untrusted replacement")
        val controller = Robolectric.buildActivity(ShareActivity::class.java, intent).setup()
        val dialog = ShadowAlertDialog.getLatestAlertDialog()
        assertNotNull(dialog)
        assertFalse(controller.get().isFinishing)
        dialog.getButton(DialogInterface.BUTTON_NEGATIVE).performClick()
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(controller.get().isFinishing)
    }
}

@Implements(value = Handoff::class, isInAndroidSdk = false)
class ShadowHandoff {
    companion object {
        var sentUrl: String? = null
    }

    @Implementation
    fun send(context: Context, url: String, title: String) {
        sentUrl = url
    }
}
