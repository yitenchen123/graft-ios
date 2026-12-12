import SwiftUI

/// Root tab container.
///
/// Five tabs, each answering one question:
/// - 启动: can it boot, and how far did it get
/// - 安装系统: iDroid-style prerequisite check + image download
/// - 图形: are Mesa / MoltenVK really loaded
/// - 实验室: what can the self-developed core actually execute
/// - 应用: APK import
/// - 设置: JIT, root, device coverage
struct RootView: View {
    /// Set by onboarding so "开始" lands directly on the setup/download page.
    var initialTab: Int = 0
    @State private var tab: Int

    init(initialTab: Int = 0) {
        self.initialTab = initialTab
        _tab = State(initialValue: initialTab)
    }

    var body: some View {
        TabView(selection: $tab) {
            LaunchView()
                .tabItem { Label("启动", systemImage: "power") }
                .tag(0)

            SetupView()
                .tabItem { Label("安装系统", systemImage: "arrow.down.circle") }
                .tag(1)

            GraphicsView()
                .tabItem { Label("图形", systemImage: "rectangle.on.rectangle.angled") }
                .tag(2)

            LabView()
                .tabItem { Label("实验室", systemImage: "flask") }
                .tag(3)

            AppsView()
                .tabItem { Label("应用", systemImage: "square.grid.2x2") }
                .tag(4)

            SettingsView()
                .tabItem { Label("设置", systemImage: "gearshape") }
                .tag(5)
        }
        .tint(GraftTheme.accent)
    }
}
