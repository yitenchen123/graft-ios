import SwiftUI
import UIKit

/// Shared visual language: one accent, one card shape, one type scale.
enum GraftTheme {
    static let accent = Color(red: 0.13, green: 0.74, blue: 0.55)
    static let warning = Color.orange
    static let danger = Color.red
    static let cardCorner: CGFloat = 18
    static let tileCorner: CGFloat = 14
}

/// A grouped-background card: the unit every screen is built from.
struct GraftCard<Content: View>: View {
    var padding: CGFloat = 16
    @ViewBuilder var content: Content

    var body: some View {
        content
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(padding)
            .background(
                Color(UIColor.secondarySystemGroupedBackground),
                in: RoundedRectangle(cornerRadius: GraftTheme.cardCorner, style: .continuous)
            )
    }
}

/// Card title with an optional one-line explanation.
struct CardHeader: View {
    let title: String
    var subtitle: String?
    var systemImage: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                if let systemImage {
                    Image(systemName: systemImage)
                        .foregroundStyle(GraftTheme.accent)
                }
                Text(title)
                    .font(.headline)
            }
            if let subtitle {
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

/// Small state badge: a dot plus a word, tinted by state.
struct StatusPill: View {
    let text: String
    let color: Color

    var body: some View {
        HStack(spacing: 6) {
            Circle()
                .fill(color)
                .frame(width: 8, height: 8)
            Text(text)
                .font(.caption.weight(.semibold))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(color.opacity(0.14), in: Capsule())
    }
}

/// One number with its label, for the metric grid.
struct MetricTile: View {
    let title: String
    let value: String
    let systemImage: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label(title, systemImage: systemImage)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.system(.headline, design: .rounded))
                .lineLimit(1)
                .minimumScaleFactor(0.6)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(
            Color(UIColor.tertiarySystemGroupedBackground),
            in: RoundedRectangle(cornerRadius: GraftTheme.tileCorner, style: .continuous)
        )
    }
}

/// Capability flag: filled when the capability is really available.
struct CapabilityChip: View {
    let title: String
    let enabled: Bool

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: enabled ? "checkmark.circle.fill" : "minus.circle")
                .foregroundStyle(enabled ? GraftTheme.accent : Color.secondary)
            Text(title)
                .font(.caption.weight(.medium))
                .foregroundStyle(enabled ? Color.primary : Color.secondary)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(
            (enabled ? GraftTheme.accent : Color.secondary).opacity(0.12),
            in: Capsule()
        )
    }
}

/// One boot stage with its state and the detail the runtime reported.
struct BootStepRow: View {
    let step: GuestBoot.Step

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            icon
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 2) {
                Text(step.title)
                    .font(.subheadline.weight(.medium))
                if !step.detail.isEmpty {
                    Text(step.detail)
                        .font(.caption)
                        .foregroundStyle(step.state == .failed ? GraftTheme.danger : .secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 0)
        }
    }

    @ViewBuilder private var icon: some View {
        switch step.state {
        case .pending:
            Image(systemName: "circle")
                .foregroundStyle(.tertiary)
        case .active:
            ProgressView()
                .controlSize(.small)
        case .done:
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(GraftTheme.accent)
        case .failed:
            Image(systemName: "xmark.circle.fill")
                .foregroundStyle(GraftTheme.danger)
        }
    }
}

/// Full-width primary action; shows a spinner while the runtime is busy.
struct PrimaryActionButton: View {
    let title: String
    let systemImage: String
    var color: Color = GraftTheme.accent
    var isBusy = false
    var isDisabled = false
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                if isBusy {
                    ProgressView()
                        .tint(.white)
                } else {
                    Image(systemName: systemImage)
                }
                Text(title)
                    .font(.headline)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 14)
            .background(color, in: RoundedRectangle(cornerRadius: GraftTheme.tileCorner, style: .continuous))
            .foregroundStyle(.white)
        }
        .disabled(isDisabled || isBusy)
        .opacity(isDisabled ? 0.5 : 1)
    }
}
