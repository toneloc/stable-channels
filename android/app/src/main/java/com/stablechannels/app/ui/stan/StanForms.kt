package com.stablechannels.app.ui.stan

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.DeleteOutline
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.stablechannels.app.services.StanStore
import com.stablechannels.app.ui.components.InkButton
import java.util.Locale

@Composable
internal fun StanPreferences() {
    val context = LocalContext.current
    val store = remember { StanStore(context) }
    var enabled by remember { mutableStateOf(store.enabled) }
    var confirm by remember { mutableStateOf(false) }
    var cleared by remember { mutableStateOf(false) }
    ListItem(
        headlineContent = { Text("Ask Stan", style = MaterialTheme.typography.bodyMedium) },
        supportingContent = { Text("On-device wallet assistant on Home") },
        leadingContent = { Icon(Icons.Default.Search, null) },
        trailingContent = {
            Switch(
                checked = enabled,
                onCheckedChange = {
                    enabled = it
                    store.enabled = it
                },
            )
        },
    )
    TextButton(
        onClick = { confirm = true },
        modifier = Modifier.padding(start = 44.dp),
        enabled = !cleared,
    ) {
        Text(if (cleared) "Saved Stan data cleared" else "Clear Stan contacts and cost basis")
    }
    if (confirm) {
        AlertDialog(
            onDismissRequest = { confirm = false },
            title = { Text("Clear saved Stan data?") },
            text = {
                Text(
                    "This permanently deletes the contacts and cost basis you entered on this device."
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        store.clearData()
                        cleared = true
                        confirm = false
                    }
                ) {
                    Text("Clear data", color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = { TextButton(onClick = { confirm = false }) { Text("Cancel") } },
        )
    }
}

@Composable
internal fun StanContacts(session: StanSession) {
    var contacts by remember { mutableStateOf(session.contacts()) }
    var name by remember { mutableStateOf("") }
    var destination by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    LazyColumn(
        contentPadding = PaddingValues(vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        item {
            Text(
                "Save a reusable payment destination on this device.",
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        item {
            OutlinedTextField(
                name,
                { name = it },
                label = { Text("Name") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
        }
        item {
            OutlinedTextField(
                destination,
                { destination = it },
                label = { Text("Bitcoin address or BOLT12 offer") },
                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
                minLines = 2,
                maxLines = 4,
                modifier = Modifier.fillMaxWidth(),
            )
        }
        item {
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            InkButton(
                onClick = {
                    error = session.addContact(name, destination)
                    if (error == null) {
                        contacts = session.contacts()
                        name = ""
                        destination = ""
                    }
                },
                enabled = name.isNotBlank() && destination.isNotBlank(),
            ) {
                Text("Save contact")
            }
        }
        items(contacts, key = { it.name }) { contact ->
            Row(Modifier.fillMaxWidth()) {
                Column(Modifier.weight(1f)) {
                    Text(contact.name, style = MaterialTheme.typography.titleMedium)
                    Text(contact.destination, style = MaterialTheme.typography.bodySmall)
                }
                IconButton(
                    onClick = {
                        session.removeContact(contact)
                        contacts = session.contacts()
                    }
                ) {
                    Icon(Icons.Default.DeleteOutline, "Delete " + contact.name)
                }
            }
        }
    }
}

@Composable
internal fun StanBasisReview(session: StanSession, onSaved: () -> Unit) {
    val rows = session.latest?.review.orEmpty()
    LazyColumn(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        item {
            Text(
                "Save the original cost and acquisition date to update the report.",
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        items(rows, key = { it.id }) { row ->
            var usd by remember {
                mutableStateOf(row.usd?.let { String.format(Locale.US, "%.2f", it) }.orEmpty())
            }
            var date by remember { mutableStateOf(row.date) }
            val entry = basisEntry(row, usd, date)
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(row.label, style = MaterialTheme.typography.titleSmall)
                OutlinedTextField(
                    usd,
                    { usd = it },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("Original cost (USD)") },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal),
                )
                OutlinedTextField(
                    date,
                    { date = it },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("Acquired (YYYY-MM-DD)") },
                    singleLine = true,
                )
                if (entry == null && usd.isNotBlank()) {
                    Text(
                        "Enter a nonnegative USD amount and a date on or before ${row.received}.",
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    InkButton(
                        enabled = entry != null,
                        onClick = {
                            session.saveBasis(row.id, checkNotNull(entry))
                            onSaved()
                        },
                    ) {
                        Text("Save and update")
                    }
                    if (row.usd != null) {
                        TextButton(
                            onClick = {
                                session.saveBasis(row.id, null)
                                onSaved()
                            }
                        ) {
                            Text("Remove")
                        }
                    }
                }
                HorizontalDivider()
            }
        }
    }
}
