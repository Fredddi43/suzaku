import AppKit
import SafariServices
import SwiftUI

private let extensionBundleIdentifier = "com.lipphardt.suzaku.safari-mac.extension"

private enum ExtensionStatus {
    case checking
    case enabled
    case disabled
    case unavailable
}

struct ContentView: View {
    @State private var status: ExtensionStatus = .checking
    @State private var openSettingsError: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            HStack(spacing: 14) {
                Image(nsImage: NSApplication.shared.applicationIconImage)
                    .resizable()
                    .frame(width: 56, height: 56)
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 4) {
                    Text("Suzaku Clipper for Safari")
                        .font(.title2.weight(.semibold))
                    Text("Capture images, videos, screenshots, and bookmarks into Suzaku Desktop.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            }

            HStack(spacing: 10) {
                statusIndicator
                Spacer()
                Button("Refresh") {
                    refreshExtensionState()
                }
                .controlSize(.small)
            }
            .padding(12)
            .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 10))

            VStack(alignment: .leading, spacing: 8) {
                Text("Getting Started")
                    .font(.headline)
                instructionRow(
                    number: "1",
                    text: "Open Safari Extensions Settings, enable Suzaku Clipper, and choose \"Always Allow on Every Website\" so clipping works on any tab without repeated prompts."
                )
                instructionRow(
                    number: "2",
                    text: "Run Suzaku Desktop on this Mac — Suzaku Clipper detects your local library automatically (127.0.0.1:47120) with no account or setup."
                )
                instructionRow(
                    number: "3",
                    text: "Drag any image on a page into the drop zone, or click the Suzaku toolbar icon to batch save, capture screenshots, or save bookmarks."
                )
            }

            if let openSettingsError {
                Text(openSettingsError)
                    .font(.caption)
                    .foregroundStyle(.red)
            }

            HStack {
                Button("Open Safari Extensions Settings…") {
                    openSafariExtensionSettings()
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)

                Spacer()

                Text("Free Companion for Suzaku Desktop")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(24)
        .frame(width: 480)
        .onAppear {
            refreshExtensionState()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            refreshExtensionState()
        }
    }

    @ViewBuilder
    private var statusIndicator: some View {
        switch status {
        case .checking:
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                Text("Checking Safari extension status…")
                    .font(.callout)
            }
        case .enabled:
            Label("Suzaku Clipper is enabled in Safari", systemImage: "checkmark.circle.fill")
                .font(.callout.weight(.medium))
                .foregroundStyle(.green)
        case .disabled:
            Label("Suzaku Clipper is currently turned off in Safari", systemImage: "exclamationmark.circle.fill")
                .font(.callout.weight(.medium))
                .foregroundStyle(.orange)
        case .unavailable:
            Label("Unable to read Safari extension status", systemImage: "questionmark.circle")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private func instructionRow(number: String, text: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Text(number)
                .font(.caption.weight(.semibold))
                .frame(width: 20, height: 20)
                .background(Color.accentColor.opacity(0.15), in: Circle())
                .foregroundStyle(Color.accentColor)
            Text(text)
                .font(.callout)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func refreshExtensionState() {
        SFSafariExtensionManager.getStateOfSafariExtension(
            withIdentifier: extensionBundleIdentifier
        ) { state, error in
            DispatchQueue.main.async {
                if error != nil {
                    status = .unavailable
                } else if state?.isEnabled == true {
                    status = .enabled
                } else {
                    status = .disabled
                }
            }
        }
    }

    private func openSafariExtensionSettings() {
        openSettingsError = nil
        SFSafariApplication.showPreferencesForExtension(
            withIdentifier: extensionBundleIdentifier
        ) { error in
            DispatchQueue.main.async {
                if error != nil {
                    openSettingsError = "Could not open Safari Settings automatically. Open Safari → Settings → Extensions and enable Suzaku Clipper."
                }
            }
        }
    }
}
