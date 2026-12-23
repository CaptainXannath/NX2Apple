import Foundation
#if canImport(Metal)
import Metal
#endif

/// Validates and optionally pre-compiles translated `.metal` MSL sources inside a `DMROMFS1`
/// shader image (`b-<chain>.img`) using Apple's built-in on-device Metal compiler.
public enum MetalShaderPrewarmer {
    public struct Summary: Equatable, Sendable {
        public let totalSources: Int
        public let compiledOK: Int
        public let failed: Int
        public let sampleErrors: [String]
    }

    /// Reads all `.metal` files from a `DMROMFS1` image and compiles a sample (or all) with
    /// `MTLDevice.makeLibrary(source:options:)` to warm Apple's system Metal shader cache.
    public static func prewarm(
        shaderImageURL: URL,
        maxShaders: Int = 256,
        cancel: BuilderCancelToken? = nil,
        onProgress: (@Sendable (Int, Int) -> Void)? = nil
    ) -> Summary {
        #if canImport(Metal)
        guard let device = MTLCreateSystemDefaultDevice() else {
            return Summary(totalSources: 0, compiledOK: 0, failed: 0, sampleErrors: ["No Metal device available."])
        }
        guard let entries = readMetalEntries(from: shaderImageURL) else {
            return Summary(totalSources: 0, compiledOK: 0, failed: 0, sampleErrors: ["Could not read DMROMFS1 shader image."])
        }

        let target = Array(entries.prefix(maxShaders))
        let opts = MTLCompileOptions()
        opts.preserveInvariance = true

        var ok = 0
        var fail = 0
        var errs: [String] = []

        for (i, item) in target.enumerated() {
            if cancel?.isCancelled == true { break }
            if i == 0 || i % 16 == 0 || i + 1 == target.count {
                onProgress?(i + 1, target.count)
            }
            do {
                _ = try device.makeLibrary(source: item.source, options: opts)
                ok += 1
            } catch {
                fail += 1
                if errs.count < 5 {
                    errs.append("\(item.name): \(error.localizedDescription)")
                }
            }
        }
        return Summary(totalSources: entries.count, compiledOK: ok, failed: fail, sampleErrors: errs)
        #else
        return Summary(totalSources: 0, compiledOK: 0, failed: 0, sampleErrors: [])
        #endif
    }

    /// Minimal `DMROMFS1` reader extracting `(name, UTF-8 source)` for every `*.metal` file.
    static func readMetalEntries(from url: URL) -> [(name: String, source: String)]? {
        guard let fh = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? fh.close() }
        guard let hdr = try? fh.read(upToCount: 32), hdr.count == 32 else { return nil }
        guard String(decoding: hdr[0..<8], as: UTF8.self) == "DMROMFS1" else { return nil }

        func u64(_ d: Data, _ off: Int) -> UInt64 {
            d.subdata(in: off..<(off + 8)).withUnsafeBytes { $0.loadUnaligned(as: UInt64.self).littleEndian }
        }
        func u32(_ d: Data, _ off: Int) -> UInt32 {
            d.subdata(in: off..<(off + 4)).withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
        }
        func u16(_ d: Data, _ off: Int) -> UInt16 {
            d.subdata(in: off..<(off + 2)).withUnsafeBytes { $0.loadUnaligned(as: UInt16.self).littleEndian }
        }

        let indexOff = u64(hdr, 8)
        let indexLen = Int(u64(hdr, 16))
        let count = Int(u64(hdr, 24))
        guard count > 0, indexLen >= count * 24 else { return nil }

        try? fh.seek(toOffset: indexOff)
        guard let idx = try? fh.read(upToCount: indexLen), idx.count == indexLen else { return nil }
        let namesStart = count * 24

        var out: [(String, String)] = []
        for i in 1..<count {
            let base = i * 24
            let kind = idx[base + 22]
            if kind != 0 { continue } // regular files only
            let fileOff = u64(idx, base)
            let fileSize = Int(u64(idx, base + 8))
            let nameOff = Int(u32(idx, base + 16))
            let nameLen = Int(u16(idx, base + 20))
            let ns = namesStart + nameOff
            guard ns + nameLen <= idx.count else { continue }
            let name = String(decoding: idx[ns..<(ns + nameLen)], as: UTF8.self)
            guard name.hasSuffix(".metal"), fileSize > 0, fileSize < (16 << 20) else { continue }
            try? fh.seek(toOffset: fileOff)
            if let data = try? fh.read(upToCount: fileSize), let src = String(data: data, encoding: .utf8) {
                out.append((name, src))
            }
        }
        return out
    }
}
