package com.stablechannels.app.domain

/**
 * How many payments one confirmation pass looks up, and how many of those are the newest ones. The
 * rest are drawn at random from the older ones, so no number of newer deposits can shut one out.
 */
object ConfirmationPolicy {
    const val MAX_LOOKUPS_PER_PASS = 100
    const val NEWEST_PER_PASS = 50
}
