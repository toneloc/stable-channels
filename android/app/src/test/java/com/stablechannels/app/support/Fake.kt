package com.stablechannels.app.support

import org.mockito.Answers
import org.mockito.Mockito.mock
import org.mockito.stubbing.Answer

/** A mock that answers by function name. A null answer falls back to the default one. */
inline fun <reified T : Any> fake(crossinline answers: (String, Array<Any?>) -> Any?): T =
    mock(
        T::class.java,
        Answer<Any?> { call ->
            // Kotlin adds a suffix to the names of functions that use unsigned numbers.
            answers(call.method.name.substringBefore('-'), call.arguments)
                ?: Answers.RETURNS_DEFAULTS.answer(call)
        },
    )
