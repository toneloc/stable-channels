package com.stablechannels.app.ui.stan

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.send.BitcoinNetwork
import com.stablechannels.app.domain.send.DestinationClassification
import com.stablechannels.app.domain.send.PaymentDestinationClassifier
import com.stablechannels.app.domain.send.SendDestination
import com.stablechannels.app.services.LdkLightningInvoiceDecoder
import com.stablechannels.app.services.StanBasis
import com.stablechannels.app.services.StanContact
import com.stablechannels.app.services.StanStore
import com.stablechannels.app.services.toDomain
import java.time.LocalDate
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

internal data class StanTurn(
    val question: String,
    val answer: String,
    val generated: Boolean = false,
)

/** Owned by the unlocked Home composition. A lock or tab change drops the entire session. */
internal class StanSession(
    private val app: AppState,
    private val store: StanStore,
    private val scope: CoroutineScope,
) {
    var turns by mutableStateOf(emptyList<StanTurn>())
        private set

    var latest by mutableStateOf<StanReply?>(null)
        private set

    var waiting by mutableStateOf(false)
        private set

    private var priorContext = ""
    private var pending: Job? = null

    fun clear() {
        pending?.cancel()
        pending = null
        waiting = false
        turns = emptyList()
        latest = null
        priorContext = ""
    }

    fun openedAction() {
        // Keep follow-up context, but reopening Stan must not offer a stale payment button.
        latest = latest?.copy(action = "none")
    }

    fun ask(question: String, retry: Boolean = false) {
        if (waiting || question.isBlank() || !store.enabled) return
        waiting = true
        if (!retry) priorContext = latest?.context.orEmpty()
        val history = if (retry) turns.dropLast(1) else turns.takeLast(29)
        turns = history + StanTurn(question, "")
        latest = null
        pending = scope.launch {
            try {
                val reply = askStan(app, question, priorContext, store)
                ensureActive()
                turns = history + StanTurn(question, reply.text, reply.generated)
                latest = reply
            } catch (e: CancellationException) {
                throw e
            } catch (_: LinkageError) {
                ensureActive()
                turns =
                    history +
                        StanTurn(question, "Stan’s on-device engine is unavailable on this phone.")
            } catch (_: Exception) {
                ensureActive()
                turns =
                    history +
                        StanTurn(
                            question,
                            "I couldn’t load the wallet data needed to answer. Please try again.",
                        )
            } finally {
                // A cancelled native call can return after the user has started another turn.
                if (isActive) {
                    waiting = false
                    pending = null
                }
            }
        }
    }

    fun contacts(): List<StanContact> = store.load().contacts

    fun addContact(rawName: String, rawDestination: String): String? {
        val name = rawName.trim()
        val destination = rawDestination.trim()
        val data = store.load()
        if (!validContactName(name)) {
            return "Use up to 64 letters, spaces, periods, apostrophes or hyphens."
        }
        if (data.contacts.any { it.name.equals(name, ignoreCase = true) }) {
            return "That name is already saved. Choose a different name."
        }
        val network =
            app.nodeService.activeNetwork?.toDomain()
                ?: return "Wait for the wallet to start before saving a contact."
        val address =
            reusableAddress(
                destination,
                network,
                PaymentDestinationClassifier(LdkLightningInvoiceDecoder),
            ) ?: return "Enter a Bitcoin address or BOLT12 offer for this wallet."
        val contacts = data.contacts + StanContact(name, address)
        store.save(data.copy(contacts = contacts.sortedBy { it.name.lowercase() }))
        if (latest?.action == "send") latest = null
        return null
    }

    fun removeContact(contact: StanContact) {
        val data = store.load()
        store.save(data.copy(contacts = data.contacts - contact))
        // Clear the saved recipient in follow-up context along with the action.
        latest = null
    }

    fun saveBasis(id: Long, entry: StanBasis?) {
        val data = store.load()
        val remaining = data.basis.filterNot { it.id == id }
        store.save(data.copy(basis = if (entry == null) remaining else remaining + entry))
        ask(turns.last().question, retry = true)
    }
}

internal fun validContactName(name: String): Boolean =
    name.length <= 64 && name.any { it.isLetter() } && name.all { it.isLetter() || it in " .'-" }

/** Exclude invoices, URI amounts and extra instructions from saved payees. */
internal fun reusableAddress(
    raw: String,
    network: BitcoinNetwork,
    classifier: PaymentDestinationClassifier,
): String? {
    if (raw.any { it.isWhitespace() || it == '?' || it == ':' }) return null
    val classified = classifier.classify(raw, network) as? DestinationClassification.Valid
    return when (val destination = classified?.destination) {
        is SendDestination.Onchain,
        is SendDestination.Bolt12 -> destination.raw
        else -> null
    }
}

internal fun basisEntry(
    row: StanReview,
    amount: String,
    date: String,
): StanBasis? {
    if (!amount.matches(Regex("[0-9]{1,12}(\\.[0-9]{1,2})?"))) return null
    val acquired = runCatching { LocalDate.parse(date) }.getOrNull() ?: return null
    val received = runCatching { LocalDate.parse(row.received) }.getOrNull() ?: return null
    if (acquired.year !in 1..9999 || acquired > received || acquired > LocalDate.now()) return null
    return StanBasis(row.id, amount.toDouble(), acquired.toString())
}
