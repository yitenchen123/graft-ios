import SwiftUI

@main
struct GraftApp: App {
    @StateObject private var engine: RuntimeEngine
    @StateObject private var probe: GraphicsLibraryProbe
    @StateObject private var lab = ExecutionLab()
    @StateObject private var root = RootManager()
    @StateObject private var boot: BootCoordinator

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
            RootView()
                .environmentObject(engine)
                .environmentObject(boot)
                .environmentObject(lab)
                .environmentObject(probe)
                .environmentObject(root)
                .preferredColorScheme(.dark)
        }
    }
}
