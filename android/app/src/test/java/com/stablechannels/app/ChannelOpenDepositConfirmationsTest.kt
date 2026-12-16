package com.stablechannels.app

import com.stablechannels.app.services.ChannelOpenOffer
import com.stablechannels.app.services.NodeService
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.BestBlock
import org.lightningdevkit.ldknode.ConfirmationStatus
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.NodeStatus
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** How many confirmations the wallet's newest deposit has, as read from the node (#553). */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ChannelOpenDepositConfirmationsTest {
    private var state: AppState? = null

    @After
    fun tearDown() {
        state?.let { setNode(it, null) }
    }

    private fun setNode(appState: AppState, node: Node?) {
        NodeService::class
            .java
            .getDeclaredField("node")
            .apply { isAccessible = true }
            .set(appState.nodeService, node)
    }

    @Suppress("UNCHECKED_CAST")
    private fun <T> flow(owner: Any, type: Class<*>, name: String): MutableStateFlow<T> =
        type.getDeclaredField(name).apply { isAccessible = true }.get(owner) as MutableStateFlow<T>

    /** What Home is offered with 100,000 confirmed sats and a newest deposit at [confirmations]. */
    private fun offerWith(confirmations: Int?): ChannelOpenOffer {
        val appState = AppState(RuntimeEnvironment.getApplication()).also { state = it }
        flow<Boolean>(appState.nodeService, NodeService::class.java, "_isRunning").value = true
        flow<Long>(appState, AppState::class.java, "_onchainBalanceSats").value = 100_000L
        flow<Long>(appState, AppState::class.java, "_spendableOnchainSats").value = 100_000L
        flow<Int?>(appState, AppState::class.java, "_newestDepositConfirmations").value =
            confirmations
        return appState.channelOpenOffer(pendingOnchainSends = 0)
    }

    @Test
    fun `Open account is offered from the deposit's third confirmation on`() {
        val waiting = ChannelOpenOffer.Blocked(ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING)
        assertEquals(waiting, offerWith(1))
        assertEquals(waiting, offerWith(2))
        assertEquals(ChannelOpenOffer.Available(100_000L), offerWith(3))
        assertEquals(ChannelOpenOffer.Available(100_000L), offerWith(null))
    }

    private fun confirmedAt(height: UInt) =
        ConfirmationStatus.Confirmed("00".repeat(32), height, 0uL)

    private fun payment(
        kind: PaymentKind,
        direction: PaymentDirection = PaymentDirection.INBOUND,
        status: PaymentStatus = PaymentStatus.PENDING,
    ): PaymentDetails =
        mock(PaymentDetails::class.java).also {
            `when`(it.kind).thenReturn(kind)
            `when`(it.direction).thenReturn(direction)
            `when`(it.status).thenReturn(status)
        }

    private fun onchain(status: ConfirmationStatus) =
        PaymentKind.Onchain("ab".repeat(32), status, null)

    /** What the app reads from a node whose chain tip is at 100 and that lists [payments]. */
    private fun read(payments: List<PaymentDetails>?): Int? {
        val appState = AppState(RuntimeEnvironment.getApplication()).also { state = it }
        if (payments != null) {
            // Built first: a mock cannot be stubbed inside another mock's stubbing.
            val status = mock(NodeStatus::class.java)
            `when`(status.currentBestBlock).thenReturn(BestBlock("00".repeat(32), 100u))
            val node = mock(Node::class.java)
            `when`(node.status()).thenReturn(status)
            `when`(node.listPayments(null))
                .thenReturn(org.lightningdevkit.ldknode.PaymentDetailsPage(payments, null))
            setNode(appState, node)
        }
        return AppState::class
            .java
            .getDeclaredMethod("readNewestDepositConfirmations")
            .apply { isAccessible = true }
            .invoke(appState) as Int?
    }

    @Test
    fun `the newest confirmed deposit is counted from the node's chain tip`() {
        val old = payment(onchain(confirmedAt(40u)))
        val newest = payment(onchain(confirmedAt(99u)))

        assertEquals(2, read(listOf(old, newest)))
        assertEquals(61, read(listOf(old)))
    }

    @Test
    fun `only confirmed deposits of this wallet are counted`() {
        val deposit = payment(onchain(confirmedAt(90u)))
        // A send, a deposit that failed, one still unconfirmed, and a Lightning payment.
        val send = payment(onchain(confirmedAt(100u)), direction = PaymentDirection.OUTBOUND)
        val failed = payment(onchain(confirmedAt(100u)), status = PaymentStatus.FAILED)
        val unconfirmed = payment(onchain(ConfirmationStatus.Unconfirmed))
        val lightning = payment(PaymentKind.Spontaneous("cd".repeat(32), null))

        assertEquals(11, read(listOf(send, failed, unconfirmed, lightning, deposit)))
        assertNull(read(listOf(send, failed, unconfirmed, lightning)))
    }

    @Test
    fun `no node lists no deposit, and a node that cannot answer counts as none confirmed`() {
        assertNull(read(null))

        val appState = AppState(RuntimeEnvironment.getApplication()).also { state = it }
        val node = mock(Node::class.java)
        `when`(node.listPayments(null)).thenThrow(IllegalStateException("node stopped"))
        setNode(appState, node)
        val confirmations =
            AppState::class
                .java
                .getDeclaredMethod("readNewestDepositConfirmations")
                .apply { isAccessible = true }
                .invoke(appState)
        assertEquals(0, confirmations)
    }
}
