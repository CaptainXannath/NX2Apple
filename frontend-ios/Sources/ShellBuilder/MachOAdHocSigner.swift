import Foundation
import CryptoKit

/// Pure-Swift ad-hoc Mach-O code signer with XML + Apple DER entitlements
/// (mirrors `frontend-qt/nspb_qt/win/macho_sign.py`).
///
/// Used when packing `NX2Apple.ipa` on-device so `Payload/DmShell.app/DmShell` carries the
/// `com.apple.developer.kernel.increased-memory-limit` placeholder signature that SideStore,
/// AltStore Classic, and LiveContainer preserve when re-signing with the player's Apple ID.
public enum MachOAdHocSigner {
    public enum SignError: LocalizedError, Equatable {
        case notMachO64
        case missingCodeSignatureLoadCommand
        case unsupportedEntitlementValue

        public var errorDescription: String? {
            switch self {
            case .notMachO64: return "Binary is not a 64-bit Mach-O executable."
            case .missingCodeSignatureLoadCommand: return "Binary lacks LC_CODE_SIGNATURE or __LINKEDIT."
            case .unsupportedEntitlementValue: return "Unsupported entitlement value type."
            }
        }
    }

    public static let increasedMemoryEntitlements: [String: Bool] = [
        "com.apple.developer.kernel.increased-memory-limit": true
    ]

    private static let csMagicRequirements: UInt32 = 0xFADE_0C01
    private static let csMagicCodeDirectory: UInt32 = 0xFADE_0C02
    private static let csMagicEmbeddedSignature: UInt32 = 0xFADE_0CC0
    private static let csMagicEntitlements: UInt32 = 0xFADE_7171
    private static let csMagicEntitlementsDER: UInt32 = 0xFADE_7172

    private static let csSlotCodeDirectory: UInt32 = 0
    private static let csSlotRequirements: UInt32 = 2
    private static let csSlotEntitlements: UInt32 = 5
    private static let csSlotDER: UInt32 = 7

    private static let lcSegment64: UInt32 = 0x19
    private static let lcCodeSignature: UInt32 = 0x1D
    private static let pageShift: Int = 12 // 4 KB code signature pages

    private static func readU32LE(_ data: Data, at offset: Int) -> UInt32 {
        data.subdata(in: offset..<(offset + 4)).withUnsafeBytes {
            $0.loadUnaligned(as: UInt32.self).littleEndian
        }
    }

    private static func readU64LE(_ data: Data, at offset: Int) -> UInt64 {
        data.subdata(in: offset..<(offset + 8)).withUnsafeBytes {
            $0.loadUnaligned(as: UInt64.self).littleEndian
        }
    }

    private static func writeU32LE(_ value: UInt32, into data: inout Data, at offset: Int) {
        var v = value.littleEndian
        withUnsafeBytes(of: &v) { data.replaceSubrange(offset..<(offset + 4), with: $0) }
    }

    private static func writeU64LE(_ value: UInt64, into data: inout Data, at offset: Int) {
        var v = value.littleEndian
        withUnsafeBytes(of: &v) { data.replaceSubrange(offset..<(offset + 8), with: $0) }
    }

    private static func appendU32BE(_ value: UInt32, to data: inout Data) {
        var v = value.bigEndian
        withUnsafeBytes(of: &v) { data.append(contentsOf: $0) }
    }

    private static func appendU64BE(_ value: UInt64, to data: inout Data) {
        var v = value.bigEndian
        withUnsafeBytes(of: &v) { data.append(contentsOf: $0) }
    }

    private static func blob(magic: UInt32, body: Data) -> Data {
        var out = Data()
        appendU32BE(magic, to: &out)
        appendU32BE(UInt32(8 + body.count), to: &out)
        out.append(body)
        return out
    }

    private static func derLength(_ n: Int) -> Data {
        if n < 0x80 { return Data([UInt8(n)]) }
        var lenBytes: [UInt8] = []
        var rem = n
        while rem > 0 {
            lenBytes.insert(UInt8(rem & 0xFF), at: 0)
            rem >>= 8
        }
        return Data([UInt8(0x80 | lenBytes.count)] + lenBytes)
    }

    private static func der(tag: UInt8, body: Data) -> Data {
        var out = Data([tag])
        out.append(derLength(body.count))
        out.append(body)
        return out
    }

    /// Encodes a `[String: Bool]` entitlements dictionary in Apple's DER format.
    public static func encodeDEREntitlements(_ entitlements: [String: Bool]) -> Data {
        var dictBody = Data()
        for key in entitlements.keys.sorted() {
            var pair = der(tag: 0x0C, body: Data(key.utf8))
            pair.append(der(tag: 0x01, body: Data([entitlements[key] == true ? 0xFF : 0x00])))
            dictBody.append(der(tag: 0x30, body: pair))
        }
        var inner = der(tag: 0x02, body: Data([0x01]))
        inner.append(der(tag: 0xB0, body: dictBody))
        return der(tag: 0x70, body: inner)
    }

    /// Replaces an existing `LC_CODE_SIGNATURE` superblob in-place with an ad-hoc SHA-256 signature
    /// carrying the given identifier and optional entitlements.
    public static func signInPlace(binaryURL: URL, identifier: String, entitlements: [String: Bool]? = nil) throws -> Int {
        var b = try Data(contentsOf: binaryURL)
        let signed = try sign(data: b, identifier: identifier, entitlements: entitlements)
        try signed.data.write(to: binaryURL, options: .atomic)
        return signed.signatureBytes
    }

    public static func sign(data input: Data, identifier: String, entitlements: [String: Bool]? = nil) throws -> (data: Data, signatureBytes: Int) {
        var b = input
        guard b.count >= 32, readU32LE(b, at: 0) == 0xFEED_FACF else {
            throw SignError.notMachO64
        }
        let ncmds = Int(readU32LE(b, at: 16))
        var offset = 32
        var sigLC: Int?
        var linkeditLC: Int?
        var textLC: Int?

        for _ in 0..<ncmds {
            guard offset + 8 <= b.count else { break }
            let cmd = readU32LE(b, at: offset)
            let cmdsize = Int(readU32LE(b, at: offset + 4))
            if cmd == lcCodeSignature {
                sigLC = offset
            } else if cmd == lcSegment64 && offset + 24 <= b.count {
                let rawName = b.subdata(in: (offset + 8)..<(offset + 24))
                let segName = String(decoding: rawName.prefix(while: { $0 != 0 }), as: UTF8.self)
                if segName == "__LINKEDIT" { linkeditLC = offset }
                if segName == "__TEXT" { textLC = offset }
            }
            offset += cmdsize
        }

        guard let sigOff = sigLC, let leOff = linkeditLC else {
            throw SignError.missingCodeSignatureLoadCommand
        }

        let codeLimit = Int(readU32LE(b, at: sigOff + 8))
        var reqBody = Data()
        appendU32BE(0, to: &reqBody)
        let reqs = blob(magic: csMagicRequirements, body: reqBody)

        let hasEnts = !(entitlements ?? [:]).isEmpty
        var entBlob = Data()
        var entDERBlob = Data()
        let nSpecialSlots: UInt32
        let execFlags: UInt64

        if hasEnts, let ents = entitlements {
            let xmlData = try PropertyListSerialization.data(fromPropertyList: ents, format: .xml, options: 0)
            entBlob = blob(magic: csMagicEntitlements, body: xmlData)
            entDERBlob = blob(magic: csMagicEntitlementsDER, body: encodeDEREntitlements(ents))
            nSpecialSlots = csSlotDER
            execFlags = 1 // CS_EXECSEG_MAIN_BINARY
        } else {
            nSpecialSlots = csSlotRequirements
            execFlags = 0
        }

        let pageSize = 1 << pageShift
        let nCodeSlots = (codeLimit + pageSize - 1) >> pageShift
        var identBytes = Data(identifier.utf8)
        identBytes.append(0)

        let cdHeaderLen = 88
        let hashOffset = cdHeaderLen + identBytes.count + Int(nSpecialSlots) * 32
        let cdLen = hashOffset + nCodeSlots * 32

        let textFileOff = textLC.map { readU64LE(b, at: $0 + 40) } ?? 0
        let textFileSize = textLC.map { readU64LE(b, at: $0 + 48) } ?? 0

        func makeSuperblob(_ cd: Data) -> Data {
            var items: [(UInt32, Data)] = [
                (csSlotCodeDirectory, cd),
                (csSlotRequirements, reqs)
            ]
            if hasEnts {
                items.append((csSlotEntitlements, entBlob))
                items.append((csSlotDER, entDERBlob))
            }
            let headerEnd = 12 + 8 * items.count
            var index = Data()
            var body = Data()
            for (slot, bl) in items {
                appendU32BE(slot, to: &index)
                appendU32BE(UInt32(headerEnd + body.count), to: &index)
                body.append(bl)
            }
            var sb = Data()
            appendU32BE(csMagicEmbeddedSignature, to: &sb)
            appendU32BE(UInt32(12 + index.count + body.count), to: &sb)
            appendU32BE(UInt32(items.count), to: &sb)
            sb.append(index)
            sb.append(body)
            return sb
        }

        let totalSig = makeSuperblob(Data(count: cdLen)).count
        let alignedSigSize = (totalSig + 15) & ~15

        writeU32LE(UInt32(alignedSigSize), into: &b, at: sigOff + 12)
        let leFileOff = readU64LE(b, at: leOff + 40)
        let newLEFilesize = UInt64(codeLimit + alignedSigSize) - leFileOff
        let newLEVMSize = (newLEFilesize + 0x3FFF) & ~UInt64(0x3FFF)
        writeU64LE(newLEVMSize, into: &b, at: leOff + 32)
        writeU64LE(newLEFilesize, into: &b, at: leOff + 48)

        b = b.prefix(codeLimit)

        var specialMap: [UInt32: Data] = [csSlotRequirements: reqs]
        if hasEnts {
            specialMap[csSlotEntitlements] = entBlob
            specialMap[csSlotDER] = entDERBlob
        }

        var specialHashes = Data()
        for slot in stride(from: nSpecialSlots, through: 1, by: -1) {
            if let bl = specialMap[slot] {
                specialHashes.append(contentsOf: SHA256.hash(data: bl))
            } else {
                specialHashes.append(Data(count: 32))
            }
        }

        var codeHashes = Data()
        codeHashes.reserveCapacity(nCodeSlots * 32)
        for i in 0..<nCodeSlots {
            let start = i << pageShift
            let end = min(start + pageSize, codeLimit)
            codeHashes.append(contentsOf: SHA256.hash(data: b[start..<end]))
        }

        var cd = Data()
        appendU32BE(csMagicCodeDirectory, to: &cd)
        appendU32BE(UInt32(cdLen), to: &cd)
        appendU32BE(0x0002_0400, to: &cd) // version
        appendU32BE(0x0000_0002, to: &cd) // flags = adhoc
        appendU32BE(UInt32(hashOffset), to: &cd)
        appendU32BE(UInt32(cdHeaderLen), to: &cd)
        appendU32BE(nSpecialSlots, to: &cd)
        appendU32BE(UInt32(nCodeSlots), to: &cd)
        appendU32BE(UInt32(codeLimit), to: &cd)
        cd.append(contentsOf: [32, 2, 0, UInt8(pageShift)]) // hashSize=32, hashType=SHA256, platform=0, pageSize
        appendU32BE(0, to: &cd) // spare2
        appendU32BE(0, to: &cd) // scatterOffset
        appendU32BE(0, to: &cd) // teamOffset
        appendU32BE(0, to: &cd) // spare3
        appendU64BE(0, to: &cd) // codeLimit64
        appendU64BE(textFileOff, to: &cd)
        appendU64BE(textFileSize, to: &cd)
        appendU64BE(execFlags, to: &cd)
        cd.append(identBytes)
        cd.append(specialHashes)
        cd.append(codeHashes)

        let sb = makeSuperblob(cd)
        b.append(sb)
        if alignedSigSize > sb.count {
            b.append(Data(count: alignedSigSize - sb.count))
        }
        return (b, sb.count)
    }
}
