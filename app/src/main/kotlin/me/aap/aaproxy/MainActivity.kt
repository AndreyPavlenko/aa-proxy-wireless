package me.aap.aaproxy

import android.Manifest.permission
import android.annotation.SuppressLint
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.companion.AssociationInfo
import android.companion.AssociationRequest
import android.companion.BluetoothDeviceFilter
import android.companion.CompanionDeviceManager
import android.companion.ObservingDevicePresenceRequest
import android.content.IntentSender
import android.content.pm.PackageManager
import android.os.Build.VERSION.SDK_INT
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts.RequestMultiplePermissions
import androidx.activity.result.contract.ActivityResultContracts.StartIntentSenderForResult
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val prefs by lazy { Prefs(this) }
    private val cdm by lazy { getSystemService(CompanionDeviceManager::class.java) }
    private var devices by mutableStateOf(emptyList<BluetoothDevice>())
    private var car by mutableStateOf<String?>(null)
    private var association by mutableStateOf<AssociationInfo?>(null)
    private var granted by mutableStateOf(false)
    private var micGranted by mutableStateOf(false)
    private var message by mutableStateOf("")

    private val perms = registerForActivityResult(RequestMultiplePermissions()) { refresh() }
    private val pending = registerForActivityResult(StartIntentSenderForResult()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        car = prefs.carAddress
        // Not again on recreation (rotation)
        if (savedInstanceState == null) {
            perms.launch(PERMS + if (prefs.phoneMic) arrayOf(permission.RECORD_AUDIO) else emptyArray())
        }
        setContent {
            AppTheme { Screen() }
        }
    }

    override fun onResume() {
        super.onResume()
        refresh()
    }

    @SuppressLint("MissingPermission")
    private fun refresh() {
        granted = PERMS.all { checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }
        micGranted = checkSelfPermission(permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        devices =
            if (checkSelfPermission(permission.BLUETOOTH_CONNECT) == PackageManager.PERMISSION_GRANTED) {
                getSystemService(BluetoothManager::class.java).adapter.bondedDevices.toList()
            } else {
                emptyList()
            }
        association = car?.let(::carAssociation)
    }

    private fun enableAutoStart(mac: String) {
        message = ""
        val request =
            AssociationRequest
                .Builder()
                .addDeviceFilter(BluetoothDeviceFilter.Builder().setAddress(mac).build())
                .setSingleDevice(true)
                .build()
        cdm.associate(
            request,
            mainExecutor,
            object : CompanionDeviceManager.Callback() {
                override fun onAssociationPending(sender: IntentSender) = pending.launch(IntentSenderRequest.Builder(sender).build())

                override fun onAssociationCreated(info: AssociationInfo) {
                    observe(info, true)
                    refresh()
                }

                override fun onFailure(error: CharSequence?) {
                    message = getString(R.string.auto_start_failed, error)
                }
            },
        )
    }

    private fun disableAutoStart(info: AssociationInfo) {
        observe(info, false)
        cdm.disassociate(info.id)
        refresh()
    }

    @Suppress("DEPRECATION")
    private fun observe(
        info: AssociationInfo,
        on: Boolean,
    ) {
        if (SDK_INT >= 36) {
            ObservingDevicePresenceRequest.Builder().setAssociationId(info.id).build().let {
                if (on) cdm.startObservingDevicePresence(it) else cdm.stopObservingDevicePresence(it)
            }
        } else {
            info.deviceMacAddress.toString().let {
                if (on) cdm.startObservingDevicePresence(it) else cdm.stopObservingDevicePresence(it)
            }
        }
    }

    @OptIn(ExperimentalMaterial3Api::class)
    @SuppressLint("MissingPermission")
    @Composable
    private fun Screen() {
        val ready = granted && association != null
        val carName = devices.firstOrNull { it.address == car }?.name ?: car ?: stringResource(R.string.car_unknown)
        var setupExpanded by remember(ready) { mutableStateOf(!ready) }
        var diagExpanded by remember { mutableStateOf(false) }
        var updateExpanded by remember { mutableStateOf(false) }
        var helpExpanded by remember { mutableStateOf(false) }
        val scrollBehavior = TopAppBarDefaults.pinnedScrollBehavior()

        Scaffold(
            Modifier.fillMaxSize().nestedScroll(scrollBehavior.nestedScrollConnection),
            topBar = { TopAppBar(title = { Text(stringResource(R.string.app_name)) }, scrollBehavior = scrollBehavior) },
            contentWindowInsets = WindowInsets.safeDrawing,
        ) { padding ->
            Column(
                Modifier
                    .verticalScroll(rememberScrollState())
                    .padding(padding)
                    .padding(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(20.dp),
            ) {
                if (ready) {
                    Status(carName)
                    CollapsibleSection(
                        stringResource(R.string.setup),
                        setupExpanded,
                        { setupExpanded = !setupExpanded },
                        stringResource(R.string.setup_summary, carName),
                    ) { SetupSteps() }
                } else {
                    Hint(stringResource(R.string.intro))
                    Section(stringResource(R.string.setup)) { SetupSteps() }
                    Status(null)
                }

                Section(stringResource(R.string.options)) {
                    var dpi by remember {
                        mutableStateOf(
                            prefs.dpi
                                .takeIf { it > 0 }
                                ?.toString()
                                .orEmpty(),
                        )
                    }
                    OutlinedTextField(
                        dpi,
                        { v ->
                            if (v.length <= 4 && v.all(Char::isDigit)) {
                                dpi = v
                                prefs.dpi = v.toIntOrNull() ?: 0
                            }
                        },
                        Modifier.fillMaxWidth(),
                        label = { Text(stringResource(R.string.dpi)) },
                        supportingText = { Text(stringResource(R.string.dpi_desc)) },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    )
                    Toggle(stringResource(R.string.no_tap), stringResource(R.string.no_tap_desc), prefs::noTapRestriction)
                    Toggle(stringResource(R.string.video), stringResource(R.string.video_desc), prefs::videoInMotion)
                    Toggle(stringResource(R.string.dev), stringResource(R.string.dev_desc), prefs::developerMode)
                    Toggle(stringResource(R.string.keep_screen), stringResource(R.string.keep_screen_desc), prefs::keepScreen)
                    Toggle(stringResource(R.string.leave_to_map), stringResource(R.string.leave_to_map_desc), prefs::leaveToMap)
                    Toggle(stringResource(R.string.phone_mic), stringResource(R.string.phone_mic_desc), prefs::phoneMic) {
                        if (prefs.phoneMic && !micGranted) perms.launch(arrayOf(permission.RECORD_AUDIO))
                    }
                    if (prefs.phoneMic && !micGranted) {
                        FilledTonalButton({ perms.launch(arrayOf(permission.RECORD_AUDIO)) }) {
                            Text(stringResource(R.string.phone_mic_perm))
                        }
                    }
                    Hint(stringResource(R.string.changes_hint))
                }

                CollapsibleSection(
                    stringResource(R.string.diag),
                    diagExpanded,
                    { diagExpanded = !diagExpanded },
                ) {
                    Toggle(stringResource(R.string.diag_toggle), stringResource(R.string.diag_desc), prefs::diag) {
                        lifecycleScope.launch(Dispatchers.IO) { Diag.update(applicationContext) }
                    }
                    Hint(stringResource(R.string.diag_bt))
                    var target by remember { mutableStateOf(prefs.testHeadUnit) }
                    OutlinedTextField(
                        target,
                        { v ->
                            target = v.trim()
                            prefs.testHeadUnit = target
                        },
                        Modifier.fillMaxWidth(),
                        label = { Text(stringResource(R.string.test_hu)) },
                        supportingText = { Text(stringResource(R.string.test_hu_desc)) },
                        singleLine = true,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        FilledTonalButton({ ProxyService.startTest(applicationContext, target) }) {
                            Text(stringResource(R.string.test_start))
                        }
                        OutlinedButton({ ProxyService.stop(applicationContext) }) { Text(stringResource(R.string.test_stop)) }
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        FilledTonalButton({ Diag.shareReport(this@MainActivity) }) { Text(stringResource(R.string.share)) }
                        OutlinedButton(
                            { lifecycleScope.launch(Dispatchers.IO) { Diag.clearLogs(applicationContext) } },
                        ) { Text(stringResource(R.string.clear)) }
                    }
                }

                val ctx = applicationContext
                val updateStatus by Updater.status.collectAsState()
                val release by Updater.release.collectAsState()
                val version = remember { Updater.version(ctx) }
                val updateSummary =
                    release?.let { stringResource(R.string.update_available, it.version) }
                        ?: updateStatus.ifEmpty { stringResource(R.string.update_version, version) }
                CollapsibleSection(
                    stringResource(R.string.update),
                    updateExpanded || release != null,
                    { updateExpanded = !updateExpanded },
                    updateSummary,
                ) {
                    Hint(stringResource(R.string.update_version, version))
                    Toggle(stringResource(R.string.update_auto), stringResource(R.string.update_auto_desc), prefs::autoUpdate) {
                        Updater.schedule(ctx, prefs.autoUpdate)
                    }
                    if (updateStatus.isNotEmpty()) {
                        Text(
                            updateStatus,
                            Modifier.semantics {
                                liveRegion = LiveRegionMode.Polite
                            },
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    FilledTonalButton({ lifecycleScope.launch(Dispatchers.IO) { Updater.run(ctx, release != null) } }) {
                        Text(release?.let { stringResource(R.string.update_install, it.version) } ?: stringResource(R.string.update_check))
                    }
                }

                CollapsibleSection(
                    stringResource(R.string.help),
                    helpExpanded,
                    { helpExpanded = !helpExpanded },
                ) {
                    listOf(
                        R.string.tip_bt,
                        R.string.tip_accept,
                        R.string.tip_wireless,
                        R.string.tip_hus,
                    ).forEach { Hint(stringResource(it)) }
                }
            }
        }
    }

    @SuppressLint("MissingPermission")
    @Composable
    private fun ColumnScope.SetupSteps() {
        Step(1, stringResource(R.string.perms_title), stringResource(R.string.perms_desc), granted) {
            if (!granted) FilledTonalButton({ perms.launch(PERMS) }) { Text(stringResource(R.string.perms_grant)) }
        }
        Step(2, stringResource(R.string.car_title), stringResource(R.string.car_desc), devices.any { it.address == car }) {
            if (granted && devices.isEmpty()) Hint(stringResource(R.string.car_none))
            Column(Modifier.selectableGroup()) {
                devices.forEach { d ->
                    val selected = d.address == car
                    Row(
                        Modifier.fillMaxWidth().heightIn(min = 48.dp).selectable(selected, role = Role.RadioButton) {
                            // Only the selected car's auto-start is shown, so the old one could not be disabled later
                            if (!selected) association?.let(::disableAutoStart)
                            car = d.address
                            prefs.carAddress = d.address
                            refresh()
                        },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        RadioButton(selected, null)
                        Column(Modifier.padding(start = 12.dp)) {
                            Text(d.name ?: stringResource(R.string.car_unknown), style = MaterialTheme.typography.bodyLarge)
                            Hint(d.address)
                        }
                    }
                }
            }
        }
        Step(3, stringResource(R.string.auto_title), stringResource(R.string.auto_desc), association != null) {
            car?.let { mac ->
                association?.let {
                    Hint(stringResource(R.string.auto_on))
                    OutlinedButton({ disableAutoStart(it) }) { Text(stringResource(R.string.auto_disable)) }
                } ?: FilledTonalButton({ enableAutoStart(mac) }) { Text(stringResource(R.string.auto_enable)) }
            }
        }
    }

    @Composable
    private fun Status(carName: String?) {
        val running by ProxyService.running.collectAsState()
        val status by ProxyService.status.collectAsState()
        val c = MaterialTheme.colorScheme
        Card(
            Modifier.fillMaxWidth(),
            colors =
                CardDefaults.cardColors(
                    if (running) c.primaryContainer else c.surfaceContainerHigh,
                    if (running) c.onPrimaryContainer else c.onSurface,
                ),
        ) {
            Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        stringResource(if (running) R.string.status_running else R.string.status_stopped),
                        style = MaterialTheme.typography.titleLarge,
                    )
                    if (carName != null) {
                        Text(
                            carName,
                            color = if (running) c.onPrimaryContainer else c.onSurfaceVariant,
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }
                Text(status, Modifier.semantics { liveRegion = LiveRegionMode.Polite }, style = MaterialTheme.typography.bodyLarge)
                if (message.isNotEmpty()) Text(message, color = c.error, style = MaterialTheme.typography.bodyMedium)
                Button(
                    { if (running) ProxyService.stop(this@MainActivity) else ProxyService.start(this@MainActivity) },
                    Modifier.fillMaxWidth(),
                    running || association != null,
                ) {
                    Text(stringResource(if (running) R.string.stop else R.string.start))
                }
                if (!running && association == null) Text(stringResource(R.string.start_hint), style = MaterialTheme.typography.bodyMedium)
            }
        }
    }

    private companion object {
        val PERMS =
            arrayOf(permission.BLUETOOTH_CONNECT, permission.NEARBY_WIFI_DEVICES, permission.POST_NOTIFICATIONS) +
                if (SDK_INT >= 37) arrayOf(permission.ACCESS_LOCAL_NETWORK) else emptyArray()
    }
}
