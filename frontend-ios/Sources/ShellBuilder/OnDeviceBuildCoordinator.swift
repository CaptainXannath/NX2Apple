import Foundation
import Observation
#if canImport(UIKit)
import UIKit
#endif

/// Observable state machine driving an on-device iOS / iPadOS game build inside `DmShell`.
@MainActor @Observable public final class OnDeviceBuildCoordinator {
    public enum Phase: Equatable, Sendable {
        case idle
        case inspecting
        case building(stage: String, message: String, fraction: Double)
        case packingIPA(done: Int, total: Int)
        case succeeded(BuilderBuildResult, exportedIPA: URL?)
        case failed(String)
    }

    public var executionMode: OnDeviceExecutionMode = .auto
    public var prewarmMetalShaders: Bool = false
    public private(set) var jitStatus: JITStatus = JITStatus.current()
    public private(set) var coreVersion: String?
    public private(set) var savedKeysURL: URL?
    public private(set) var selectedInputURL: URL?
    public private(set) var selectedUpdateURLs: [URL] = []
    public private(set) var inspection: BuilderInspectResult?
    public private(set) var phase: Phase = .idle
    public private(set) var logs: [String] = []
    public private(set) var exportedIPAURL: URL?

    @ObservationIgnored private let backend: any BuilderBackend
    @ObservationIgnored private let documentsURL: URL
    @ObservationIgnored private let cachesURL: URL
    @ObservationIgnored private let profilesURL: URL?
    @ObservationIgnored private let chainVersion: String?
    @ObservationIgnored private let shellBundleURL: URL
    @ObservationIgnored private let onLibraryChanged: @MainActor () -> Void
    @ObservationIgnored private var cancelToken: BuilderCancelToken?
    @ObservationIgnored private var activeTask: Task<Void, Never>?
    @ObservationIgnored private var activeScopedURLs: [URL] = []

    public init(
        backend: any BuilderBackend = NativeBuilderBridge.shared,
        documentsURL: URL = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first ?? FileManager.default.temporaryDirectory,
        cachesURL: URL = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first ?? FileManager.default.temporaryDirectory,
        profilesURL: URL? = Bundle.main.resourceURL?.appendingPathComponent("profiles", isDirectory: true),
        chainVersion: String? = Bundle.main.object(forInfoDictionaryKey: "DMChain") as? String,
        shellBundleURL: URL = Bundle.main.bundleURL,
        onLibraryChanged: @escaping @MainActor () -> Void = {}
    ) {
        self.backend = backend
        self.documentsURL = documentsURL
        self.cachesURL = cachesURL
        self.profilesURL = profilesURL
        self.chainVersion = chainVersion
        self.shellBundleURL = shellBundleURL
        self.onLibraryChanged = onLibraryChanged
        self.coreVersion = backend.coreVersion
        self.savedKeysURL = Self.existingKeysURL(in: documentsURL)
    }

    deinit {
        for url in activeScopedURLs {
            url.stopAccessingSecurityScopedResource()
        }
    }

    public var isBusy: Bool {
        switch phase {
        case .inspecting, .building, .packingIPA: return true
        default: return false
        }
    }

    public var canStartBuild: Bool {
        guard !isBusy, selectedInputURL != nil else { return false }
        if let insp = inspection, insp.needsKeys && savedKeysURL == nil { return false }
        return true
    }

    public func refreshJITStatus() {
        jitStatus = JITStatus.current()
    }

    private static func keysDestination(in docs: URL) -> URL {
        docs.appendingPathComponent("Keys/prod.keys")
    }

    private static func existingKeysURL(in docs: URL) -> URL? {
        let p = keysDestination(in: docs)
        return FileManager.default.fileExists(atPath: p.path) ? p : nil
    }

    /// Copies the picked `prod.keys` into `Documents/Keys/prod.keys` so future builds reuse it automatically.
    public func importKeys(from pickedURL: URL) {
        let scoped = pickedURL.startAccessingSecurityScopedResource()
        defer { if scoped { pickedURL.stopAccessingSecurityScopedResource() } }

        let dst = Self.keysDestination(in: documentsURL)
        do {
            try FileManager.default.createDirectory(at: dst.deletingLastPathComponent(), withIntermediateDirectories: true)
            if FileManager.default.fileExists(atPath: dst.path) {
                try FileManager.default.removeItem(at: dst)
            }
            try FileManager.default.copyItem(at: pickedURL, to: dst)
            savedKeysURL = dst
            appendLog("Saved prod.keys to Documents/Keys/prod.keys")
            if let input = selectedInputURL {
                inspectInput(input)
            }
        } catch {
            phase = .failed("Could not save prod.keys: \(error.localizedDescription)")
        }
    }

    public func selectInput(_ url: URL) {
        releaseSecurityScopes()
        if url.startAccessingSecurityScopedResource() {
            activeScopedURLs.append(url)
        }
        selectedInputURL = url
        selectedUpdateURLs = []
        inspection = nil
        exportedIPAURL = nil
        appendLog("Selected input: \(url.lastPathComponent)")
        inspectInput(url)
    }

    public func addUpdateFile(_ url: URL) {
        if url.startAccessingSecurityScopedResource() {
            activeScopedURLs.append(url)
        }
        if !selectedUpdateURLs.contains(url) {
            selectedUpdateURLs.append(url)
            appendLog("Added update: \(url.lastPathComponent)")
        }
    }

    private func releaseSecurityScopes() {
        for url in activeScopedURLs {
            url.stopAccessingSecurityScopedResource()
        }
        activeScopedURLs.removeAll()
    }

    public func inspectInput(_ url: URL) {
        let req = BuilderInspectRequest(
            inputPath: url.path,
            keysPath: savedKeysURL?.path,
            profilesDir: profilesURL?.path
        )
        phase = .inspecting
        let backend = self.backend
        Task {
            do {
                let res = try await Task.detached(priority: .userInitiated) {
                    try backend.inspect(req)
                }.value
                self.inspection = res
                self.phase = .idle
                self.appendLog("Identified \(res.name) [\(res.titleID)] (\(res.console), \(res.inputKind))")
            } catch {
                self.phase = .failed(error.localizedDescription)
                self.appendLog("Inspect error: \(error.localizedDescription)")
            }
        }
    }

    public func startBuild() {
        guard let input = selectedInputURL, !isBusy else { return }
        refreshJITStatus()

        let effectiveMode: String
        let shouldPackIPA: Bool
        switch executionMode {
        case .auto:
            effectiveMode = "hybrid"
            shouldPackIPA = !jitStatus.isAvailable
        case .jitDirect:
            effectiveMode = "jit"
            shouldPackIPA = false
        case .ipaExport:
            effectiveMode = "framework"
            shouldPackIPA = true
        }

        let workDir = cachesURL.appendingPathComponent("NXBuilderWork", isDirectory: true)
        let req = BuilderBuildRequest(
            inputPath: input.path,
            keysPath: savedKeysURL?.path,
            updatePaths: selectedUpdateURLs.map(\.path),
            profilesDir: profilesURL?.path,
            patchTablePath: profilesURL?.appendingPathComponent("patches.tsv").path,
            documentsDir: documentsURL.path,
            workDir: workDir.path,
            chain: chainVersion,
            mode: effectiveMode,
            threads: 2
        )

        let token = BuilderCancelToken()
        cancelToken = token
        exportedIPAURL = nil
        logs.removeAll()
        appendLog("Starting on-device build (mode: \(executionMode.title), JIT: \(jitStatus.isAvailable ? "active" : "inactive"))")
        phase = .building(stage: "extract", message: "Starting build…", fraction: 0.0)

        let backend = self.backend
        let prewarm = self.prewarmMetalShaders
        let docs = self.documentsURL
        let shellURL = self.shellBundleURL

        activeTask = Task {
            do {
                let result = try await Task.detached(priority: .userInitiated) { [weak self] () -> BuilderBuildResult in
                    try backend.build(req, cancel: token) { event in
                        Task { @MainActor [weak self] in
                            self?.phase = .building(stage: event.stage, message: event.message, fraction: event.fraction)
                        }
                    }
                }.value

                self.appendLog("Built \(result.name) (\(result.shadersTranslated) shaders translated, \(result.shadersFailed) skipped)")
                for note in result.notes {
                    self.appendLog(note)
                }

                if prewarm && !token.isCancelled {
                    self.phase = .building(stage: "metal", message: "Pre-warming Apple Metal shaders…", fraction: 0.0)
                    let shaderImg = URL(fileURLWithPath: result.shaderImgPath)
                    let warmSummary = await Task.detached(priority: .utility) { [weak self] in
                        MetalShaderPrewarmer.prewarm(shaderImageURL: shaderImg, cancel: token) { done, total in
                            let frac = total > 0 ? Double(done) / Double(total) : 0
                            Task { @MainActor [weak self] in
                                self?.phase = .building(stage: "metal", message: "Compiling Metal shaders (\(done)/\(total))", fraction: frac)
                            }
                        }
                    }.value
                    self.appendLog("Metal pre-warm: \(warmSummary.compiledOK)/\(warmSummary.totalSources) OK (\(warmSummary.failed) failed)")
                }

                var finalIPA: URL? = nil
                if shouldPackIPA && !token.isCancelled {
                    finalIPA = try await self.packIPANow(documents: docs, shellURL: shellURL)
                }

                self.exportedIPAURL = finalIPA
                self.phase = .succeeded(result, exportedIPA: finalIPA)
                self.onLibraryChanged()
            } catch {
                self.phase = .failed(error.localizedDescription)
                self.appendLog("Build stopped: \(error.localizedDescription)")
            }
            self.cancelToken = nil
        }
    }

    public func exportIPANow() {
        guard !isBusy else { return }
        let docs = documentsURL
        let shellURL = shellBundleURL
        Task {
            do {
                let ipa = try await packIPANow(documents: docs, shellURL: shellURL)
                self.exportedIPAURL = ipa
                if case .succeeded(let res, _) = self.phase {
                    self.phase = .succeeded(res, exportedIPA: ipa)
                } else {
                    self.phase = .idle
                }
            } catch {
                self.phase = .failed(error.localizedDescription)
                self.appendLog("IPA export failed: \(error.localizedDescription)")
            }
        }
    }

    private func packIPANow(documents: URL, shellURL: URL) async throws -> URL {
        let frameworksDir = documents.appendingPathComponent("BuiltFrameworks", isDirectory: true)
        let outIPA = documents.appendingPathComponent("export/NX2Apple.ipa")
        phase = .packingIPA(done: 0, total: 1)
        appendLog("Packing NX2Apple.ipa with BuiltFrameworks…")
        let summary = try await Task.detached(priority: .userInitiated) { [weak self] in
            try IPAPackager.packShellIPA(
                shellAppURL: shellURL,
                extraFrameworksDir: frameworksDir,
                outputIPAURL: outIPA
            ) { done, total in
                Task { @MainActor [weak self] in
                    self?.phase = .packingIPA(done: done, total: total)
                }
            }
        }.value
        appendLog("Packed \(summary.ipaURL.lastPathComponent): \(summary.fileCount) files, \(ByteCountFormatter.string(fromByteCount: Int64(summary.byteSize), countStyle: .file))")
        return summary.ipaURL
    }

    public func cancelBuild() {
        cancelToken?.cancel()
        appendLog("Cancellation requested…")
    }

    /// Opens the exported IPA in SideStore or LiveContainer via URL scheme when installed on-device.
    public func openInSideloader(_ scheme: String) {
        #if canImport(UIKit)
        guard let ipa = exportedIPAURL else { return }
        guard let encoded = ipa.absoluteString.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed),
              let url = URL(string: "\(scheme)://install?url=\(encoded)") else { return }
        UIApplication.shared.open(url)
        #endif
    }

    public func appendLog(_ line: String) {
        let stamp = DateFormatter.localizedString(from: Date(), dateStyle: .none, timeStyle: .medium)
        logs.append("[\(stamp)] \(line)")
        if logs.count > 400 {
            logs.removeFirst(logs.count - 400)
        }
    }
}
