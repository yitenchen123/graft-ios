import SwiftUI
import Combine
import Metal
import QuartzCore

/// Metal-backed display surface for the Android guest framebuffer.
///
/// The guest's GLES/Vulkan output funnels through Zink and MoltenVK into this
/// `CAMetalLayer`. `CADisplayLink` drives the loop and follows the device's
/// refresh rate (up to 120 Hz on ProMotion hardware), so the cadence the guest
/// will be presented at is measured from the real display.
///
/// No guest framebuffer exists yet, so the loop draws nothing: it only reports
/// the cadence. Presenting a texture lands together with the guest compositor.
final class MetalDisplay: NSObject {

    let layer: CAMetalLayer
    private var displayLink: CADisplayLink?
    private let device: MTLDevice?

    /// Measured display refresh rate in Hz.
    @Published private(set) var refreshRate: Double = 60
    /// Called on the main thread whenever the measured cadence changes.
    var onRefreshRate: ((Double) -> Void)?

    init() {
        layer = CAMetalLayer()
        layer.pixelFormat = .bgra8Unorm
        layer.contentsScale = UIScreen.main.scale
        device = MTLCreateSystemDefaultDevice()
        layer.device = device
        super.init()
    }

    /// Start the loop, synced to the display refresh.
    func start() {
        guard displayLink == nil else { return }
        let link = CADisplayLink(target: self, selector: #selector(frameTick(_:)))
        link.add(to: .main, forMode: .common)
        displayLink = link
        report(link)
    }

    func stop() {
        displayLink?.invalidate()
        displayLink = nil
    }

    @objc private func frameTick(_ link: CADisplayLink) {
        report(link)
    }

    private func report(_ link: CADisplayLink) {
        let hz = Double(link.preferredFramesPerSecond == 0 ? 60 : link.preferredFramesPerSecond)
        guard hz != refreshRate else { return }
        refreshRate = hz
        onRefreshRate?(hz)
    }
}

/// The guest screen: the Metal surface plus multi-touch forwarding.
///
/// Touches are converted to Android `MotionEvent` coordinates by
/// `MultiTouchBridge` and handed to `onTouches`, which the runtime forwards
/// into the guest input queue.
struct GuestScreenView: UIViewRepresentable {
    let bridge: MultiTouchBridge
    let isRunning: Bool
    let onTouches: ([GuestTouch]) -> Void
    let onRefreshRate: (Double) -> Void

    func makeUIView(context: Context) -> GuestSurfaceView {
        let view = GuestSurfaceView(bridge: bridge, onTouches: onTouches)
        view.display.onRefreshRate = onRefreshRate
        context.coordinator.view = view
        return view
    }

    func updateUIView(_ uiView: GuestSurfaceView, context: Context) {
        uiView.display.onRefreshRate = onRefreshRate
        if isRunning {
            uiView.display.start()
        } else {
            uiView.display.stop()
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    final class Coordinator {
        var view: GuestSurfaceView?
    }
}

/// UIView that owns the Metal layer and turns UIKit touches into guest events.
final class GuestSurfaceView: UIView {
    let display = MetalDisplay()
    private let bridge: MultiTouchBridge
    private let onTouches: ([GuestTouch]) -> Void

    init(bridge: MultiTouchBridge, onTouches: @escaping ([GuestTouch]) -> Void) {
        self.bridge = bridge
        self.onTouches = onTouches
        super.init(frame: .zero)
        isMultipleTouchEnabled = true
        backgroundColor = .black
        layer.addSublayer(display.layer)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    override func layoutSubviews() {
        super.layoutSubviews()
        display.layer.frame = bounds
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        onTouches(bridge.touchesBegan(touches, in: self))
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        onTouches(bridge.touchesMoved(touches, in: self))
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        onTouches(bridge.touchesEnded(touches, in: self))
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        onTouches(bridge.touchesCancelled(touches, in: self))
    }
}
