package com.stablechannels.app.ui.collateral

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.ripple
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.stablechannels.app.AppState
import com.stablechannels.app.R
import com.stablechannels.app.ui.components.DialogEdgeToEdgeEffect
import com.stablechannels.app.ui.settings.SettingsSubViewScaffold
import com.stablechannels.app.ui.settings.StablePositionView

/**
 * The small ring beside USD on Home. It opens Stable Position, which shows the percent and tier.
 */
@Composable
fun HomeCollateralBadge(appState: AppState) {
    var isOpen by rememberSaveable { mutableStateOf(false) }
    val status = rememberCollateralStatus(appState)

    if (status != null) {
        val description =
            stringResource(
                R.string.a11y_home_collateral_button,
                status.collateralPercent,
                stringResource(status.health.labelRes),
            )
        Box(
            modifier =
                Modifier.fillMaxSize()
                    .clickable(
                        interactionSource = null,
                        // Unbounded, so the press circle does not clip the touch area.
                        indication = ripple(bounded = false, radius = 17.dp),
                        onClickLabel = stringResource(R.string.a11y_home_collateral_action),
                        role = Role.Button,
                    ) {
                        isOpen = true
                    }
                    .semantics { contentDescription = description },
            contentAlignment = Alignment.Center,
        ) {
            CollateralRing(status = status, size = 24.dp, showsPercent = false)
        }
    }

    if (isOpen) {
        Dialog(
            onDismissRequest = { isOpen = false },
            properties =
                DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            DialogEdgeToEdgeEffect()
            SettingsSubViewScaffold(
                title = stringResource(R.string.title_stable_position),
                onBack = { isOpen = false },
            ) {
                StablePositionView(appState = appState)
            }
        }
    }
}
