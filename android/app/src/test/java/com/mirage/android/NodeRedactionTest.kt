package com.mirage.android

import com.mirage.android.core.LogExporter
import com.mirage.android.core.NodeStore
import com.mirage.android.data.model.Node
import org.json.JSONArray
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 节点 URI 的日志脱敏契约。
 *
 * 这条**必须**有单测：失败形态是静默的凭据泄露。`core.log` 可被用户导出分享，
 * 一旦脱敏退化成前缀截断，口令会原样写进去而没有任何报错或告警。
 * 2026-11-09 审计时外壳两处 + 内核一处都是 `uri.take(24/30) + "..."`，
 * 而 `mirage://` 本身就占 9 个字符 —— 截 30 等于露出口令的前 21 个字符。
 */
class NodeRedactionTest {

    /** 测试用口令：RFC 文档保留域名 + 明显假值，不是任何真实凭据（AGENTS §4）。 */
    private val scheme = "mirage://"
    private val pw = "SuperSecretPassword123456789"
    private val uri = "mirage://$pw@203.0.113.7:8443?sni=example.com"

    @Test
    fun `脱敏结果只保留 host 与 port`() {
        assertEquals("mirage://***@203.0.113.7:8443", Node.redact(uri))
    }

    @Test
    fun `脱敏结果不含口令的任何片段`() {
        val out = Node.redact(uri)
        assertFalse("脱敏后仍含完整口令", out.contains(pw))
        // 前缀截断的典型泄露长度: 截 24 字符露 15 位, 截 30 字符露 21 位。
        // 逐段检查, 挡住「换个截断长度」这类退化。
        for (n in 1..pw.length) {
            assertFalse("脱敏后含口令前 $n 个字符", out.contains(pw.take(n)))
        }
    }

    @Test
    fun `IPv6 字面量也只保留 host 与 port`() {
        val v6 = "mirage://$pw@[2001:db8::1]:443?sni=example.com"
        val out = Node.redact(v6)
        assertFalse(out.contains(pw))
        // 方括号保留: IPv6 字面量去掉括号后 host 与 port 的冒号无法区分。
        assertEquals("mirage://***@[2001:db8::1]:443", out)
    }

    @Test
    fun `无法解析时不回落到打印原文`() {
        // 畸形输入原样打出去比合法 URI 风险更大, 必须给不含原文的占位。
        val bad = "not-a-mirage-uri-$pw"
        val out = Node.redact(bad)
        assertFalse("无法解析时泄露了原文", out.contains(pw))
    }

    @Test
    fun `剥离锚点且校验端口与主机合法性`() {
        val withFrag = "mirage://$pw@203.0.113.7:8443?sni=example.com#SecretTag-$pw"
        assertEquals("mirage://***@203.0.113.7:8443", Node.redact(withFrag))

        // 密码内含 @ 与 : 但缺少真实 @host:port 时，不得将密码后半段当成 host:port 输出
        // (用 scheme 拼接构造畸形测试串，避免静态扫描器将畸形字面量当作真实端点)
        val malformedInPwd = scheme + "user@secret:pass"
        val unparsable = scheme + "<unparsable>"
        assertEquals(unparsable, Node.redact(malformedInPwd))
        assertEquals(unparsable, Node.redact(scheme + "$pw@:443"))
        assertEquals(unparsable, Node.redact("mirage://$pw@203.0.113.7:0"))
        assertEquals(unparsable, Node.redact("mirage://$pw@203.0.113.7:70000"))
        assertEquals(unparsable, Node.redact(scheme + "$pw@[]:443"))
    }

    @Test
    fun `defaultName 支持 IPv6 且畸形输入不泄露密码`() {
        assertEquals("203.0.113.7", Node.defaultName(uri))
        assertEquals(
            "2001:db8::1",
            Node.defaultName("mirage://$pw@[2001:db8::1]:443?sni=example.com")
        )
        assertEquals(
            "203.0.113.7",
            Node.defaultName(scheme + "p@ss@203.0.113.7:443?sni=example.com")
        )
        assertEquals("", Node.defaultName(scheme + pw))
    }

    @Test
    fun `percentDecode 支持 UTF-8 多字节序列且非法转义不吞字符`() {
        assertEquals("中文", Node.percentDecode("%E4%B8%AD%E6%96%87"))
        assertEquals("a%ZZb", Node.percentDecode("a%ZZb"))
        assertEquals("100%4", Node.percentDecode("100%4"))
        val raw = "p@ss:w/rd#中文?100%"
        assertEquals(raw, Node.percentDecode(Node.percentEncode(raw)))
    }

    @Test
    fun `defaultName 优先提取并百分号解码 fragment 且 sni 不含 fragment`() {
        val testUri = "mirage://pw@192.0.2.1:8443?sni=example.com#My%20Node"
        assertEquals("My Node", Node.defaultName(testUri))
        assertEquals("example.com", Node(testUri).sni)
    }

    @Test
    fun `pfs 参数解析大小写不敏感且剥离 fragment`() {
        fun nodeWith(pfsParam: String) =
            Node("mirage://$pw@203.0.113.7:8443?sni=example.com&$pfsParam")
        assertTrue(nodeWith("pfs=1").pfs)
        assertTrue(nodeWith("pfs=true").pfs)
        assertTrue(nodeWith("pfs=TRUE").pfs)
        assertTrue(nodeWith("pfs=Yes").pfs)
        assertTrue(nodeWith("pfs=on").pfs)
        assertFalse(nodeWith("pfs=0").pfs)
        assertFalse(nodeWith("pfs=false").pfs)
        assertFalse(nodeWith("pfs=off").pfs)
        // 缺省 pfs 参数时视为未启用
        assertFalse(Node("mirage://$pw@203.0.113.7:8443?sni=example.com").pfs)
        // 带 #fragment 时须先剥锚点再解析 query
        assertTrue(Node("mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=1#MyTag").pfs)
        assertFalse(Node("mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=0#MyTag").pfs)
        // fragment 里的 pfs= 不是 query 参数, 不得误判为启用
        assertFalse(Node("mirage://$pw@203.0.113.7:8443?sni=example.com#pfs=1").pfs)
    }

    @Test
    fun `hasExplicitPfsParam 只认 query 里的显式 pfs 参数且大小写不敏感`() {
        assertTrue(Node.hasExplicitPfsParam("mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=1"))
        assertTrue(Node.hasExplicitPfsParam("mirage://$pw@203.0.113.7:8443?sni=example.com&PFS=0"))
        assertFalse(Node.hasExplicitPfsParam("mirage://$pw@203.0.113.7:8443?sni=example.com"))
        // fragment 里的不算
        assertFalse(Node.hasExplicitPfsParam("mirage://$pw@203.0.113.7:8443?sni=example.com#pfs=1"))
    }

    @Test
    fun `uriOf 在 pfs 开关开启时追加参数 缺省不追加`() {
        val base = Node.uriOf("203.0.113.7", "8443", pw, "example.com")
        assertEquals("mirage://$pw@203.0.113.7:8443?sni=example.com", base)
        assertFalse(Node.hasExplicitPfsParam(base))
        assertFalse(Node(base).pfs)

        val withPfs = Node.uriOf("203.0.113.7", "8443", pw, "example.com", pfs = true)
        assertEquals("mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=1", withPfs)
        assertTrue(Node.hasExplicitPfsParam(withPfs))
        assertTrue(Node(withPfs).pfs)
    }

    @Test
    fun `withPfs 开关 pfs 并保留其余参数与 fragment`() {
        val uri = "mirage://$pw@203.0.113.7:8443?sni=example.com&pool_size=8#MyTag"

        val on = Node.withPfs(uri, true)
        assertEquals("mirage://$pw@203.0.113.7:8443?sni=example.com&pool_size=8&pfs=1#MyTag", on)
        assertTrue(Node(on).pfs)

        // 关闭时移除已有 pfs= 参数, 还原为原 URI
        val off = Node.withPfs(on, false)
        assertEquals(uri, off)
        assertFalse(Node(off).pfs)
        assertFalse(Node.hasExplicitPfsParam(off))

        // 无 query 时: 开启需补 `?`, 关闭不得引入 `?`
        val noQuery = "mirage://$pw@192.0.2.1:443#T"
        assertEquals("mirage://$pw@192.0.2.1:443?pfs=1#T", Node.withPfs(noQuery, true))
        assertEquals(noQuery, Node.withPfs(noQuery, false))

        // 已有的 pfs=0 先移除再按开关重加 (参数位置不影响结果)
        val legacy = "mirage://$pw@203.0.113.7:8443?pfs=0&sni=example.com"
        assertEquals("mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=1", Node.withPfs(legacy, true))
        assertEquals("mirage://$pw@203.0.113.7:8443?sni=example.com", Node.withPfs(legacy, false))
    }

    @Test
    fun `带 pfs 参数的 URI 脱敏仍不泄露口令`() {
        val withPfsUri = "mirage://$pw@203.0.113.7:8443?sni=example.com&pfs=1"
        val out = Node.redact(withPfsUri)
        assertEquals("mirage://***@203.0.113.7:8443", out)
        assertFalse(out.contains(pw))
        for (n in 1..pw.length) {
            assertFalse("脱敏后含口令前 $n 个字符", out.contains(pw.take(n)))
        }
        // pfs 开关不改变脱敏结果
        assertEquals(Node.redact(uri), Node.redact(Node.withPfs(uri, true)))
    }

    @Test
    fun `密码含字面井号与问号时属性解析不截断`() {
        // [ANDROID-12] 密码内含字面 '#' 与 '?': 必须以最后一个 '@' 拆凭据, 再在
        // host 段内拆 fragment/query —— 旧实现按首个 '#'/'?' 拆会把密码截断、
        // 并把 host 段误判掉。畸形字面量用 scheme 拼接防静态扫描误报。
        val tricky = scheme + "p#ss?x@203.0.113.7:443?sni=example.com&pfs=1#Tag"
        val node = Node(tricky)
        assertEquals("p#ss?x", node.password)
        assertEquals("203.0.113.7", node.server)
        assertEquals("443", node.port)
        assertEquals("example.com", node.sni)
        assertTrue(node.pfs)

        // 密码同时含字面 '@': 仍以最后一个 '@' 为凭据边界
        val atInPwd = scheme + "p#ss?x@y@203.0.113.7:8443?sni=example.com"
        val node2 = Node(atInPwd)
        assertEquals("p#ss?x@y", node2.password)
        assertEquals("203.0.113.7", node2.server)
        assertEquals("8443", node2.port)
        assertEquals("example.com", node2.sni)
    }

    @Test
    fun `withPfs 对密码含井号与问号的 URI 只在真实 query 段操作`() {
        val tricky = scheme + "p#ss?x@203.0.113.7:443?sni=example.com&pfs=0#Tag"

        val on = Node.withPfs(tricky, true)
        assertEquals(scheme + "p#ss?x@203.0.113.7:443?sni=example.com&pfs=1#Tag", on)
        assertTrue(Node(on).pfs)
        assertEquals("p#ss?x", Node(on).password)
        assertEquals("203.0.113.7", Node(on).server)

        // 关闭时移除 pfs 参数, 凭据与 fragment 原样保留
        val off = Node.withPfs(on, false)
        assertEquals(scheme + "p#ss?x@203.0.113.7:443?sni=example.com#Tag", off)
        assertFalse(Node(off).pfs)
        assertFalse(Node.hasExplicitPfsParam(off))
    }

    @Test
    fun `uriOf 已带方括号的 IPv6 不产生双括号且非法端口回退 443`() {
        // [ANDROID-12] 用户输入已带方括号: 先剥再补, 不得生成 [[...]] 双括号
        assertEquals(
            scheme + "$pw@[2001:db8::1]:443?sni=example.com",
            Node.uriOf("[2001:db8::1]", "443", pw, "example.com")
        )
        // 裸 IPv6 仍正常补括号
        assertEquals(
            scheme + "$pw@[2001:db8::1]:8443?sni=example.com",
            Node.uriOf("2001:db8::1", "8443", pw, "example.com")
        )
        // 回环: 生成结果能被解析回 host:port
        val rt = Node.uriOf("[2001:db8::1]", "443", pw, "example.com")
        assertEquals("2001:db8::1", Node(rt).server)
        assertEquals("443", Node(rt).port)

        // 非法端口 (非数字/0/越界/负数/空) 一律回退 443
        val v4 = scheme + "$pw@203.0.113.7:"
        val expected = v4 + "443?sni=example.com"
        assertEquals(expected, Node.uriOf("203.0.113.7", "notaport", pw, "example.com"))
        assertEquals(expected, Node.uriOf("203.0.113.7", "0", pw, "example.com"))
        assertEquals(expected, Node.uriOf("203.0.113.7", "70000", pw, "example.com"))
        assertEquals(expected, Node.uriOf("203.0.113.7", "-1", pw, "example.com"))
        assertEquals(expected, Node.uriOf("203.0.113.7", "", pw, "example.com"))
    }

    @Test
    fun `nextSelectedAfterRemoval 删除节点后选中下标联动修正`() {
        // [ANDROID-11] 纯函数契约: 删前方递减 / 删末尾钳位 / 删空返 -1 / 删后方不变
        // 删选中节点之前 (选中 2, 删 0, 剩 2 个): 递减为 1
        assertEquals(1, NodeStore.nextSelectedAfterRemoval(0, 2, 2))
        // 删选中节点之前紧邻位 (选中 2, 删 1, 剩 2 个): 递减为 1
        assertEquals(1, NodeStore.nextSelectedAfterRemoval(1, 2, 2))
        // 删末尾导致选中越界 (选中 2, 删 2, 剩 2 个): 钳位为最后一个
        assertEquals(1, NodeStore.nextSelectedAfterRemoval(2, 2, 2))
        // 删空: 返 -1 而不是 0
        assertEquals(-1, NodeStore.nextSelectedAfterRemoval(0, 0, 0))
        // 删选中节点之后 (选中 0, 删 2, 剩 2 个): 不变
        assertEquals(0, NodeStore.nextSelectedAfterRemoval(2, 0, 2))
        // 未选中 (-1) 保持不变
        assertEquals(-1, NodeStore.nextSelectedAfterRemoval(1, -1, 2))
        // 删选中节点本身 (选中 1, 删 1, 剩 2 个): 位置保持, 指向原后一个节点
        assertEquals(1, NodeStore.nextSelectedAfterRemoval(1, 1, 2))
    }
}

/**
 * 诊断包全链路脱敏契约 (LogExporter) —— [ANDROID-02] / [ANDROID-03]。
 *
 * 失败形态同样是**静默泄露**: 诊断 zip 可被用户导出分享, 一旦脱敏在解析异常时
 * 退化成 fail-open (回吐原文), active_connections.json / rule_hits.json 里的
 * 浏览域名与 IPv6 后半地址会原样写进包里而没有任何报错。
 * 测试地址一律使用 RFC 5737/3849 文档保留段与保留域名 (AGENTS §4)。
 */
class LogExporterRedactionTest {

    /** 测试用口令: 明显假值, 不是任何真实凭据 (AGENTS §4)。 */
    private val pw = "SuperSecretPassword123456789"

    // ── maskHost / maskTarget 基础掩码 ──

    @Test
    fun `maskHost 掩码 IPv6 字面量只留首段`() {
        assertEquals("2001:****", LogExporter.maskHost("2001:db8::1"))
        assertEquals("[2001:****]", LogExporter.maskHost("[2001:db8::1]"))
        assertEquals("203.0.*.*", LogExporter.maskHost("203.0.113.7"))
        assertEquals("e*****e.com", LogExporter.maskHost("example.com"))
        // host:port 复合串不得被误判成 IPv6 (否则整个域名会被当作「首段」放行)
        assertEquals("e*****e.com:443", LogExporter.maskHost("example.com:443"))
    }

    @Test
    fun `maskTarget 覆盖方括号与裸 IPv6 带端口形态`() {
        assertEquals("[2001:****]:443", LogExporter.maskTarget("[2001:db8::1]:443"))
        assertEquals("[2001:****]", LogExporter.maskTarget("[2001:db8::1]"))
        // Rust format!("{}:{}", ip, port) 拼出的裸 IPv6+端口
        assertEquals("2001:****:443", LogExporter.maskTarget("2001:db8::1:443"))
        // 无端口的裸 IPv6 走 maskHost
        assertEquals("2001:****", LogExporter.maskTarget("2001:db8::1"))
        // 常规形态保持兼容
        assertEquals("e*****e.com:443", LogExporter.maskTarget("example.com:443"))
        assertEquals("203.0.*.*:443", LogExporter.maskTarget("203.0.113.7:443"))
        assertEquals("e*****e.com", LogExporter.maskTarget("example.com"))
    }

    // ── sanitizeRuleHitsJson: 内核 get_rule_hits() 现行返回 JSON 数组 ──

    @Test
    fun `rule hits 数组格式掩码 pattern 域名与 IP`() {
        val input = """[
            {"kind":"DOMAIN-SUFFIX","pattern":"example.com","action":"proxy","hits":7},
            {"kind":"IP-CIDR","pattern":"203.0.113.0/24","action":"direct","hits":3},
            {"kind":"IP-CIDR6","pattern":"2001:db8::/32","action":"proxy","hits":1}
        ]""".trimIndent()
        val out = LogExporter.sanitizeRuleHitsJson(input)
        // 域名与地址后段不得出现
        assertFalse(out.contains("example.com"))
        assertFalse(out.contains("113.0"))
        assertFalse(out.contains("db8"))
        // 结构与其余字段保留
        val arr = JSONArray(out)
        assertEquals(3, arr.length())
        assertEquals("DOMAIN-SUFFIX", arr.getJSONObject(0).getString("kind"))
        assertEquals("proxy", arr.getJSONObject(0).getString("action"))
        assertEquals(7, arr.getJSONObject(0).getInt("hits"))
        // IPv4 CIDR 保留前两段与前缀长度
        assertEquals("203.0.*.*/24", arr.getJSONObject(1).getString("pattern"))
        // IPv6 CIDR 只留首段
        assertEquals("2001:****", arr.getJSONObject(2).getString("pattern"))
    }

    @Test
    fun `rule hits 兼容旧对象格式并对 key 掩码`() {
        val out = LogExporter.sanitizeRuleHitsJson("""{"example.com":5,"2001:db8::1:443":2}""")
        assertFalse(out.contains("example.com"))
        assertFalse(out.contains("db8"))
    }

    @Test
    fun `rule hits 畸形输入 fail-closed 不回吐原文`() {
        // 旧实现解析失败时 .getOrDefault(jsonStr) 回吐原文, 等同泄露访问域名
        val out = LogExporter.sanitizeRuleHitsJson("not-json-keep-me.example.org")
        assertEquals("""[{"error":"redaction_failed"}]""", out)
        assertFalse(out.contains("example"))
        assertFalse(out.contains("keep-me"))
    }

    // ── sanitizeConnectionsJson ──

    @Test
    fun `connections json 掩码 IPv6 target 的方括号与裸拼接形态`() {
        val input = """[
            {"id":1,"target":"[2001:db8::1]:443"},
            {"id":2,"target":"2001:db8::1:443"},
            {"id":3,"target":"example.com:443"}
        ]""".trimIndent()
        val out = LogExporter.sanitizeConnectionsJson(input)
        assertFalse("IPv6 后段泄露", out.contains("db8"))
        assertFalse(out.contains("example.com"))
        assertTrue(out.contains("[2001:****]:443"))
        assertTrue(out.contains("2001:****:443"))
        // 非敏感字段保留
        val arr = JSONArray(out)
        assertEquals(1, arr.getJSONObject(0).getInt("id"))
    }

    @Test
    fun `connections json 畸形输入 fail-closed 不回吐原文`() {
        val out = LogExporter.sanitizeConnectionsJson("[broken-2001:db8::1")
        assertEquals("""[{"error":"redaction_failed"}]""", out)
        assertFalse(out.contains("db8"))
    }

    // ── LogExporter.sanitize: mirage:// URI 结构化脱敏 ──

    @Test
    fun `sanitize 掩码密码含冒号与 @ 的 URI`() {
        // 密码 u:pa@ss 内含字面 : 与 @: 必须按最后一个 @ 拆分, 不得把密码后半段当 host。
        // 用 scheme 拼接构造测试串, 避免静态扫描器将畸形字面量当作真实端点 (与上方 Node 测试同约定)。
        val scheme = "mirage://"
        val uriWithSpecialPwd = scheme + "u:pa@ss@203.0.113.7:8443?sni=example.com"
        val out = LogExporter.sanitize("connect $uriWithSpecialPwd end")
        assertFalse(out.contains("pa@ss"))
        assertFalse(out.contains("u:pa"))
        assertFalse(out.contains("203.0.113.7"))
        assertFalse(out.contains("113.7"))
        assertFalse(out.contains("example.com"))
        assertTrue(out.contains("mirage://***@"))
    }

    @Test
    fun `sanitize 掩码 IPv6 URI 并丢弃 fragment 敏感段`() {
        val v6 = "mirage://$pw@[2001:db8::1]:443?sni=example.com#SecretTag-$pw"
        val out = LogExporter.sanitize(v6)
        assertFalse(out.contains(pw))
        assertFalse(out.contains("db8"))
        assertFalse(out.contains("SecretTag"))
        assertFalse(out.contains("example.com"))
        assertTrue(out.contains("[2001:****]:***"))
        for (n in 1..pw.length) {
            assertFalse("脱敏后含口令前 $n 个字符", out.contains(pw.take(n)))
        }
    }

    @Test
    fun `sanitize 无凭据 URI 也掩码主机与 SNI`() {
        val out = LogExporter.sanitize("mirage://203.0.113.7:443?sni=example.com")
        assertFalse(out.contains("203.0.113.7"))
        assertFalse(out.contains("example.com"))
        assertTrue(out.contains("mirage://203.0.*.*:***"))
    }

    @Test
    fun `sanitize 掩码密码含字面井号且不泄露密码尾段与 fragment`() {
        val scheme = "mirage://"
        val uriWithHashPwd = scheme + "SuperSecret#Tail@203.0.113.7:443?sni=example.com#FragSecret"
        val out = LogExporter.sanitize("dial $uriWithHashPwd ok")
        assertFalse("泄露密码前半段", out.contains("SuperSecret"))
        assertFalse("泄露密码井号后半段", out.contains("Tail"))
        assertFalse("泄露 fragment", out.contains("FragSecret"))
        assertFalse("泄露完整 IP", out.contains("203.0.113.7"))
        assertFalse("泄露端口", out.contains(":443"))
        assertFalse("泄露 SNI", out.contains("example.com"))
        assertTrue("缺少脱敏后 URI", out.contains(scheme + "***@203.0.*.*:***"))
    }

    @Test
    fun `sanitize URI 解析不出合法 host 时 fail-closed`() {
        // 畸形 authority (空 host / 空方括号 / 缺 host): 绝不把原文留进日志。
        // 同样用 scheme 拼接, 避免静态扫描器误判。
        val scheme = "mirage://"
        val cases = listOf(
            scheme + "$pw@:443",
            scheme + "$pw@[]:443",
            scheme + "$pw@",
        )
        for (bad in cases) {
            val out = LogExporter.sanitize("connect $bad now")
            assertTrue("缺少 fail-closed 占位: $out", out.contains("mirage://<redacted>"))
            assertFalse("泄露了原文口令", out.contains(pw))
            assertFalse("泄露了原文端口段", out.contains(":443"))
        }
    }
}
