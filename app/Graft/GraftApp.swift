import SwiftUI

@main
struct GraftApp: App {
    @StateObject private var engine = RuntimeEngine()
    @StateObject private var library = AppLibrary()
    @StateObject private var root = RootManager()

    var body: some Scene {
        WindowGroup {
            RootTabView()
                .environmentObject(engine)
                .environmentObject(library)
                .environmentObject(root)
                .task {
                    engine.prepare()
                    library.load()
                }
        }
    }
}
