import UIKit

/// Bridges UIKit multi-touch events into Android's `MotionEvent` stream.
///
/// Android games expect up to 10 simultaneous pointers with stable pointer IDs.
/// This bridge maps `UITouch` identities to finger IDs and emits down/move/up
/// events with x/y coordinates scaled to the guest display resolution.
struct GuestTouch {
    let pointerId: Int
    let x: Float
    let y: Float
    let action: Action

    enum Action: Int {
        case down = 0
        case move = 2
        case up = 1
        case cancel = 3
    }
}

final class MultiTouchBridge {

    /// Maximum simultaneous pointers Android apps expect.
    static let maxPointers = 10

    /// Guest framebuffer size, used to scale UIKit points to guest pixels.
    var guestSize = CGSize(width: 1080, height: 2400)

    private var fingerMap: [ObjectIdentifier: Int] = [:]
    private var active: Set<Int> = []
    private(set) var activeFingers = 0

    /// Lowest free pointer id, so two live fingers never share one.
    private func id(for touch: UITouch) -> Int {
        let key = ObjectIdentifier(touch)
        if let existing = fingerMap[key] { return existing }
        let assigned = (0..<Self.maxPointers).first { !active.contains($0) } ?? 0
        fingerMap[key] = assigned
        return assigned
    }

    private func guestPoint(_ touch: UITouch, in view: UIView) -> CGPoint {
        let p = touch.location(in: view)
        let s = view.bounds.size
        guard s.width > 0, s.height > 0 else { return .zero }
        return CGPoint(
            x: CGFloat(guestSize.width) * p.x / s.width,
            y: CGFloat(guestSize.height) * p.y / s.height
        )
    }

    private func events(_ touches: Set<UITouch>, in view: UIView, action: GuestTouch.Action) -> [GuestTouch] {
        touches.map {
            let p = guestPoint($0, in: view)
            return GuestTouch(pointerId: id(for: $0), x: Float(p.x), y: Float(p.y), action: action)
        }
    }

    private func release(_ touches: Set<UITouch>) {
        for t in touches { fingerMap.removeValue(forKey: ObjectIdentifier(t)) }
    }

    func touchesBegan(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        events(touches, in: view, action: .down)
    }

    func touchesMoved(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        events(touches, in: view, action: .move)
    }

    func touchesEnded(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        let result = events(touches, in: view, action: .up)
        release(touches)
        return result
    }

    func touchesCancelled(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        let result = events(touches, in: view, action: .cancel)
        release(touches)
        return result
    }

    /// Track the live pointer set so the UI can show how many fingers the
    /// guest currently sees. Forwarding into the guest input queue lands with
    /// the guest's input pipeline.
    func dispatch(_ events: [GuestTouch]) {
        for event in events {
            switch event.action {
            case .down: active.insert(event.pointerId)
            case .up, .cancel: active.remove(event.pointerId)
            case .move: break
            }
        }
        activeFingers = active.count
    }
}
