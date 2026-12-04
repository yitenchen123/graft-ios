import SwiftUI

/// Live log console. Monospaced, newest at the bottom, with a copy button.
struct LogView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @Environment(\.dismiss) private var dismiss
    @State private var copied = false

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 3) {
                        ForEach(Array(engine.log.enumerated()), id: \.offset) { index, line in
                            Text(line)
                                .font(GraftTheme.Type_.mono)
                                .foregroundStyle(color(for: line))
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .id(index)
                        }
                    }
                    .padding(14)
                }
                .background(Color(.systemGroupedBackground))
                .onChange(of: engine.log.count) { newCount in
                    guard newCount > 0 else { return }
                    withAnimation(.easeOut(duration: 0.2)) {
                        proxy.scrollTo(newCount - 1, anchor: .bottom)
                    }
                }
            }
            .navigationTitle("运行日志")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarLeading) {
                    Button {
                        UIPasteboard.general.string = engine.log.joined(separator: "\n")
                        copied = true
                    } label: {
                        Label(copied ? "已复制" : "复制", systemImage: copied ? "checkmark" : "doc.on.doc")
                    }
                }
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button("完成") { dismiss() }
                }
            }
        }
    }

    private func color(for line: String) -> Color {
        if line.hasPrefix("✓") { return GraftTheme.accent }
        if line.hasPrefix("✗") { return GraftTheme.danger }
        if line.hasPrefix("–") { return GraftTheme.warn }
        if line.hasPrefix("…") { return GraftTheme.info }
        return .primary
    }
}
