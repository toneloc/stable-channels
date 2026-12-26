package com.stablechannels.app.ui.components

import android.app.Application
import androidx.compose.foundation.clickable
import androidx.compose.material3.Text
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipboardManager
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.text.AnnotatedString
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class CopyFeedbackTest {
    @get:Rule val compose = createComposeRule()

    private val clipboard =
        object : ClipboardManager {
            var held: AnnotatedString? = null

            override fun getText() = held

            override fun setText(annotatedString: AnnotatedString) {
                held = annotatedString
            }
        }

    @Test
    fun `a tap copies the full value and says so for two seconds`() {
        compose.mainClock.autoAdvance = false
        compose.setContent {
            CompositionLocalProvider(LocalClipboardManager provides clipboard) {
                val feedback = rememberCopyFeedback("full id")
                Text(
                    if (feedback.copied) "copied" else "idle",
                    Modifier.clickable(onClick = feedback.copy),
                )
            }
        }

        compose.onNodeWithText("idle").performClick()
        compose.mainClock.advanceTimeBy(1_000)
        assertEquals("full id", clipboard.held?.text)
        compose.onNodeWithText("copied").assertExists()

        compose.mainClock.advanceTimeBy(1_500)
        compose.onNodeWithText("idle").assertExists()
    }
}
