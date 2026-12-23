import Foundation
import zlib

/// Pure-Swift streaming ZIP / IPA packer for on-device `NX2Apple.ipa` assembly.
///
/// Mirrors `frontend-qt/nspb_qt/win/shell_export.py` and `fix_ipa_modes.py`:
/// - Clones the running `DmShell.app` bundle (`Bundle.main.bundleURL`), excluding any old `_CodeSignature`
///   directories so sideloaders (SideStore / AltStore / LiveContainer) re-sign cleanly.
/// - Embeds every `DmGame<TitleID>.framework` from `Documents/BuiltFrameworks/` into
///   `Payload/DmShell.app/Frameworks/` (preserving existing bundled frameworks like `DmHostGeneric.framework`).
/// - Ad-hoc signs `Payload/DmShell.app/DmShell` with `com.apple.developer.kernel.increased-memory-limit`.
/// - Writes POSIX `0755` permissions on every executable entry in the ZIP central directory.
public enum IPAPackager {
    public enum PackError: LocalizedError {
        case cannotCreateArchive(String)
        case missingShellBundle(String)
        case ioFailed(String)

        public var errorDescription: String? {
            switch self {
            case .cannotCreateArchive(let p): return "Could not create IPA archive at \(p)."
            case .missingShellBundle(let p): return "Shell app bundle missing at \(p)."
            case .ioFailed(let msg): return msg
            }
        }
    }

    public struct PackSummary: Equatable, Sendable {
        public let ipaURL: URL
        public let fileCount: Int
        public let byteSize: UInt64
        public let embeddedFrameworks: [String]
    }

    /// Packs `shellAppURL` together with all `.framework` bundles in `extraFrameworksDir` into `outputIPAURL`.
    public static func packShellIPA(
        shellAppURL: URL,
        extraFrameworksDir: URL,
        outputIPAURL: URL,
        bundleID: String = "org.nxnative.shell",
        fileManager fm: FileManager = .default,
        onProgress: (@Sendable (Int, Int) -> Void)? = nil
    ) throws -> PackSummary {
        guard fm.fileExists(atPath: shellAppURL.path) else {
            throw PackError.missingShellBundle(shellAppURL.path)
        }

        let stagingRoot = fm.temporaryDirectory.appendingPathComponent("nx2apple-ipa-\(UUID().uuidString)", isDirectory: true)
        let stagedApp = stagingRoot.appendingPathComponent("Payload/DmShell.app", isDirectory: true)
        defer { try? fm.removeItem(at: stagingRoot) }

        try fm.createDirectory(at: stagedApp.deletingLastPathComponent(), withIntermediateDirectories: true)
        try fm.copyItem(at: shellAppURL, to: stagedApp)

        // Strip stale signing metadata so SideStore/LiveContainer generate a fresh signature
        for stale in ["_CodeSignature", "embedded.mobileprovision"] {
            let p = stagedApp.appendingPathComponent(stale)
            if fm.fileExists(atPath: p.path) {
                try? fm.removeItem(at: p)
            }
        }

        // Embed every on-device built game framework
        let frameworksDst = stagedApp.appendingPathComponent("Frameworks", isDirectory: true)
        try fm.createDirectory(at: frameworksDst, withIntermediateDirectories: true)

        var embeddedNames: [String] = []
        if fm.fileExists(atPath: extraFrameworksDir.path),
           let items = try? fm.contentsOfDirectory(at: extraFrameworksDir, includingPropertiesForKeys: nil) {
            for fw in items.sorted(by: { $0.lastPathComponent < $1.lastPathComponent })
            where fw.pathExtension == "framework" {
                let dst = frameworksDst.appendingPathComponent(fw.lastPathComponent, isDirectory: true)
                if fm.fileExists(atPath: dst.path) {
                    try? fm.removeItem(at: dst)
                }
                try fm.copyItem(at: fw, to: dst)
                embeddedNames.append(fw.lastPathComponent)
            }
        }

        // Ad-hoc sign main shell executable with Increased Memory Limit entitlement
        let mainExeName = (try? infoPlistExecutable(in: stagedApp)) ?? "DmShell"
        let mainExeURL = stagedApp.appendingPathComponent(mainExeName)
        if fm.fileExists(atPath: mainExeURL.path) {
            _ = try? MachOAdHocSigner.signInPlace(
                binaryURL: mainExeURL,
                identifier: bundleID,
                entitlements: MachOAdHocSigner.increasedMemoryEntitlements
            )
        }

        // Collect all files under stagingRoot/Payload
        let payloadDir = stagingRoot.appendingPathComponent("Payload", isDirectory: true)
        var entries: [(relativePath: String, fileURL: URL, isExecutable: Bool)] = []
        if let enumerator = fm.enumerator(at: payloadDir, includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey]) {
            while let url = enumerator.nextObject() as? URL {
                let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey])
                if values?.isDirectory == true { continue }
                let rel = "Payload/" + url.path.dropFirst(payloadDir.path.count + 1)
                let isExec = isMachOExecutableEntry(relativePath: rel, mainExecutable: mainExeName)
                entries.append((rel, url, isExec))
            }
        }
        entries.sort { $0.relativePath < $1.relativePath }

        try fm.createDirectory(at: outputIPAURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        let tmpIPA = outputIPAURL.deletingLastPathComponent().appendingPathComponent(".\(outputIPAURL.lastPathComponent).tmp")
        if fm.fileExists(atPath: tmpIPA.path) { try? fm.removeItem(at: tmpIPA) }

        try writeStoreZIP(entries: entries, to: tmpIPA, onProgress: onProgress)

        if fm.fileExists(atPath: outputIPAURL.path) { try? fm.removeItem(at: outputIPAURL) }
        try fm.moveItem(at: tmpIPA, to: outputIPAURL)

        let attrs = try fm.attributesOfItem(atPath: outputIPAURL.path)
        let byteSize = (attrs[.size] as? NSNumber)?.uint64Value ?? 0

        return PackSummary(
            ipaURL: outputIPAURL,
            fileCount: entries.count,
            byteSize: byteSize,
            embeddedFrameworks: embeddedNames
        )
    }

    /// Returns true for `Payload/DmShell.app/<mainExe>` and `Payload/DmShell.app/Frameworks/<Name>.framework/<Name>`.
    public static func isMachOExecutableEntry(relativePath: String, mainExecutable: String = "DmShell") -> Bool {
        if relativePath == "Payload/DmShell.app/\(mainExecutable)" { return true }
        let comps = relativePath.split(separator: "/")
        if comps.count == 5,
           comps[0] == "Payload",
           comps[2] == "Frameworks",
           comps[3].hasSuffix(".framework") {
            let fwStem = comps[3].dropLast(".framework".count)
            return comps[4] == fwStem
        }
        return false
    }

    private static func infoPlistExecutable(in appDir: URL) throws -> String? {
        let data = try Data(contentsOf: appDir.appendingPathComponent("Info.plist"))
        let obj = try PropertyListSerialization.propertyList(from: data, format: nil)
        return (obj as? [String: Any])?["CFBundleExecutable"] as? String
    }

    /// Streaming ZIP writer (method 0 = STORE, ZIP64 extended info when offsets/sizes >= 4 GiB,
    /// Unix creator 3 with `0o100755` for executables and `0o100644` for regular files).
    public static func writeStoreZIP(
        entries: [(relativePath: String, fileURL: URL, isExecutable: Bool)],
        to destination: URL,
        onProgress: (@Sendable (Int, Int) -> Void)? = nil
    ) throws {
        FileManager.default.createFile(atPath: destination.path, contents: nil)
        guard let handle = try? FileHandle(forWritingTo: destination) else {
            throw PackError.cannotCreateArchive(destination.path)
        }
        defer { try? handle.close() }

        struct CentralRecord {
            let name: Data
            let crc32: UInt32
            let size: UInt64
            let localHeaderOffset: UInt64
            let externalAttr: UInt32
        }

        var records: [CentralRecord] = []
        records.reserveCapacity(entries.count)
        var cursor: UInt64 = 0
        let chunkSize = 1 << 20 // 1 MiB streaming buffer

        for (index, item) in entries.enumerated() {
            onProgress?(index, entries.count)
            let nameData = Data(item.relativePath.utf8)
            let attrs = try FileManager.default.attributesOfItem(atPath: item.fileURL.path)
            let fileSize = (attrs[.size] as? NSNumber)?.uint64Value ?? 0

            // Pass 1: compute CRC32 streamingly so large files never blow iOS RAM
            let crc = try computeCRC32(of: item.fileURL, chunkSize: chunkSize)
            let needZip64 = fileSize >= 0xFFFF_FFFF
            let versionNeeded: UInt16 = needZip64 ? 45 : 20

            var extra = Data()
            if needZip64 {
                appendLE(UInt16(0x0001), to: &extra)
                appendLE(UInt16(16), to: &extra)
                appendLE(fileSize, to: &extra)
                appendLE(fileSize, to: &extra)
            }

            let localOffset = cursor
            var lfh = Data()
            appendLE(UInt32(0x0403_4B50), to: &lfh)
            appendLE(versionNeeded, to: &lfh)
            appendLE(UInt16(0x0800), to: &lfh) // UTF-8 filename flag
            appendLE(UInt16(0), to: &lfh)      // STORE
            appendLE(UInt16(0), to: &lfh)      // mod time
            appendLE(UInt16(0x5421), to: &lfh) // mod date
            appendLE(crc, to: &lfh)
            appendLE(needZip64 ? UInt32.max : UInt32(fileSize), to: &lfh)
            appendLE(needZip64 ? UInt32.max : UInt32(fileSize), to: &lfh)
            appendLE(UInt16(nameData.count), to: &lfh)
            appendLE(UInt16(extra.count), to: &lfh)
            lfh.append(nameData)
            lfh.append(extra)

            try handle.write(contentsOf: lfh)
            cursor += UInt64(lfh.count)

            // Stream file contents
            if fileSize > 0 {
                let reader = try FileHandle(forReadingFrom: item.fileURL)
                defer { try? reader.close() }
                while true {
                    let chunk = try reader.read(upToCount: chunkSize) ?? Data()
                    if chunk.isEmpty { break }
                    try handle.write(contentsOf: chunk)
                    cursor += UInt64(chunk.count)
                }
            }

            let posixMode: UInt32 = item.isExecutable ? 0o100755 : 0o100644
            records.append(CentralRecord(
                name: nameData,
                crc32: crc,
                size: fileSize,
                localHeaderOffset: localOffset,
                externalAttr: posixMode << 16
            ))
        }

        let cdOffset = cursor
        var cdSize: UInt64 = 0
        for rec in records {
            let needSize64 = rec.size >= 0xFFFF_FFFF
            let needOff64 = rec.localHeaderOffset >= 0xFFFF_FFFF
            let needZip64 = needSize64 || needOff64
            var extra = Data()
            if needZip64 {
                var body = Data()
                if needSize64 {
                    appendLE(rec.size, to: &body)
                    appendLE(rec.size, to: &body)
                }
                if needOff64 {
                    appendLE(rec.localHeaderOffset, to: &body)
                }
                appendLE(UInt16(0x0001), to: &extra)
                appendLE(UInt16(body.count), to: &extra)
                extra.append(body)
            }

            var cdh = Data()
            appendLE(UInt32(0x0201_4B50), to: &cdh)
            appendLE(UInt16((3 << 8) | (needZip64 ? 45 : 20)), to: &cdh) // Unix creator
            appendLE(UInt16(needZip64 ? 45 : 20), to: &cdh)
            appendLE(UInt16(0x0800), to: &cdh)
            appendLE(UInt16(0), to: &cdh)
            appendLE(UInt16(0), to: &cdh)
            appendLE(UInt16(0x5421), to: &cdh)
            appendLE(rec.crc32, to: &cdh)
            appendLE(needSize64 ? UInt32.max : UInt32(rec.size), to: &cdh)
            appendLE(needSize64 ? UInt32.max : UInt32(rec.size), to: &cdh)
            appendLE(UInt16(rec.name.count), to: &cdh)
            appendLE(UInt16(extra.count), to: &cdh)
            appendLE(UInt16(0), to: &cdh) // comment len
            appendLE(UInt16(0), to: &cdh) // disk start
            appendLE(UInt16(0), to: &cdh) // internal attr
            appendLE(rec.externalAttr, to: &cdh)
            appendLE(needOff64 ? UInt32.max : UInt32(rec.localHeaderOffset), to: &cdh)
            cdh.append(rec.name)
            cdh.append(extra)

            try handle.write(contentsOf: cdh)
            cdSize += UInt64(cdh.count)
        }

        let count64 = UInt64(records.count)
        let needZip64EOCD = count64 >= 0xFFFF || cdOffset >= 0xFFFF_FFFF || cdSize >= 0xFFFF_FFFF
        if needZip64EOCD {
            let zip64EOCDOffset = cdOffset + cdSize
            var z64 = Data()
            appendLE(UInt32(0x0606_4B50), to: &z64)
            appendLE(UInt64(44), to: &z64)
            appendLE(UInt16(45), to: &z64)
            appendLE(UInt16(45), to: &z64)
            appendLE(UInt32(0), to: &z64)
            appendLE(UInt32(0), to: &z64)
            appendLE(count64, to: &z64)
            appendLE(count64, to: &z64)
            appendLE(cdSize, to: &z64)
            appendLE(cdOffset, to: &z64)
            try handle.write(contentsOf: z64)

            var loc = Data()
            appendLE(UInt32(0x0706_4B50), to: &loc)
            appendLE(UInt32(0), to: &loc)
            appendLE(zip64EOCDOffset, to: &loc)
            appendLE(UInt32(1), to: &loc)
            try handle.write(contentsOf: loc)
        }

        var eocd = Data()
        appendLE(UInt32(0x0605_4B50), to: &eocd)
        appendLE(UInt16(0), to: &eocd)
        appendLE(UInt16(0), to: &eocd)
        appendLE(count64 >= 0xFFFF ? UInt16.max : UInt16(count64), to: &eocd)
        appendLE(count64 >= 0xFFFF ? UInt16.max : UInt16(count64), to: &eocd)
        appendLE(cdSize >= 0xFFFF_FFFF ? UInt32.max : UInt32(cdSize), to: &eocd)
        appendLE(cdOffset >= 0xFFFF_FFFF ? UInt32.max : UInt32(cdOffset), to: &eocd)
        appendLE(UInt16(0), to: &eocd)
        try handle.write(contentsOf: eocd)
        onProgress?(entries.count, entries.count)
    }

    private static func computeCRC32(of url: URL, chunkSize: Int) throws -> UInt32 {
        let reader = try FileHandle(forReadingFrom: url)
        defer { try? reader.close() }
        var crc = uLong(zlib.crc32(0, nil, 0))
        while true {
            let chunk = try reader.read(upToCount: chunkSize) ?? Data()
            if chunk.isEmpty { break }
            crc = chunk.withUnsafeBytes { raw in
                guard let base = raw.bindMemory(to: Bytef.self).baseAddress else { return crc }
                return zlib.crc32(crc, base, uInt(chunk.count))
            }
        }
        return UInt32(truncatingIfNeeded: crc)
    }

    private static func appendLE<T: FixedWidthInteger>(_ value: T, to data: inout Data) {
        var v = value.littleEndian
        withUnsafeBytes(of: &v) { data.append(contentsOf: $0) }
    }
}
