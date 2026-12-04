import SwiftUI

/// The app's four surfaces: run the guest, install apps, configure, diagnose.
struct RootTabView: View {
    var body: some View {
        TabView {
            ConsoleView()
                .tabItem { Label("控制台", systemImage: "play.rectangle") }

            AppsView()
                .tabItem { Label("应用", systemImage: "square.grid.2x2") }

            SettingsView()
                .tabItem { Label("设置", systemImage: "gearshape") }

            DiagnosticsView()
                .tabItem { Label("诊断", systemImage: "stethoscope") }
        }
        .tint(GraftTheme.accent)
    }
}
