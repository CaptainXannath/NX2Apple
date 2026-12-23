import Foundation
import Darwin

/// How an on-device built game should be prepared for execution on iOS / iPadOS 26+.
public enum OnDeviceExecutionMode: String, CaseIterable, Identifiable, Sendable {
    /// Use direct JIT execution immediately if JIT is active; otherwise synthesize a no-JIT Mach-O
    /// framework and export an unsigned IPA for SideStore / LiveContainer / AltStore.
    case auto
    /// Build a direct-run JIT bundle in `Documents/BuiltGames/` (no IPA repacking or re-signing).
    case jitDirect
    /// Synthesize a lightweight ARM64 Mach-O framework (`loader: "FR"`) and pack `NX2Apple.ipa`
    /// for on-device signing via SideStore, LiveContainer, or AltStore.
    case ipaExport

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .auto: return "Auto (Hybrid)"
        case .jitDirect: return "Direct Run (JIT)"
        case .ipaExport: return "Export IPA (No JIT)"
        }
    }

    public var summary: String {
        switch self {
        case .auto: return "Runs immediately when JIT is active, and builds a SideStore-ready IPA for stock iOS."
        case .jitDirect: return "Builds into Documents/BuiltGames for immediate launch with StikDebug or TrollStore."
        case .ipaExport: return "Builds an unsigned Mach-O game framework and packs NX2Apple.ipa for SideStore or LiveContainer."
        }
    }
}

/// Live code-signing / JIT capability probe for the current iOS process.
public struct JITStatus: Equatable, Sendable {
    public let isAvailable: Bool
    public let detail: String

    public init(isAvailable: Bool, detail: String) {
        self.isAvailable = isAvailable
        self.detail = detail
    }

    private typealias CSOpsFn = @convention(c) (pid_t, UInt32, UnsafeMutableRawPointer?, Int) -> Int32

    /// Queries Darwin `csops(CS_OPS_STATUS)` for `CS_DEBUGGED (0x10000000)`.
    public static func current() -> JITStatus {
        #if os(macOS)
        return JITStatus(isAvailable: true, detail: "macOS allows unsigned executable memory directly.")
        #else
        let csOpsStatus: UInt32 = 0
        let csDebugged: UInt32 = 0x1000_0000
        guard let sym = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "csops") else {
            return JITStatus(isAvailable: false, detail: "Stock iOS mode (SideStore / LiveContainer IPA export).")
        }
        let fn = unsafeBitCast(sym, to: CSOpsFn.self)
        var flags: UInt32 = 0
        let rc = fn(getpid(), csOpsStatus, &flags, MemoryLayout<UInt32>.size)
        if rc == 0 && (flags & csDebugged) != 0 {
            return JITStatus(isAvailable: true, detail: "JIT active (CS_DEBUGGED). Direct-run builds launch immediately.")
        }
        return JITStatus(isAvailable: false, detail: "JIT not active. Use IPA export with SideStore or LiveContainer, or enable JIT via StikDebug.")
        #endif
    }
}
