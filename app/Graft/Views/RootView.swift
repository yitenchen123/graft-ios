import SwiftUI

/// Root tab container.
///
/// Five tabs, each answering one question:
/// - 启动: can it boot, and how far did it get
/// - 图形: are Mesa / MoltenVK really loaded
/// - 实验室: what can the self-developed core actually execute
/// - 应用: APK import
/// - 设置: JIT, root, device coverage
struct RootView: View {
    @State private var tab = 0

    var body: some View {
        TabView(selection: $tab) {
            LaunchView()
                .tabItem { Label("启动", systemImage: "power") }
                .tag(0)

            GraphicsView()
                .tabItem { Label("图形", systemImage: "rectangle.on.rectangle.angled") }
                .tag(1)

            LabView()
                .tabItem { Label("实验室", systemImage: "flask") }
                .tag(2)

            AppsView()
                .tabItem { Label("应用", systemImage: "square.grid.2x2") }
                .tag(3)

            SettingsView()
                .tabItem { Label("设置", systemImage: "gearshape") }
                .tag(4)
        }
        .tint(GraftTheme.accent)
    }
}
