package com.mirage.android.ui.util

import android.graphics.Bitmap
import android.graphics.Color
import kotlin.math.abs

/**
 * Pure-Kotlin ISO/IEC 18004 QR Code encoder (Byte mode, Error Correction Level L, Versions 1..12).
 *
 * Zero third-party dependencies. [encodeMatrix] is pure JVM and testable without Android Bitmap.
 */
object QrCodeGenerator {

    private data class VersionSpec(
        val version: Int,
        val ecCodewordsPerBlock: Int,
        val group1Blocks: Int,
        val group1DataCodewords: Int,
        val group2Blocks: Int = 0,
        val group2DataCodewords: Int = 0,
    ) {
        val size: Int get() = 17 + 4 * version
        val totalDataCodewords: Int get() = group1Blocks * group1DataCodewords + group2Blocks * group2DataCodewords
        val charCountBits: Int get() = if (version <= 9) 8 else 16
        val maxByteCapacity: Int get() = (totalDataCodewords * 8 - 4 - charCountBits) / 8
    }

    // ISO/IEC 18004 Table 9 — Error Correction Level L, Versions 1..12 (up to 367 UTF-8 bytes)
    private val VERSION_SPECS = arrayOf(
        VersionSpec(version = 1, ecCodewordsPerBlock = 7, group1Blocks = 1, group1DataCodewords = 19),
        VersionSpec(version = 2, ecCodewordsPerBlock = 10, group1Blocks = 1, group1DataCodewords = 34),
        VersionSpec(version = 3, ecCodewordsPerBlock = 15, group1Blocks = 1, group1DataCodewords = 55),
        VersionSpec(version = 4, ecCodewordsPerBlock = 20, group1Blocks = 1, group1DataCodewords = 80),
        VersionSpec(version = 5, ecCodewordsPerBlock = 26, group1Blocks = 1, group1DataCodewords = 108),
        VersionSpec(version = 6, ecCodewordsPerBlock = 18, group1Blocks = 2, group1DataCodewords = 68),
        VersionSpec(version = 7, ecCodewordsPerBlock = 20, group1Blocks = 2, group1DataCodewords = 78),
        VersionSpec(version = 8, ecCodewordsPerBlock = 24, group1Blocks = 2, group1DataCodewords = 97),
        VersionSpec(version = 9, ecCodewordsPerBlock = 30, group1Blocks = 2, group1DataCodewords = 116),
        VersionSpec(
            version = 10,
            ecCodewordsPerBlock = 18,
            group1Blocks = 2,
            group1DataCodewords = 68,
            group2Blocks = 2,
            group2DataCodewords = 69,
        ),
        VersionSpec(version = 11, ecCodewordsPerBlock = 20, group1Blocks = 4, group1DataCodewords = 81),
        VersionSpec(
            version = 12,
            ecCodewordsPerBlock = 24,
            group1Blocks = 2,
            group1DataCodewords = 92,
            group2Blocks = 2,
            group2DataCodewords = 93,
        ),
    )

    // ISO/IEC 18004 Annex E — Alignment pattern center coordinates for Versions 1..12
    private val ALIGNMENT_POSITIONS: Array<IntArray> = arrayOf(
        intArrayOf(),            // V1
        intArrayOf(6, 18),       // V2
        intArrayOf(6, 22),       // V3
        intArrayOf(6, 26),       // V4
        intArrayOf(6, 30),       // V5
        intArrayOf(6, 34),       // V6
        intArrayOf(6, 22, 38),   // V7
        intArrayOf(6, 24, 42),   // V8
        intArrayOf(6, 26, 46),   // V9
        intArrayOf(6, 28, 50),   // V10
        intArrayOf(6, 30, 54),   // V11
        intArrayOf(6, 32, 58),   // V12
    )

    // GF(256) with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11D)
    private const val GF_POLY = 0x11D
    private const val EC_LEVEL_L_BITS = 0b01
    private const val FORMAT_POLY = 0x537
    private const val FORMAT_MASK = 0x5412
    private const val VERSION_POLY = 0x1F25

    val maxByteCapacity: Int get() = VERSION_SPECS.last().maxByteCapacity

    /**
     * Encodes [text] as a square QR module matrix (`true` = dark, `false` = light).
     * Returns `null` if [text] is empty or its UTF-8 byte length exceeds Version 12-L capacity (367 bytes).
     */
    fun encodeMatrix(text: String): Array<BooleanArray>? {
        if (text.isEmpty()) return null
        val payload = text.toByteArray(Charsets.UTF_8)
        val spec = VERSION_SPECS.firstOrNull { payload.size <= it.maxByteCapacity } ?: return null

        val dataCodewords = encodeDataCodewords(payload, spec)
        val allCodewords = interleaveWithEcc(dataCodewords, spec)

        val size = spec.size
        val baseModules = Array(size) { BooleanArray(size) }
        val isFunction = Array(size) { BooleanArray(size) }

        drawFunctionPatterns(spec, baseModules, isFunction)
        drawCodewords(allCodewords, baseModules, isFunction)

        var bestMask = 0
        var bestPenalty = Int.MAX_VALUE
        var bestMatrix: Array<BooleanArray>? = null

        for (mask in 0..7) {
            val candidate = Array(size) { r -> baseModules[r].copyOf() }
            applyMask(mask, candidate, isFunction)
            drawFormatBits(mask, candidate)
            val penalty = computePenalty(candidate)
            if (penalty < bestPenalty) {
                bestPenalty = penalty
                bestMask = mask
                bestMatrix = candidate
            }
        }

        // Ensure chosen mask format bits are present (already drawn on candidate)
        return bestMatrix ?: run {
            applyMask(bestMask, baseModules, isFunction)
            drawFormatBits(bestMask, baseModules)
            baseModules
        }
    }

    /**
     * Renders [text] into a crisp [Bitmap] (`ARGB_8888`, black modules on white background)
     * with integer nearest-neighbor scaling and [quietZoneModules] quiet zone on all 4 sides.
     */
    fun generateBitmap(
        text: String,
        sizePx: Int = 512,
        quietZoneModules: Int = 4,
    ): Bitmap? {
        if (sizePx <= 0 || quietZoneModules < 0) return null
        val matrix = encodeMatrix(text) ?: return null
        val moduleCount = matrix.size
        val totalModules = moduleCount + quietZoneModules * 2
        val scale = (sizePx / totalModules).coerceAtLeast(1)
        val outSize = totalModules * scale
        val pixels = IntArray(outSize * outSize) { Color.WHITE }

        for (r in 0 until moduleCount) {
            val row = matrix[r]
            val pyStart = (r + quietZoneModules) * scale
            for (c in 0 until moduleCount) {
                if (!row[c]) continue
                val pxStart = (c + quietZoneModules) * scale
                for (dy in 0 until scale) {
                    val rowOffset = (pyStart + dy) * outSize + pxStart
                    for (dx in 0 until scale) {
                        pixels[rowOffset + dx] = Color.BLACK
                    }
                }
            }
        }

        val bitmap = Bitmap.createBitmap(outSize, outSize, Bitmap.Config.ARGB_8888)
        bitmap.setPixels(pixels, 0, outSize, 0, 0, outSize, outSize)
        return bitmap
    }

    private fun encodeDataCodewords(payload: ByteArray, spec: VersionSpec): ByteArray {
        val capacityBits = spec.totalDataCodewords * 8
        val bits = BitBuffer(capacityBits)

        // Byte mode indicator (0100) + character count indicator (8 or 16 bits) + payload bytes
        bits.append(0b0100, 4)
        bits.append(payload.size, spec.charCountBits)
        for (b in payload) {
            bits.append(b.toInt() and 0xFF, 8)
        }

        // Terminator (up to 4 zero bits)
        val terminatorBits = minOf(4, capacityBits - bits.length)
        if (terminatorBits > 0) {
            bits.append(0, terminatorBits)
        }

        // Pad to byte boundary
        val padToByte = (8 - (bits.length % 8)) % 8
        if (padToByte > 0) {
            bits.append(0, padToByte)
        }

        // Pad codewords alternating 0xEC and 0x11
        var padByte = 0xEC
        while (bits.length < capacityBits) {
            bits.append(padByte, 8)
            padByte = if (padByte == 0xEC) 0x11 else 0xEC
        }

        return bits.toByteArray()
    }

    private fun interleaveWithEcc(data: ByteArray, spec: VersionSpec): ByteArray {
        val totalBlocks = spec.group1Blocks + spec.group2Blocks
        val dataBlocks = ArrayList<ByteArray>(totalBlocks)
        val ecBlocks = ArrayList<ByteArray>(totalBlocks)
        val generator = reedSolomonGenerator(spec.ecCodewordsPerBlock)

        var offset = 0
        repeat(spec.group1Blocks) {
            val block = data.copyOfRange(offset, offset + spec.group1DataCodewords)
            offset += spec.group1DataCodewords
            dataBlocks.add(block)
            ecBlocks.add(reedSolomonRemainder(block, generator))
        }
        repeat(spec.group2Blocks) {
            val block = data.copyOfRange(offset, offset + spec.group2DataCodewords)
            offset += spec.group2DataCodewords
            dataBlocks.add(block)
            ecBlocks.add(reedSolomonRemainder(block, generator))
        }

        val maxDataLen = maxOf(spec.group1DataCodewords, spec.group2DataCodewords)
        val totalLen = data.size + totalBlocks * spec.ecCodewordsPerBlock
        val out = ByteArray(totalLen)
        var pos = 0

        for (i in 0 until maxDataLen) {
            for (b in 0 until totalBlocks) {
                val block = dataBlocks[b]
                if (i < block.size) {
                    out[pos++] = block[i]
                }
            }
        }
        for (i in 0 until spec.ecCodewordsPerBlock) {
            for (b in 0 until totalBlocks) {
                out[pos++] = ecBlocks[b][i]
            }
        }
        return out
    }

    private fun gfMultiply(x: Int, y: Int): Int {
        var z = 0
        for (i in 7 downTo 0) {
            z = (z shl 1) xor ((z ushr 7) * GF_POLY)
            if (((y ushr i) and 1) != 0) {
                z = z xor x
            }
        }
        return z
    }

    private fun reedSolomonGenerator(degree: Int): ByteArray {
        val result = ByteArray(degree)
        result[degree - 1] = 1
        var root = 1
        for (i in 0 until degree) {
            for (j in 0 until degree) {
                result[j] = gfMultiply(result[j].toInt() and 0xFF, root).toByte()
                if (j + 1 < degree) {
                    result[j] = ((result[j].toInt() and 0xFF) xor (result[j + 1].toInt() and 0xFF)).toByte()
                }
            }
            root = gfMultiply(root, 0x02)
        }
        return result
    }

    private fun reedSolomonRemainder(data: ByteArray, generator: ByteArray): ByteArray {
        val degree = generator.size
        val remainder = ByteArray(degree)
        for (b in data) {
            val factor = (b.toInt() and 0xFF) xor (remainder[0].toInt() and 0xFF)
            System.arraycopy(remainder, 1, remainder, 0, degree - 1)
            remainder[degree - 1] = 0
            for (i in 0 until degree) {
                val prod = gfMultiply(generator[i].toInt() and 0xFF, factor)
                remainder[i] = ((remainder[i].toInt() and 0xFF) xor prod).toByte()
            }
        }
        return remainder
    }

    private fun drawFunctionPatterns(
        spec: VersionSpec,
        modules: Array<BooleanArray>,
        isFunction: Array<BooleanArray>,
    ) {
        val size = spec.size

        fun setFunc(r: Int, c: Int, dark: Boolean) {
            if (r in 0 until size && c in 0 until size) {
                modules[r][c] = dark
                isFunction[r][c] = true
            }
        }

        // Timing patterns
        for (i in 0 until size) {
            setFunc(6, i, i % 2 == 0)
            setFunc(i, 6, i % 2 == 0)
        }

        // 3 Finder patterns + 1-module light separators
        fun drawFinder(top: Int, left: Int) {
            for (dr in -1..7) {
                for (dc in -1..7) {
                    val r = top + dr
                    val c = left + dc
                    if (r !in 0 until size || c !in 0 until size) continue
                    val dist = maxOf(abs(dr - 3), abs(dc - 3))
                    val dark = dist != 2 && dist != 4
                    setFunc(r, c, dark)
                }
            }
        }
        drawFinder(0, 0)
        drawFinder(0, size - 7)
        drawFinder(size - 7, 0)

        // Alignment patterns
        val alignCoords = ALIGNMENT_POSITIONS[spec.version - 1]
        for (ar in alignCoords) {
            for (ac in alignCoords) {
                // Skip positions overlapping the 3 finder patterns
                if ((ar <= 8 && ac <= 8) || (ar <= 8 && ac >= size - 9) || (ar >= size - 9 && ac <= 8)) {
                    continue
                }
                for (dr in -2..2) {
                    for (dc in -2..2) {
                        setFunc(ar + dr, ac + dc, maxOf(abs(dr), abs(dc)) != 1)
                    }
                }
            }
        }

        // Reserve format information areas + dark module (actual bits filled per mask)
        for (i in 0..5) setFunc(i, 8, false)
        setFunc(7, 8, false)
        setFunc(8, 8, false)
        setFunc(8, 7, false)
        for (i in 0..5) setFunc(8, i, false)
        for (i in 0..7) setFunc(8, size - 1 - i, false)
        for (i in 0..6) setFunc(size - 1 - i, 8, false)
        setFunc(size - 8, 8, true) // Dark module

        // Version information (Versions 7..12)
        if (spec.version >= 7) {
            val verBits = computeVersionBits(spec.version)
            for (i in 0 until 18) {
                val bit = ((verBits ushr i) and 1) != 0
                val a = size - 11 + (i % 3)
                val b = i / 3
                setFunc(a, b, bit)
                setFunc(b, a, bit)
            }
        }
    }

    private fun drawCodewords(
        codewords: ByteArray,
        modules: Array<BooleanArray>,
        isFunction: Array<BooleanArray>,
    ) {
        val size = modules.size
        val totalBits = codewords.size * 8
        var bitIndex = 0
        var col = size - 1
        var upward = true

        while (col > 0) {
            if (col == 6) col-- // Skip vertical timing column
            for (step in 0 until size) {
                val row = if (upward) size - 1 - step else step
                for (dx in 0..1) {
                    val c = col - dx
                    if (!isFunction[row][c]) {
                        val dark = if (bitIndex < totalBits) {
                            val byteVal = codewords[bitIndex ushr 3].toInt() and 0xFF
                            ((byteVal ushr (7 - (bitIndex and 7))) and 1) != 0
                        } else {
                            false
                        }
                        modules[row][c] = dark
                        bitIndex++
                    }
                }
            }
            upward = !upward
            col -= 2
        }
    }

    private fun applyMask(
        mask: Int,
        modules: Array<BooleanArray>,
        isFunction: Array<BooleanArray>,
    ) {
        val size = modules.size
        for (r in 0 until size) {
            for (c in 0 until size) {
                if (isFunction[r][c]) continue
                val invert = when (mask) {
                    0 -> (r + c) % 2 == 0
                    1 -> r % 2 == 0
                    2 -> c % 3 == 0
                    3 -> (r + c) % 3 == 0
                    4 -> (r / 2 + c / 3) % 2 == 0
                    5 -> (r * c) % 2 + (r * c) % 3 == 0
                    6 -> ((r * c) % 2 + (r * c) % 3) % 2 == 0
                    7 -> ((r + c) % 2 + (r * c) % 3) % 2 == 0
                    else -> false
                }
                if (invert) {
                    modules[r][c] = !modules[r][c]
                }
            }
        }
    }

    private fun drawFormatBits(mask: Int, modules: Array<BooleanArray>) {
        val size = modules.size
        val bits = computeFormatBits(mask)

        // First copy around top-left finder
        for (i in 0..5) modules[i][8] = ((bits ushr i) and 1) != 0
        modules[7][8] = ((bits ushr 6) and 1) != 0
        modules[8][8] = ((bits ushr 7) and 1) != 0
        modules[8][7] = ((bits ushr 8) and 1) != 0
        for (i in 9..14) modules[8][14 - i] = ((bits ushr i) and 1) != 0

        // Second copy along top-right and bottom-left finders
        for (i in 0..7) modules[8][size - 1 - i] = ((bits ushr i) and 1) != 0
        for (i in 8..14) modules[size - 15 + i][8] = ((bits ushr i) and 1) != 0
        modules[size - 8][8] = true
    }

    private fun computeFormatBits(mask: Int): Int {
        val data5 = (EC_LEVEL_L_BITS shl 3) or (mask and 0x7)
        var rem = data5 shl 10
        for (i in 14 downTo 10) {
            if (((rem ushr i) and 1) != 0) {
                rem = rem xor (FORMAT_POLY shl (i - 10))
            }
        }
        return ((data5 shl 10) or rem) xor FORMAT_MASK
    }

    private fun computeVersionBits(version: Int): Int {
        var rem = version shl 12
        for (i in 17 downTo 12) {
            if (((rem ushr i) and 1) != 0) {
                rem = rem xor (VERSION_POLY shl (i - 12))
            }
        }
        return (version shl 12) or rem
    }

    private fun computePenalty(modules: Array<BooleanArray>): Int {
        val size = modules.size
        var penalty = 0

        // Rule 1: adjacent modules in row/column with same color (>= 5 -> 3 + run - 5)
        for (r in 0 until size) {
            var runColor = modules[r][0]
            var runLen = 1
            for (c in 1 until size) {
                if (modules[r][c] == runColor) {
                    runLen++
                } else {
                    if (runLen >= 5) penalty += runLen - 2
                    runColor = modules[r][c]
                    runLen = 1
                }
            }
            if (runLen >= 5) penalty += runLen - 2
        }
        for (c in 0 until size) {
            var runColor = modules[0][c]
            var runLen = 1
            for (r in 1 until size) {
                if (modules[r][c] == runColor) {
                    runLen++
                } else {
                    if (runLen >= 5) penalty += runLen - 2
                    runColor = modules[r][c]
                    runLen = 1
                }
            }
            if (runLen >= 5) penalty += runLen - 2
        }

        // Rule 2: 2x2 blocks of same color
        for (r in 0 until size - 1) {
            for (c in 0 until size - 1) {
                val color = modules[r][c]
                if (color == modules[r][c + 1] && color == modules[r + 1][c] && color == modules[r + 1][c + 1]) {
                    penalty += 3
                }
            }
        }

        // Rule 3: finder-like 1:1:3:1:1 patterns with 4 light modules on either side
        for (r in 0 until size) {
            for (c in 0..size - 11) {
                if (matchesFinderPenaltyPattern(modules[r], c)) penalty += 40
            }
        }
        val colBuf = BooleanArray(size)
        for (c in 0 until size) {
            for (r in 0 until size) colBuf[r] = modules[r][c]
            for (r in 0..size - 11) {
                if (matchesFinderPenaltyPattern(colBuf, r)) penalty += 40
            }
        }

        // Rule 4: balance of dark vs light modules
        var darkCount = 0
        for (r in 0 until size) {
            for (c in 0 until size) {
                if (modules[r][c]) darkCount++
            }
        }
        val total = size * size
        val k = (abs(darkCount * 20 - total * 10) + total - 1) / total - 1
        if (k > 0) penalty += k * 10

        return penalty
    }

    private fun matchesFinderPenaltyPattern(line: BooleanArray, start: Int): Boolean {
        // 10111010000 or 00001011101
        val a = line[start] && !line[start + 1] && line[start + 2] && line[start + 3] &&
            line[start + 4] && !line[start + 5] && line[start + 6] && !line[start + 7] &&
            !line[start + 8] && !line[start + 9] && !line[start + 10]
        if (a) return true
        return !line[start] && !line[start + 1] && !line[start + 2] && !line[start + 3] &&
            line[start + 4] && !line[start + 5] && line[start + 6] && line[start + 7] &&
            line[start + 8] && !line[start + 9] && line[start + 10]
    }

    private class BitBuffer(capacityBits: Int) {
        private val bytes = ByteArray((capacityBits + 7) / 8)
        var length: Int = 0
            private set

        fun append(value: Int, bitCount: Int) {
            for (i in bitCount - 1 downTo 0) {
                if (((value ushr i) and 1) != 0) {
                    val byteIdx = length ushr 3
                    val bitMask = 1 shl (7 - (length and 7))
                    bytes[byteIdx] = (bytes[byteIdx].toInt() or bitMask).toByte()
                }
                length++
            }
        }

        fun toByteArray(): ByteArray = bytes
    }
}
