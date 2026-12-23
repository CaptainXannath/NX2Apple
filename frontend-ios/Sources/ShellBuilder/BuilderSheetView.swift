import SwiftUI
import UniformTypeIdentifiers
import ShellUI

/// Native iOS 26 SwiftUI sheet for converting Switch / Switch 2 game dumps directly on-device.
public struct BuilderSheetView: View {
    @Bindable private var coordinator: OnDeviceBuildCoordinator
    @Environment(\.dismiss) private var dismiss

    @State private var pickingGame = false
    @State private var pickingKeys = false
    @State private var pickingUpdate = false
    @State private var showLogs = false

    public init(coordinator: OnDeviceBuildCoordinator) {
        self.coordinator = coordinator
    }

    public var body: some View {
        NavigationStack {
            Form {
                statusSection
                inputSection
                modeSection
                actionSection
                if !coordinator.logs.isEmpty {
                    logSection
                }
            }
            .navigationTitle("Build Game on iOS")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                        .disabled(coordinator.isBusy)
                        .accessibilityIdentifier("builder.close")
                }
            }
        }
        .preferredColorScheme(.dark)
        .tint(ShellPalette.cream)
        .onAppear { coordinator.refreshJITStatus() }
        .fileImporter(
            isPresented: $pickingGame,
            allowedContentTypes: [.folder, .item],
            allowsMultipleSelection: false
        ) { result in
            if case .success(let urls) = result, let first = urls.first {
                coordinator.selectInput(first)
            }
        }
        .fileImporter(
            isPresented: $pickingKeys,
            allowedContentTypes: [.data, .plainText, .item],
            allowsMultipleSelection: false
        ) { result in
            if case .success(let urls) = result, let first = urls.first {
                coordinator.importKeys(from: first)
            }
        }
        .fileImporter(
            isPresented: $pickingUpdate,
            allowedContentTypes: [.item],
            allowsMultipleSelection: true
        ) { result in
            if case .success(let urls) = result {
                for u in urls { coordinator.addUpdateFile(u) }
            }
        }
    }

    private var statusSection: some View {
        Section("Device Runtime") {
            HStack(spacing: 12) {
                Image(systemName: coordinator.jitStatus.isAvailable ? "bolt.circle.fill" : "shippingbox.circle.fill")
                    .font(.title2)
                    .foregroundStyle(coordinator.jitStatus.isAvailable ? .green : ShellPalette.cream)
                VStack(alignment: .leading, spacing: 2) {
                    Text(coordinator.jitStatus.isAvailable ? "JIT Active — Direct Run Ready" : "Stock iOS — SideStore / LiveContainer IPA Mode")
                        .font(.subheadline.weight(.semibold))
                    Text(coordinator.jitStatus.detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if let ver = coordinator.coreVersion {
                LabeledContent("Builder Core", value: ver)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                Text("Builder Core (NXBuilderIOS) is not linked in this preview build.")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
        }
    }

    private var inputSection: some View {
        Section("Game Files") {
            Button {
                pickingGame = true
            } label: {
                LabeledContent("Game Package or Folder") {
                    Text(coordinator.selectedInputURL?.lastPathComponent ?? "Choose…")
                        .foregroundStyle(coordinator.selectedInputURL == nil ? .secondary : .primary)
                        .lineLimit(1)
                }
            }
            .disabled(coordinator.isBusy)

            if let insp = coordinator.inspection {
                VStack(alignment: .leading, spacing: 4) {
                    Text(insp.name).font(.headline)
                    HStack(spacing: 8) {
                        Text(insp.titleID.isEmpty ? "Keys needed" : insp.titleID)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                        Text(insp.console == "switch2" ? "Switch 2" : "Switch")
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6).padding(.vertical, 2)
                            .background(.white.opacity(0.12), in: Capsule())
                        Text(insp.hasProfile ? "Profile Ready" : "Provisional")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(insp.hasProfile ? .green : .orange)
                    }
                }
                .padding(.vertical, 2)
            }

            Button {
                pickingKeys = true
            } label: {
                LabeledContent("prod.keys") {
                    Text(coordinator.savedKeysURL != nil ? "Saved" : "Choose…")
                        .foregroundStyle(coordinator.savedKeysURL != nil ? .green : .secondary)
                }
            }
            .disabled(coordinator.isBusy)

            Button {
                pickingUpdate = true
            } label: {
                LabeledContent("Updates (Optional)") {
                    Text(coordinator.selectedUpdateURLs.isEmpty ? "None" : "\(coordinator.selectedUpdateURLs.count) file(s)")
                        .foregroundStyle(.secondary)
                }
            }
            .disabled(coordinator.isBusy)
        }
    }

    private var modeSection: some View {
        Section("Build Mode") {
            Picker("Output", selection: $coordinator.executionMode) {
                ForEach(OnDeviceExecutionMode.allCases) { mode in
                    Text(mode.title).tag(mode)
                }
            }
            .disabled(coordinator.isBusy)
            Text(coordinator.executionMode.summary)
                .font(.caption)
                .foregroundStyle(.secondary)

            Toggle("Pre-warm Apple Metal shaders during build", isOn: $coordinator.prewarmMetalShaders)
                .disabled(coordinator.isBusy)
        }
    }

    private var actionSection: some View {
        Section("Progress") {
            switch coordinator.phase {
            case .idle:
                Button {
                    coordinator.startBuild()
                } label: {
                    HStack {
                        Spacer()
                        Label("Build Game on This Device", systemImage: "hammer.fill")
                            .font(.headline)
                        Spacer()
                    }
                }
                .disabled(!coordinator.canStartBuild)
                .accessibilityIdentifier("builder.start")

            case .inspecting:
                HStack(spacing: 12) {
                    ProgressView()
                    Text("Inspecting game package…")
                }

            case .building(let stage, let message, let fraction):
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text(stage.capitalized).font(.subheadline.weight(.semibold))
                        Spacer()
                        Text("\(Int(fraction * 100))%").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                    }
                    ProgressView(value: min(max(fraction, 0), 1))
                    Text(message).font(.caption).foregroundStyle(.secondary)
                    Button("Cancel Build", role: .destructive) {
                        coordinator.cancelBuild()
                    }
                    .padding(.top, 4)
                }

            case .packingIPA(let done, let total):
                VStack(alignment: .leading, spacing: 8) {
                    Text("Packing NX2Apple.ipa…").font(.subheadline.weight(.semibold))
                    ProgressView(value: Double(done), total: Double(max(total, 1)))
                    Text("\(done) / \(total) files").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                }

            case .succeeded(let result, let ipa):
                VStack(alignment: .leading, spacing: 10) {
                    Label("Built \(result.name)", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                        .font(.headline)
                    Text("\(result.shadersTranslated) shaders translated to Metal source.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    if let ipa {
                        ShareLink(item: ipa) {
                            Label("Share / Save NX2Apple.ipa", systemImage: "square.and.arrow.up")
                        }
                        Button {
                            coordinator.openInSideloader("sidestore")
                        } label: {
                            Label("Install in SideStore", systemImage: "arrow.down.app.fill")
                        }
                        Button {
                            coordinator.openInSideloader("livecontainer")
                        } label: {
                            Label("Open in LiveContainer", systemImage: "cube.box.fill")
                        }
                    } else if result.frameworkDir != nil {
                        Button {
                            coordinator.exportIPANow()
                        } label: {
                            Label("Pack NX2Apple.ipa for SideStore / LiveContainer", systemImage: "shippingbox.fill")
                        }
                    }

                    Button("Done") { dismiss() }
                        .buttonStyle(.borderedProminent)
                }

            case .failed(let message):
                VStack(alignment: .leading, spacing: 8) {
                    Label("Build Failed", systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(.red)
                        .font(.headline)
                    Text(message)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Button("Try Again") {
                        coordinator.startBuild()
                    }
                    .disabled(!coordinator.canStartBuild)
                }
            }
        }
    }

    private var logSection: some View {
        Section {
            DisclosureGroup("Build Log (\(coordinator.logs.count))", isExpanded: $showLogs) {
                ScrollView {
                    Text(coordinator.logs.joined(separator: "\n"))
                        .font(.system(.caption2, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
                .frame(maxHeight: 220)
            }
        }
    }
}
