import Foundation
import Darwin

public struct BuilderInspectRequest: Encodable, Sendable {
    public var inputPath: String
    public var keysPath: String?
    public var profilesDir: String?

    enum CodingKeys: String, CodingKey {
        case inputPath = "input_path"
        case keysPath = "keys_path"
        case profilesDir = "profiles_dir"
    }

    public init(inputPath: String, keysPath: String? = nil, profilesDir: String? = nil) {
        self.inputPath = inputPath
        self.keysPath = keysPath
        self.profilesDir = profilesDir
    }
}

public struct BuilderInspectResult: Decodable, Equatable, Sendable {
    public var titleID: String
    public var name: String
    public var displayVersion: String
    public var packageVersion: String
    public var console: String
    public var inputKind: String
    public var needsKeys: Bool
    public var hasProfile: Bool
    public var profileDir: String?
    public var baseFile: String?
    public var updateFiles: [String]
    public var dlcFiles: [String]
    public var notes: [String]

    enum CodingKeys: String, CodingKey {
        case name, console, notes
        case titleID = "title_id"
        case displayVersion = "display_version"
        case packageVersion = "package_version"
        case inputKind = "input_kind"
        case needsKeys = "needs_keys"
        case hasProfile = "has_profile"
        case profileDir = "profile_dir"
        case baseFile = "base_file"
        case updateFiles = "update_files"
        case dlcFiles = "dlc_files"
    }
}

public struct BuilderBuildRequest: Encodable, Sendable {
    public var inputPath: String
    public var keysPath: String?
    public var updatePaths: [String]
    public var profilesDir: String?
    public var patchTablePath: String?
    public var documentsDir: String
    public var workDir: String
    public var chain: String?
    public var mode: String
    public var threads: Int?

    enum CodingKeys: String, CodingKey {
        case chain, mode, threads
        case inputPath = "input_path"
        case keysPath = "keys_path"
        case updatePaths = "update_paths"
        case profilesDir = "profiles_dir"
        case patchTablePath = "patch_table_path"
        case documentsDir = "documents_dir"
        case workDir = "work_dir"
    }

    public init(inputPath: String, keysPath: String? = nil, updatePaths: [String] = [],
                profilesDir: String? = nil, patchTablePath: String? = nil,
                documentsDir: String, workDir: String, chain: String? = nil,
                mode: String = "hybrid", threads: Int? = 2) {
        self.inputPath = inputPath
        self.keysPath = keysPath
        self.updatePaths = updatePaths
        self.profilesDir = profilesDir
        self.patchTablePath = patchTablePath
        self.documentsDir = documentsDir
        self.workDir = workDir
        self.chain = chain
        self.mode = mode
        self.threads = threads
    }
}

public struct BuilderBuildResult: Decodable, Equatable, Sendable {
    public var titleID: String
    public var name: String
    public var displayVersion: String
    public var packageVersion: String
    public var console: String
    public var chain: String
    public var loader: String
    public var romfsPath: String
    public var romfsIdentity: String
    public var jitBundleDir: String?
    public var frameworkDir: String?
    public var shaderImgPath: String
    public var shadersTranslated: Int
    public var shadersFailed: Int
    public var notes: [String]

    enum CodingKeys: String, CodingKey {
        case name, console, chain, loader, notes
        case titleID = "title_id"
        case displayVersion = "display_version"
        case packageVersion = "package_version"
        case romfsPath = "romfs_path"
        case romfsIdentity = "romfs_identity"
        case jitBundleDir = "jit_bundle_dir"
        case frameworkDir = "framework_dir"
        case shaderImgPath = "shader_img_path"
        case shadersTranslated = "shaders_translated"
        case shadersFailed = "shaders_failed"
    }
}

public struct BuilderProgressEvent: Decodable, Equatable, Sendable {
    public var stage: String
    public var step: String
    public var done: UInt64
    public var total: UInt64
    public var fraction: Double
    public var message: String
}

public enum NativeBuilderError: LocalizedError, Equatable, Sendable {
    case coreNotLinked
    case encodingFailed(String)
    case decodingFailed(String)
    case buildFailed(String)
    case cancelled

    public var errorDescription: String? {
        switch self {
        case .coreNotLinked:
            return "The embedded Rust builder core (NXBuilderIOS) is not linked into this build."
        case .encodingFailed(let msg): return "Invalid builder request: \(msg)"
        case .decodingFailed(let msg): return "Invalid builder response: \(msg)"
        case .buildFailed(let msg): return msg
        case .cancelled: return "Build cancelled."
        }
    }
}

/// Thread-safe cancellation token shared with `nxbuilder_build_game`.
public final class BuilderCancelToken: @unchecked Sendable {
    private let flag: UnsafeMutablePointer<Int32>

    public init() {
        flag = UnsafeMutablePointer<Int32>.allocate(capacity: 1)
        flag.initialize(to: 0)
    }

    deinit {
        flag.deallocate()
    }

    public func cancel() {
        flag.pointee = 1
    }

    public var isCancelled: Bool {
        flag.pointee != 0
    }

    fileprivate var rawPointer: UnsafePointer<Int32> {
        UnsafePointer(flag)
    }
}

/// Dynamic C-ABI bridge to `libnxbuilder_ios.a` (`NXBuilderIOS.xcframework`).
/// Uses `dlsym(RTLD_DEFAULT, ...)` so `ShellBuilder` compiles cleanly in both Xcode app builds
/// (where `NXBuilderIOS.xcframework` is linked) and macOS `swift test` runs.
public protocol BuilderBackend: Sendable {
    var coreVersion: String? { get }
    func inspect(_ request: BuilderInspectRequest) throws -> BuilderInspectResult
    func build(_ request: BuilderBuildRequest, cancel: BuilderCancelToken,
               onProgress: @escaping @Sendable (BuilderProgressEvent) -> Void) throws -> BuilderBuildResult
}

public struct NativeBuilderBridge: BuilderBackend {
    public static let shared = NativeBuilderBridge()

    private typealias VersionFn = @convention(c) () -> UnsafePointer<CChar>?
    private typealias FreeFn = @convention(c) (UnsafeMutablePointer<CChar>?) -> Void
    private typealias InspectFn = @convention(c) (
        UnsafePointer<CChar>,
        UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>,
        UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>
    ) -> Int32
    private typealias ProgressCb = @convention(c) (UnsafePointer<CChar>?, UnsafeMutableRawPointer?) -> Void
    private typealias BuildFn = @convention(c) (
        UnsafePointer<CChar>,
        ProgressCb?,
        UnsafePointer<Int32>?,
        UnsafeMutableRawPointer?,
        UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>,
        UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>
    ) -> Int32

    private static let rtldDefault = UnsafeMutableRawPointer(bitPattern: -2)

    public init() {}

    public var coreVersion: String? {
        guard let sym = dlsym(Self.rtldDefault, "nxbuilder_version") else { return nil }
        let fn = unsafeBitCast(sym, to: VersionFn.self)
        guard let ptr = fn() else { return nil }
        return String(cString: ptr)
    }

    private func freeString(_ ptr: UnsafeMutablePointer<CChar>?) {
        guard let ptr, let sym = dlsym(Self.rtldDefault, "nxbuilder_free_string") else { return }
        let fn = unsafeBitCast(sym, to: FreeFn.self)
        fn(ptr)
    }

    public func inspect(_ request: BuilderInspectRequest) throws -> BuilderInspectResult {
        guard let sym = dlsym(Self.rtldDefault, "nxbuilder_inspect") else {
            throw NativeBuilderError.coreNotLinked
        }
        let fn = unsafeBitCast(sym, to: InspectFn.self)
        let reqData: Data
        do { reqData = try JSONEncoder().encode(request) }
        catch { throw NativeBuilderError.encodingFailed(error.localizedDescription) }
        guard let reqString = String(data: reqData, encoding: .utf8) else {
            throw NativeBuilderError.encodingFailed("UTF-8 encoding failed")
        }

        var outPtr: UnsafeMutablePointer<CChar>?
        var errPtr: UnsafeMutablePointer<CChar>?
        let rc = reqString.withCString { cstr in
            fn(cstr, &outPtr, &errPtr)
        }
        defer {
            freeString(outPtr)
            freeString(errPtr)
        }

        if rc != 0 {
            let msg = errPtr.map { String(cString: $0) } ?? "Inspection failed (code \(rc))"
            throw NativeBuilderError.buildFailed(msg)
        }
        guard let outPtr, let jsonData = String(cString: outPtr).data(using: .utf8) else {
            throw NativeBuilderError.decodingFailed("Empty response from nxbuilder_inspect")
        }
        do { return try JSONDecoder().decode(BuilderInspectResult.self, from: jsonData) }
        catch { throw NativeBuilderError.decodingFailed(error.localizedDescription) }
    }

    private final class CallbackBox: @unchecked Sendable {
        let handler: @Sendable (BuilderProgressEvent) -> Void
        init(_ handler: @escaping @Sendable (BuilderProgressEvent) -> Void) { self.handler = handler }
    }

    public func build(_ request: BuilderBuildRequest, cancel: BuilderCancelToken,
                      onProgress: @escaping @Sendable (BuilderProgressEvent) -> Void) throws -> BuilderBuildResult {
        guard let sym = dlsym(Self.rtldDefault, "nxbuilder_build_game") else {
            throw NativeBuilderError.coreNotLinked
        }
        let fn = unsafeBitCast(sym, to: BuildFn.self)
        let reqData: Data
        do { reqData = try JSONEncoder().encode(request) }
        catch { throw NativeBuilderError.encodingFailed(error.localizedDescription) }
        guard let reqString = String(data: reqData, encoding: .utf8) else {
            throw NativeBuilderError.encodingFailed("UTF-8 encoding failed")
        }

        let box = CallbackBox(onProgress)
        let boxPtr = Unmanaged.passRetained(box).toOpaque()
        defer { Unmanaged<CallbackBox>.fromOpaque(boxPtr).release() }

        let trampoline: ProgressCb = { cjson, rawCtx in
            guard let cjson, let rawCtx else { return }
            let box = Unmanaged<CallbackBox>.fromOpaque(rawCtx).takeUnretainedValue()
            if let data = String(cString: cjson).data(using: .utf8),
               let ev = try? JSONDecoder().decode(BuilderProgressEvent.self, from: data) {
                box.handler(ev)
            }
        }

        var outPtr: UnsafeMutablePointer<CChar>?
        var errPtr: UnsafeMutablePointer<CChar>?
        let rc = reqString.withCString { cstr in
            fn(cstr, trampoline, cancel.rawPointer, boxPtr, &outPtr, &errPtr)
        }
        defer {
            freeString(outPtr)
            freeString(errPtr)
        }

        if cancel.isCancelled {
            throw NativeBuilderError.cancelled
        }
        if rc != 0 {
            let msg = errPtr.map { String(cString: $0) } ?? "Build failed (code \(rc))"
            throw NativeBuilderError.buildFailed(msg)
        }
        guard let outPtr, let jsonData = String(cString: outPtr).data(using: .utf8) else {
            throw NativeBuilderError.decodingFailed("Empty response from nxbuilder_build_game")
        }
        do { return try JSONDecoder().decode(BuilderBuildResult.self, from: jsonData) }
        catch { throw NativeBuilderError.decodingFailed(error.localizedDescription) }
    }
}
