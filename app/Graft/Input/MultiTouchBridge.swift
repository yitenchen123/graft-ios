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

    /// Guest framebuffer size, used to scale UIKit points to guest pixels.
    var guestSize = CGSize(width: 1080, height: 2400)

    private var fingerMap: [ObjectIdentifier: Int] = [:]
    private var nextId = 0
    private(set) var activeFingers = 0

    private func id(for touch: UITouch) -> Int {
        let key = ObjectIdentifier(touch)
        if let existing = fingerMap[key] { return existing }
        let assigned = nextId
        nextId = (nextId + 1) % 10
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

    func touchesBegan(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        touches.map {
            let p = guestPoint($0, in: view)
            return GuestTouch(pointerId: id(for: $0), x: Float(p.x), y: Float(p.y), action: .down)
        }
    }

    func touchesMoved(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        touches.map {
            let p = guestPoint($0, in: view)
            return GuestTouch(pointerId: id(for: $0), x: Float(p.x), y: Float(p.y), action: .move)
        }
    }

    func touchesEnded(_ touches: Set<UITouch>, in view: UIView) -> [GuestTouch] {
        let events: [GuestTouch] = touches.map {
            let p = guestPoint($0, in: view)
            return GuestTouch(pointerId: id(for: $0), x: Float(p.x), y: Float(p.y), action: .up)
        }
        for t in touches { fingerMap.removeValue(forKey: ObjectIdentifier(t)) }
        return events
    }

    /// Forward the emitted events into the guest input queue (native FFI in a
    /// full build). The skeleton counts fingers so the UI can display them.
    func dispatch(_ events: [GuestTouch]) {
        activeFingers = events.filter { $0.action != .up && $0.action != .cancel }.count
        // In a full build: graft_input_dispatch(events) → guest InputReader.
    }
}
