import SwiftUI

@main
struct GraftApp: App {
    @StateObject private var engine = RuntimeEngine()

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(engine)
        }
    }
}
