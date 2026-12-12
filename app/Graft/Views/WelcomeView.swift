import SwiftUI

/// First-launch onboarding, modelled on iDroid's welcome screen.
///
/// iDroid (tiann) opens with a full-screen welcome that explains, before the
/// user touches anything, that the app will check the device and then download
/// the guest firmware on first start. This is the graft-ios equivalent: the
/// same honest, one-time setup flow for running Android 17 natively.
///
/// The screen never claims a desktop. It says exactly what happens: a device
/// check (jailbreak / JIT / RWX / free space) and a system-image download, then
/// preparation — all one-time, and resumable in the background.
struct WelcomeView: View {
    /// Called when the user taps "开始"; the host marks onboarding complete
    /// and drops into the "安装系统" tab so the check + download flow continues.
    let onStart: () -> Void

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                Spacer(minLength: 24)

                Text("欢迎使用 Graft")
                    .font(.system(size: 34, weight: .bold, design: .rounded))

                Text("Graft 在这个 App 里原生运行 Android 17。")
                    .font(.system(size: 19, weight: .semibold, design: .rounded))
                    .foregroundStyle(.primary)

                VStack(alignment: .leading, spacing: 14) {
                    Text("第一次启动前，App 会检查这台设备（越狱、JIT / 可执行内存、空闲空间），然后下载 LineageOS（Android 17）系统镜像并做准备。")
                    Text("LineageOS 镜像比 iOS 固件小得多：约 1 GB（AOT 版更小），不需要 10 GB 以上空间。这些只需要做一次，下载期间可以离开 App。")
                }
                .font(.system(size: 16))
                .foregroundStyle(.secondary)
                .lineSpacing(4)

                Spacer(minLength: 12)

                // Small honest note: this is a user-mode kernel, not a VM.
                HStack(alignment: .top, spacing: 10) {
                    Image(systemName: "info.circle.fill")
                        .foregroundStyle(GraftTheme.accent)
                    Text("Graft 用真机原生执行 Android 代码，并用用户态内核应答系统调用，不是模拟器。完整桌面所需的 zygote / 图形服务仍在开发中。")
                        .font(.system(size: 13))
                        .foregroundStyle(.secondary)
                }
                .padding(14)
                .background(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(GraftTheme.accentSoft)
                )

                GraftPrimaryButton(title: "开始", systemImage: "arrow.right", kind: .ok) {
                    onStart()
                }
                .padding(.top, 8)

                Spacer(minLength: 20)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 28)
            .padding(.vertical, 24)
        }
        .background(Color(uiColor: .systemBackground))
    }
}

#if DEBUG
struct WelcomeView_Previews: PreviewProvider {
    static var previews: some View {
        WelcomeView(onStart: {})
            .preferredColorScheme(.dark)
    }
}
#endif
