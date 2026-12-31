import Cocoa
import FlutterMacOS

@main
class AppDelegate: FlutterAppDelegate {
    var launched = false;
  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
      dummy_method_to_enforce_bundling()
    // https://github.com/leanflutter/window_manager/issues/214
    return false
  }
    
    override func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        // 点击 --cm 进程的 Dock 图标时直接还原并置顶连接管理窗口
        if CommandLine.arguments.contains("--cm") {
            for win in sender.windows {
                // 防止窗口曾在透明度为 0 时被隐藏，点 Dock 图标唤起时确保完全可见
                if win.alphaValue < 1.0 {
                    win.alphaValue = 1.0
                }
                if win.isMiniaturized {
                    win.deminiaturize(nil)
                }
                win.makeKeyAndOrderFront(nil)
            }
            sender.activate(ignoringOtherApps: true)
            return false
        }
        return true
    }

    override func applicationShouldOpenUntitledFile(_ sender: NSApplication) -> Bool {
        if (launched) {
            handle_applicationShouldOpenUntitledFile();
        }
        return true
    }
    
    override func applicationDidFinishLaunching(_ aNotification: Notification) {
        launched = true;
        NSApplication.shared.activate(ignoringOtherApps: true);
    }
}
