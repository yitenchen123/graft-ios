import SwiftUI

@main
struct GraftApp: App {
    @StateObject private var engine: RuntimeEngine
    @StateObject private var probe: GraphicsLibraryProbe
    @StateObject private var lab = ExecutionLab()
    @StateObject private var root = RootManager()
    @StateObject private var boot: BootCoordinator
    /// Shared image import/download state. Presenting the system file picker
    /// from the App root (WindowGroup) avoids the "点不动" bug where a picker
    /// anchored inside a TabView/NavigationStack is silently dropped by UIKit.
    @StateObject private var importer = ImageImportController()
    /// iDroid-style 5-step first-launch onboarding. False until the user
    /// completes the wizard and taps "开始使用".
    @AppStorage("graft.onboarded") private var onboarded = false
    /// Whether onboarding just finished — opens the "安装系统" tab.
    @State private var jumpToSetup = false

    init() {
        // `BootCoordinator` depends on the engine and the graphics probe, so
        // all three are constructed here in dependency order and then handed
        // to SwiftUI as `@StateObject`s.
        let engine = RuntimeEngine()
        let probe = GraphicsLibraryProbe()
        _engine = StateObject(wrappedValue: engine)
        _probe = StateObject(wrappedValue: probe)
        _boot = StateObject(wrappedValue: BootCoordinator(engine: engine, probe: probe))
    }

    var body: some Scene {
        WindowGroup {
            Group {
                if onboarded {
                    RootView(initialTab: jumpToSetup ? 1 : 0)
                } else {
                    WelcomeView {
                        jumpToSetup = true
                        withAnimation {
                            onboarded = true
                        }
                    }
                }
            }
            .environmentObject(engine)
            .environmentObject(boot)
            .environmentObject(lab)
            .environmentObject(probe)
            .environmentObject(root)
            .environmentObject(importer)
            .preferredColorScheme(.dark)
            // Anchor the file picker at the WindowGroup root so it is always
            // presented from a view in the window hierarchy — works from any
            // tab and from the onboarding wizard.
            .fileImporter(
                isPresented: $importer.showImporter,
                allowedContentTypes: ImageImportController.imageTypes,
                allowsMultipleSelection: false
            ) { result in
                importer.handle(result)
            }
        }
    }
}
