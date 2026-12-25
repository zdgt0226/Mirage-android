package com.mirage.android

import com.mirage.android.ui.util.QrCodeGenerator
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Pure-Kotlin QR code matrix generator unit tests.
 * Uses RFC 5737 / example.com placeholders only.
 */
class QrCodeGeneratorTest {

    private fun assertFinderPatternAt(matrix: Array<BooleanArray>, top: Int, left: Int) {
        val expected = arrayOf(
            "1111111",
            "1000001",
            "1011101",
            "1011101",
            "1011101",
            "1000001",
            "1111111",
        )
        for (dr in 0 until 7) {
            for (dc in 0 until 7) {
                val wantDark = expected[dr][dc] == '1'
                assertEquals(
                    "Finder mismatch at ($top+$dr, $left+$dc)",
                    wantDark,
                    matrix[top + dr][left + dc],
                )
            }
        }
    }

    private fun assertValidQrStructure(matrix: Array<BooleanArray>, expectedVersion: Int) {
        val size = 17 + 4 * expectedVersion
        assertEquals(size, matrix.size)
        assertTrue(matrix.all { it.size == size })

        // 3 corner 7x7 finder patterns
        assertFinderPatternAt(matrix, 0, 0)
        assertFinderPatternAt(matrix, 0, size - 7)
        assertFinderPatternAt(matrix, size - 7, 0)

        // Timing patterns along row 6 and column 6 between finders
        for (i in 8 until size - 8) {
            val expectedDark = (i % 2 == 0)
            assertEquals("Horizontal timing mismatch at (6, $i)", expectedDark, matrix[6][i])
            assertEquals("Vertical timing mismatch at ($i, 6)", expectedDark, matrix[i][6])
        }

        // Dark module at (size - 8, 8)
        assertTrue("Dark module must be set", matrix[size - 8][8])

        // Separators adjacent to top-left finder must be light
        for (i in 0..7) {
            assertFalse("Top-left horizontal separator at (7, $i)", matrix[7][i])
            assertFalse("Top-left vertical separator at ($i, 7)", matrix[i][7])
        }
    }

    @Test
    fun shortAsciiProducesVersion1MatrixWithValidFinders() {
        val matrix = QrCodeGenerator.encodeMatrix("HELLO-MIRAGE")
        assertNotNull(matrix)
        assertValidQrStructure(matrix!!, expectedVersion = 1)
    }

    @Test
    fun typicalMirageUriProducesExpectedVersionMatrix() {
        val uri = "mirage://demo-pass@203.0.113.10:443?sni=cdn.example.com&pfs=1#Node-01"
        val bytes = uri.toByteArray(Charsets.UTF_8).size
        assertTrue("URI should fit Version 4 (54..78 bytes), actual=$bytes", bytes in 54..78)

        val matrix = QrCodeGenerator.encodeMatrix(uri)
        assertNotNull(matrix)
        assertValidQrStructure(matrix!!, expectedVersion = 4)
    }

    @Test
    fun utf8FragmentAndVersion10PlusSixteenBitCountAreSupported() {
        // 280+ bytes triggers Version 11 (16-bit byte count indicator + version info blocks)
        val longUri = "mirage://demo-pass@198.51.100.42:443?sni=edge.example.com&pfs=1#" +
            "节点".repeat(35) + "-tail-" + "a".repeat(40)
        val byteLen = longUri.toByteArray(Charsets.UTF_8).size
        assertTrue("Expected Version 11 range (272..321), actual=$byteLen", byteLen in 272..321)

        val matrix = QrCodeGenerator.encodeMatrix(longUri)
        assertNotNull(matrix)
        assertValidQrStructure(matrix!!, expectedVersion = 11)
    }

    @Test
    fun version12BoundarySucceedsAndOversizedOrEmptyReturnsNull() {
        assertNull(QrCodeGenerator.encodeMatrix(""))

        val maxLen = QrCodeGenerator.maxByteCapacity
        assertEquals(367, maxLen)

        val maxText = "a".repeat(maxLen)
        val maxMatrix = QrCodeGenerator.encodeMatrix(maxText)
        assertNotNull(maxMatrix)
        assertValidQrStructure(maxMatrix!!, expectedVersion = 12)

        val oversized = "a".repeat(maxLen + 1)
        assertNull(QrCodeGenerator.encodeMatrix(oversized))
    }
}
