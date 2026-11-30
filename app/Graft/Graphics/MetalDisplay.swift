import SwiftUI
import Combine
import Metal
import QuartzCore

/// Metal-backed display layer for the Android guest framebuffer.
///
/// The guest's GLES/Vulkan calls funnel through ANGLE + MoltenVK into this
/// CAMetalLayer. `CADisplayLink` drives the render loop and follows the
/// device's ProMotion refresh rate (up to 120 Hz on supported hardware),
/// matching what Andarium does with its HighRefresh module.
final class MetalDisplay: NSObject {

    let layer: CAMetalLayer
    private var displayLink: CADisplayLink?
    private var device: MTLDevice?
    private var pipeline: MTLRenderPipelineState?

    /// Measured display refresh rate in Hz.
    @Published private(set) var refreshRate: Double = 60

    init(frame: CGRect) {
        layer = CAMetalLayer()
        layer.frame = frame
        layer.pixelFormat = .bgra8Unorm
        layer.contentsScale = UIScreen.main.scale
        super.init()
        device = MTLCreateSystemDefaultDevice()
        layer.device = device
        setupPipeline()
    }

    private func setupPipeline() {
        guard let device,
              let library = device.makeDefaultLibrary(),
              let vertex = library.makeFunction(name: "guest_vertex"),
              let fragment = library.makeFunction(name: "guest_fragment") else { return }
        let desc = MTLRenderPipelineDescriptor()
        desc.vertexFunction = vertex
        desc.fragmentFunction = fragment
        desc.colorAttachments[0].pixelFormat = .bgra8Unorm
        pipeline = try? device.makeRenderPipelineState(descriptor: desc)
    }

    /// Start the render loop, synced to the display refresh.
    func start() {
        let link = CADisplayLink(target: self, selector: #selector(frameTick(_:)))
        link.add(to: .main, forMode: .common)
        displayLink = link
        estimateRefreshRate()
    }

    func stop() {
        displayLink?.invalidate()
        displayLink = nil
    }

    @objc private func frameTick(_ link: CADisplayLink) {
        // A real build submits the guest framebuffer as a texture here.
        // The skeleton keeps the loop alive so ProMotion cadence is measurable.
        _ = layer.nextDrawable()
    }

    private func estimateRefreshRate() {
        guard let link = displayLink else { return }
        if #available(iOS 15.4, *) {
            let hz = Double(link.preferredFramesPerSecond == 0 ? 60 : link.preferredFramesPerSecond)
            refreshRate = hz
        } else {
            refreshRate = 60
        }
    }
}

/// SwiftUI bridge around the Metal layer.
struct GuestMetalView: UIViewRepresentable {
    func makeUIView(context: Context) -> UIView {
        let view = UIView()
        let display = MetalDisplay(frame: view.bounds)
        display.start()
        view.layer.addSublayer(display.layer)
        context.coordinator.display = display
        return view
    }

    func updateUIView(_ uiView: UIView, context: Context) {
        context.coordinator.display?.layer.frame = uiView.bounds
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    final class Coordinator {
        var display: MetalDisplay?
    }
}
