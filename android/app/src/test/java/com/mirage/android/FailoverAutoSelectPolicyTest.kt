package com.mirage.android

import com.mirage.android.CoreService.FailoverControl
import com.mirage.android.core.ConfigBackup
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 自动优选开关与内核故障切换策略联动单测（纯 JVM）。
 */
class FailoverAutoSelectPolicyTest {

    @Test
    fun disabledAutoSelectAlwaysForcesStayMode() {
        assertEquals(FailoverControl.MODE_STAY, FailoverControl.effectiveFailoverMode(false, "best"))
        assertEquals(FailoverControl.MODE_STAY, FailoverControl.effectiveFailoverMode(false, "next"))
        assertEquals(FailoverControl.MODE_STAY, FailoverControl.effectiveFailoverMode(false, "stay"))
        assertEquals(FailoverControl.MODE_STAY, FailoverControl.effectiveFailoverMode(false, ""))
    }

    @Test
    fun enabledAutoSelectRestoresActiveSwitchMode() {
        assertEquals(FailoverControl.MODE_BEST, FailoverControl.effectiveFailoverMode(true, "best"))
        assertEquals(FailoverControl.MODE_BEST, FailoverControl.effectiveFailoverMode(true, "stay"))
        assertEquals(FailoverControl.MODE_BEST, FailoverControl.effectiveFailoverMode(true, ""))
        assertEquals(FailoverControl.MODE_NEXT, FailoverControl.effectiveFailoverMode(true, "next"))
    }

    @Test
    fun policyJsonSerializesStayModeAndKeepReconnectFlag() {
        val json = FailoverControl.policyJson(
            mode = FailoverControl.MODE_STAY,
            intervalSec = 15,
            autoReconnect = true,
        )
        val obj = JSONObject(json)
        assertEquals("stay", obj.getString(FailoverControl.KEY_MODE))
        assertEquals(15, obj.getInt(FailoverControl.KEY_INTERVAL_SEC))
        assertEquals(0, obj.getInt(FailoverControl.KEY_BACKOFF_SEC))
        assertEquals(FailoverControl.RESTART_DELAY_MS, obj.getInt(FailoverControl.KEY_RESTART_DELAY_MS))
        assertTrue(obj.getBoolean(FailoverControl.KEY_ENABLED))
    }

    @Test
    fun configBackupRoundtripsAutoSelectFlagAndKeepsLegacyCompatibility() {
        val exportedFalse = ConfigBackup.exportToJson(
            ConfigBackup.BackupData(
                nodes = emptyList(),
                rules = emptyList(),
                autoSelect = false,
                failoverMode = FailoverControl.MODE_STAY,
            )
        )
        val parsedFalse = ConfigBackup.parseBackupJson(exportedFalse)
        assertEquals(false, parsedFalse.autoSelect)
        assertEquals(FailoverControl.MODE_STAY, parsedFalse.failoverMode)

        val exportedTrue = ConfigBackup.exportToJson(
            ConfigBackup.BackupData(
                nodes = emptyList(),
                rules = emptyList(),
                autoSelect = true,
                failoverMode = FailoverControl.MODE_BEST,
            )
        )
        val parsedTrue = ConfigBackup.parseBackupJson(exportedTrue)
        assertEquals(true, parsedTrue.autoSelect)
        assertEquals(FailoverControl.MODE_BEST, parsedTrue.failoverMode)

        // 旧版备份不含 auto_select 字段时解析为 null，不覆写本地状态
        val legacy = ConfigBackup.parseBackupJson("""{"version":2,"nodes":[],"rules":[]}""")
        assertNull(legacy.autoSelect)
        assertFalse(legacy.nodes.isNotEmpty())
    }
}
