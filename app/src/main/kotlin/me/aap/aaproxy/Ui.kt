package me.aap.aaproxy

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.unit.dp
import kotlin.reflect.KMutableProperty0

@Composable
fun AppTheme(content: @Composable () -> Unit) {
    val ctx = LocalContext.current
    MaterialTheme(if (isSystemInDarkTheme()) dynamicDarkColorScheme(ctx) else dynamicLightColorScheme(ctx), content = content)
}

@Composable
fun Section(
    title: String,
    content: @Composable ColumnScope.() -> Unit,
) = Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
    Text(
        title,
        Modifier.padding(horizontal = 4.dp).semantics { heading() },
        MaterialTheme.colorScheme.primary,
        style = MaterialTheme.typography.titleMedium,
    )
    OutlinedCard(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(16.dp), content = content)
    }
}

@Composable
fun CollapsibleSection(
    title: String,
    expanded: Boolean,
    onToggle: () -> Unit,
    summary: String? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val state = stringResource(if (expanded) R.string.section_expanded else R.string.section_collapsed)
    val rotation by animateFloatAsState(if (expanded) 180f else 0f, label = "expand")
    OutlinedCard(Modifier.fillMaxWidth()) {
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = 56.dp)
                .clickable(onClick = onToggle)
                .semantics {
                    heading()
                    stateDescription = state
                }.padding(16.dp),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(title, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleMedium)
                if (!expanded && !summary.isNullOrEmpty()) Hint(summary)
            }
            Icon(
                painterResource(R.drawable.ic_expand),
                null,
                Modifier.size(24.dp).rotate(rotation),
                MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        AnimatedVisibility(expanded) {
            Column(
                Modifier.padding(start = 16.dp, end = 16.dp, bottom = 16.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
                content = content,
            )
        }
    }
}

@Composable
fun Step(
    n: Int,
    title: String,
    desc: String,
    done: Boolean,
    content: @Composable ColumnScope.() -> Unit,
) {
    val state = stringResource(if (done) R.string.step_done else R.string.step_pending)
    Row(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
        val c = MaterialTheme.colorScheme
        Box(
            Modifier.size(32.dp).background(if (done) c.primary else c.surfaceVariant, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            if (done) {
                Icon(painterResource(R.drawable.ic_check), null, Modifier.size(20.dp), c.onPrimary)
            } else {
                Text("$n", color = c.onSurfaceVariant, style = MaterialTheme.typography.labelLarge)
            }
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                title,
                Modifier.semantics {
                    heading()
                    stateDescription = state
                },
                style = MaterialTheme.typography.titleSmall,
            )
            Hint(desc)
            content()
        }
    }
}

@Composable
fun Toggle(
    title: String,
    desc: String,
    pref: KMutableProperty0<Boolean>,
    onChange: () -> Unit = {},
) {
    var on by remember { mutableStateOf(pref.get()) }
    Row(
        Modifier.fillMaxWidth().heightIn(min = 48.dp).toggleable(on, role = Role.Switch) {
            on = it
            pref.set(it)
            onChange()
        },
        horizontalArrangement = Arrangement.spacedBy(16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Hint(desc)
        }
        Switch(on, null)
    }
}

@Composable
fun Hint(text: String) = Text(text, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)
