package com.stablechannels.app.ui.stan

import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowUpward
import androidx.compose.material.icons.filled.PersonOutline
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import com.stablechannels.app.ui.components.DoneToolbarButton
import com.stablechannels.app.ui.components.InkButton
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@Composable
internal fun StanBar(open: () -> Unit) {
    Spacer(Modifier.height(10.dp))
    Surface(
        onClick = open,
        shape = RoundedCornerShape(24.dp),
        color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f),
        contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            Modifier.padding(horizontal = 16.dp, vertical = 13.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(Icons.Default.Search, null, Modifier.size(20.dp))
            Text("Ask Stan…", style = MaterialTheme.typography.bodyLarge)
        }
    }
}

private enum class Panel {
    CHAT,
    CONTACTS,
    REVIEW,
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun StanSheet(
    session: StanSession,
    online: Boolean,
    canBuy: Boolean,
    canSell: Boolean,
    onAction: (StanReply) -> Unit,
    onDismiss: () -> Unit,
) {
    var panel by remember { mutableStateOf(Panel.CHAT) }
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = MaterialTheme.colorScheme.surface,
    ) {
        Column(Modifier.fillMaxHeight(0.92f).imePadding().padding(horizontal = 18.dp)) {
            val back = { panel = Panel.CHAT }
            BackHandler(enabled = panel != Panel.CHAT, onBack = back)
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                if (panel == Panel.CHAT) {
                    Text("Stan", style = MaterialTheme.typography.titleLarge)
                    Spacer(Modifier.weight(1f))
                    if (session.turns.isNotEmpty()) {
                        TextButton(onClick = session::clear) {
                            Text("Clear")
                        }
                    }
                    IconButton(onClick = { panel = Panel.CONTACTS }, enabled = !session.waiting) {
                        Icon(Icons.Default.PersonOutline, "Contacts")
                    }
                } else {
                    TextButton(onClick = back) { Text("Back") }
                    Text(
                        if (panel == Panel.CONTACTS) "Contacts" else "Cost basis",
                        style = MaterialTheme.typography.titleMedium,
                    )
                    Spacer(Modifier.weight(1f))
                }
                DoneToolbarButton(onClick = onDismiss)
            }
            when (panel) {
                Panel.CONTACTS -> StanContacts(session)
                Panel.REVIEW -> StanBasisReview(session, onSaved = back)
                Panel.CHAT -> {
                    val latest = session.latest
                    val list = rememberLazyListState()
                    LaunchedEffect(session.turns, latest) {
                        if (session.turns.isNotEmpty()) list.scrollToItem(session.turns.lastIndex)
                    }
                    LazyColumn(
                        state = list,
                        modifier = Modifier.weight(1f).fillMaxWidth(),
                        contentPadding = PaddingValues(vertical = 12.dp),
                        verticalArrangement = Arrangement.spacedBy(18.dp),
                    ) {
                        if (session.turns.isEmpty())
                            item {
                                Text(
                                    "Questions stay on this device.",
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    style = MaterialTheme.typography.bodyMedium,
                                )
                                Spacer(Modifier.height(16.dp))
                                for (prompt in
                                    listOf(
                                        "What is proof of work in Bitcoin?",
                                        "How much have I sent this month?",
                                        "Create a $20 invoice",
                                        "Show my receive address",
                                    )) {
                                    OutlinedButton(onClick = { session.ask(prompt) }) {
                                        Text(prompt)
                                    }
                                }
                            }
                        itemsIndexed(session.turns) { index, turn ->
                            Column(
                                Modifier.fillMaxWidth(),
                                verticalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Surface(
                                    shape = RoundedCornerShape(18.dp),
                                    color = MaterialTheme.colorScheme.surfaceVariant,
                                    modifier = Modifier.align(Alignment.End).padding(start = 32.dp),
                                ) {
                                    Text(
                                        turn.question,
                                        Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                                    )
                                }
                                if (turn.answer.isEmpty() && session.waiting) {
                                    CircularProgressIndicator(
                                        Modifier.size(20.dp),
                                        strokeWidth = 2.dp,
                                    )
                                } else {
                                    Text(turn.answer, style = MaterialTheme.typography.bodyLarge)
                                    if (turn.generated) {
                                        Text(
                                            "On-device AI",
                                            style = MaterialTheme.typography.labelSmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                }
                                if (index == session.turns.lastIndex && latest != null) {
                                    if (latest.action == "tax") {
                                        if (latest.review.isNotEmpty()) {
                                            InkButton(onClick = { panel = Panel.REVIEW }) {
                                                Text("Review cost basis")
                                            }
                                        }
                                        if (latest.csv.isNotEmpty()) CsvExport(latest.csv)
                                    } else {
                                        WalletAction(latest, online, canBuy, canSell) {
                                            if (latest.action == "contacts") panel = Panel.CONTACTS
                                            else onAction(latest)
                                        }
                                    }
                                }
                            }
                        }
                    }
                    StanInput(session)
                }
            }
        }
    }
}

@Composable
private fun WalletAction(
    reply: StanReply,
    online: Boolean,
    canBuy: Boolean,
    canSell: Boolean,
    onClick: () -> Unit,
) {
    val title =
        when (reply.action) {
            "send" -> "Review payment"
            "receive" -> "Open Receive"
            "anyInvoice" -> "Create any-amount invoice"
            "address" -> "Show Bitcoin address"
            "buy" -> "Review USD → BTC"
            "sell" -> "Review BTC → USD"
            "settings" -> "Open Settings"
            "history" -> "Open History"
            "contacts" -> "Manage contacts"
            else -> return
        }
    val enabled =
        when (reply.action) {
            "buy" -> online && canBuy
            "sell" -> online && canSell
            "send",
            "receive",
            "anyInvoice",
            "address" -> online
            else -> true
        }
    if (reply.destination.isNotBlank()) {
        Text(reply.destination, style = MaterialTheme.typography.bodySmall)
    }
    InkButton(onClick = onClick, enabled = enabled) { Text(title) }
    if (!enabled) {
        Text(
            if (online) "This action is currently unavailable in your wallet."
            else "Reconnect to continue.",
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun StanInput(session: StanSession) {
    val focus = remember { FocusRequester() }
    var text by remember { mutableStateOf("") }
    fun submit() {
        if (session.waiting || text.isBlank()) return
        session.ask(text.trim())
        text = ""
    }
    OutlinedTextField(
        value = text,
        onValueChange = { text = it },
        modifier = Modifier.fillMaxWidth().padding(bottom = 12.dp).focusRequester(focus),
        shape = RoundedCornerShape(24.dp),
        maxLines = 4,
        placeholder = { Text("Ask Stan…") },
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send, autoCorrectEnabled = false),
        keyboardActions = KeyboardActions(onSend = { submit() }),
        trailingIcon = {
            FilledIconButton(onClick = ::submit, enabled = text.isNotBlank() && !session.waiting) {
                Icon(Icons.Default.ArrowUpward, "Ask Stan")
            }
        },
    )
    LaunchedEffect(Unit) { focus.requestFocus() }
}

@Composable
private fun CsvExport(csv: String) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val launcher =
        rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("text/csv")) { uri
            ->
            if (uri != null)
                scope.launch {
                    val saved =
                        withContext(Dispatchers.IO) {
                            runCatching {
                                checkNotNull(context.contentResolver.openOutputStream(uri, "wt"))
                                    .bufferedWriter()
                                    .use {
                                        it.write(csv)
                                    }
                            }
                                .isSuccess
                        }
                    Toast.makeText(
                            context,
                            if (saved) "CSV saved" else "Couldn’t save CSV",
                            Toast.LENGTH_SHORT,
                        )
                        .show()
                }
        }
    OutlinedButton(onClick = { launcher.launch("Stable-Channels-tax.csv") }) { Text("Save CSV") }
}
