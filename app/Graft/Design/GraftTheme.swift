import SwiftUI

/// Graft design system.
///
/// One place for colour, spacing, radius and type so every screen reads as the
/// same product. Everything here is iOS 16 safe: no iOS 17 / iOS 26 symbols,
/// no `Material`-only shapes, no dynamic-type breaking fixed frames.
enum GraftTheme {

    // MARK: - Colour

    /// Brand accent: "graft" — a living green joined onto a warm stem.
    static let accent = Color(red: 0.16, green: 0.78, blue: 0.55)
    static let accentSoft = Color(red: 0.16, green: 0.78, blue: 0.55).opacity(0.14)

    static let warn = Color(red: 0.96, green: 0.65, blue: 0.14)
    static let danger = Color(red: 0.93, green: 0.28, blue: 0.30)
    static let info = Color(red: 0.25, green: 0.56, blue: 0.96)

    /// Semantic status colour used by dots, pills and timelines.
    static func status(_ kind: StatusKind) -> Color {
        switch kind {
        case .ok: return accent
        case .active: return info
        case .pending: return warn
        case .failed: return danger
        case .idle: return Color.secondary.opacity(0.55)
        }
    }

    enum StatusKind {
        case ok, active, pending, failed, idle
    }

    // MARK: - Metrics

    enum Metrics {
        static let cardRadius: CGFloat = 16
        static let tileRadius: CGFloat = 12
        static let pillRadius: CGFloat = 999
        static let cardPadding: CGFloat = 16
        static let stackSpacing: CGFloat = 16
        static let tightSpacing: CGFloat = 8
        static let hairline: CGFloat = 1
    }

    // MARK: - Type

    enum Type_ {
        static let screenTitle = Font.system(size: 30, weight: .bold, design: .rounded)
        static let sectionTitle = Font.system(size: 13, weight: .semibold, design: .rounded)
        static let metricValue = Font.system(size: 22, weight: .bold, design: .rounded)
        static let mono = Font.system(size: 12, weight: .regular, design: .monospaced)
        static let monoSmall = Font.system(size: 11, weight: .regular, design: .monospaced)
    }
}

// MARK: - Card surface

/// Standard raised surface. Uses a plain colour + hairline border rather than a
/// material so it renders identically on iOS 16 and on iOS 26.
struct GraftCard<Content: View>: View {
    var title: String?
    var systemImage: String?
    var accessory: AnyView?
    @ViewBuilder var content: () -> Content

    init(title: String? = nil,
         systemImage: String? = nil,
         accessory: AnyView? = nil,
         @ViewBuilder content: @escaping () -> Content) {
        self.title = title
        self.systemImage = systemImage
        self.accessory = accessory
        self.content = content
    }

    var body: some View {
        VStack(alignment: .leading, spacing: GraftTheme.Metrics.tightSpacing + 4) {
            if title != nil || accessory != nil {
                HStack(spacing: 6) {
                    if let systemImage {
                        Image(systemName: systemImage)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(GraftTheme.accent)
                    }
                    if let title {
                        Text(title)
                            .font(GraftTheme.Type_.sectionTitle)
                            .foregroundStyle(.secondary)
                            .textCase(.uppercase)
                            .kerning(0.6)
                    }
                    Spacer(minLength: 0)
                    if let accessory { accessory }
                }
            }
            content()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(GraftTheme.Metrics.cardPadding)
        .background(
            RoundedRectangle(cornerRadius: GraftTheme.Metrics.cardRadius, style: .continuous)
                .fill(Color(.secondarySystemGroupedBackground))
        )
        .overlay(
            RoundedRectangle(cornerRadius: GraftTheme.Metrics.cardRadius, style: .continuous)
                .strokeBorder(Color.primary.opacity(0.06), lineWidth: GraftTheme.Metrics.hairline)
        )
    }
}

// MARK: - Status dot

struct StatusDot: View {
    let kind: GraftTheme.StatusKind
    var size: CGFloat = 9
    /// When true the dot breathes — used for "running" / "in progress".
    var pulsing: Bool = false

    @State private var on = false

    var body: some View {
        Circle()
            .fill(GraftTheme.status(kind))
            .frame(width: size, height: size)
            .overlay(
                Circle()
                    .stroke(GraftTheme.status(kind).opacity(0.35), lineWidth: 3)
                    .scaleEffect(on ? 1.7 : 1.0)
                    .opacity(on ? 0 : 0.8)
            )
            .onAppear {
                guard pulsing else { return }
                withAnimation(.easeOut(duration: 1.4).repeatForever(autoreverses: false)) {
                    on = true
                }
            }
    }
}

// MARK: - Pill

struct GraftPill: View {
    let text: String
    var kind: GraftTheme.StatusKind = .idle
    var systemImage: String?

    var body: some View {
        HStack(spacing: 4) {
            if let systemImage {
                Image(systemName: systemImage).font(.system(size: 10, weight: .bold))
            }
            Text(text)
                .font(.system(size: 11, weight: .semibold, design: .rounded))
        }
        .foregroundStyle(GraftTheme.status(kind))
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(
            Capsule().fill(GraftTheme.status(kind).opacity(0.13))
        )
    }
}

// MARK: - Metric tile

/// Compact number + label. Used in grids for the measured runtime counters.
struct MetricTile: View {
    let value: String
    let label: String
    var unit: String?
    var kind: GraftTheme.StatusKind = .idle

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 2) {
                Text(value)
                    .font(GraftTheme.Type_.metricValue)
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.6)
                if let unit {
                    Text(unit)
                        .font(.system(size: 11, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                }
            }
            Text(label)
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(.secondary)
                .lineLimit(2)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.vertical, 10)
        .padding(.horizontal, 12)
        .background(
            RoundedRectangle(cornerRadius: GraftTheme.Metrics.tileRadius, style: .continuous)
                .fill(Color(.tertiarySystemGroupedBackground))
        )
    }
}

// MARK: - Key/value row

struct KeyValueRow: View {
    let key: String
    let value: String
    var valueKind: GraftTheme.StatusKind?
    var mono: Bool = false

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text(key)
                .font(.system(size: 13))
                .foregroundStyle(.secondary)
            Spacer(minLength: 8)
            Text(value)
                .font(mono ? GraftTheme.Type_.monoSmall : .system(size: 13, weight: .medium))
                .foregroundStyle(valueKind.map { GraftTheme.status($0) } ?? Color.primary)
                .multilineTextAlignment(.trailing)
        }
    }
}

// MARK: - Primary action button

struct GraftPrimaryButton: View {
    let title: String
    var systemImage: String?
    var kind: GraftTheme.StatusKind = .ok
    var enabled: Bool = true
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                if let systemImage {
                    Image(systemName: systemImage)
                        .font(.system(size: 15, weight: .bold))
                }
                Text(title)
                    .font(.system(size: 16, weight: .semibold, design: .rounded))
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 15)
            .background(
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .fill(enabled ? GraftTheme.status(kind) : Color.secondary.opacity(0.25))
            )
            .foregroundStyle(.white)
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
    }
}

// MARK: - Section header

struct GraftSectionHeader: View {
    let title: String
    var subtitle: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(GraftTheme.Type_.screenTitle)
            if let subtitle {
                Text(subtitle)
                    .font(.system(size: 14))
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
