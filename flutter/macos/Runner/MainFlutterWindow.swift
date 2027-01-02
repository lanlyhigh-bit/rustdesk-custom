import Cocoa
import AVFoundation
import FlutterMacOS
import desktop_multi_window
// import bitsdojo_window_macos

import desktop_drop
import device_info_plus
import flutter_custom_cursor
import package_info_plus
import path_provider_foundation
import screen_retriever
import sqflite
// import tray_manager
import uni_links_desktop
import url_launcher_macos
import wakelock_plus
import window_manager
import window_size
import texture_rgba_renderer

// Global state for relative mouse mode
// All properties and methods must be accessed on the main thread since they
// interact with NSEvent monitors, CoreGraphics APIs, and Flutter channels.
// Note: We avoid @MainActor to maintain macOS 10.14 compatibility.
class RelativeMouseState {
    static let shared = RelativeMouseState()

    var enabled = false
    var eventMonitor: Any?
    var deltaChannel: FlutterMethodChannel?
    var accumulatedDeltaX: CGFloat = 0
    var accumulatedDeltaY: CGFloat = 0

    private init() {}
}

/// Custom: a file drop target that binds to the window it is registered for.
///
/// `desktop_drop`'s macOS plugin hard-codes `NSApplication.shared.delegate.mainFlutterWindow`
/// when it installs its `DropTarget` view, ignoring which registrar (i.e. which Flutter
/// engine) is calling. RustDesk runs every remote session in its own window through
/// `desktop_multi_window`, so the session window never received a drop target and dragging a
/// local file onto the remote screen did absolutely nothing.
///
/// This view speaks the exact same `desktop_drop` method channel, but on the messenger of the
/// engine that owns it, and it is added to that engine's own view — so the stock Dart
/// `DropTarget` widget works unchanged, in the main window and in every session window alike.
final class RustDeskWindowDropTarget: NSView {
    private let channel: FlutterMethodChannel

    init(frame frameRect: NSRect, channel: FlutterMethodChannel) {
        self.channel = channel
        super.init(frame: frameRect)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    static func register(with registrar: FlutterPluginRegistrar) {
        guard let flutterView = registrar.view else { return }
        let channel = FlutterMethodChannel(
            name: "desktop_drop", binaryMessenger: registrar.messenger)
        let target = RustDeskWindowDropTarget(frame: flutterView.bounds, channel: channel)
        target.autoresizingMask = [.width, .height]
        target.registerForDraggedTypes(
            NSFilePromiseReceiver.readableDraggedTypes.map { NSPasteboard.PasteboardType($0) })
        target.registerForDraggedTypes([NSPasteboard.PasteboardType.fileURL])
        flutterView.addSubview(target)
    }

    /// Drag location in Flutter's coordinate space (origin top-left, logical points).
    ///
    /// `draggingLocation` is expressed in the destination window's coordinates, so convert it
    /// into this view first — that stays correct even if the view is not the whole content view
    /// — and only then flip the axis, because Flutter measures downwards.
    private func flutterPoint(_ sender: NSDraggingInfo) -> [CGFloat] {
        let p = convert(sender.draggingLocation, from: nil)
        return [p.x, bounds.height - p.y]
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        channel.invokeMethod("entered", arguments: flutterPoint(sender))
        return .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        channel.invokeMethod("updated", arguments: flutterPoint(sender))
        return .copy
    }

    override func draggingExited(_ sender: NSDraggingInfo?) {
        channel.invokeMethod("exited", arguments: nil)
    }

    /// Directory URL used for accepting file promises.
    private lazy var destinationURL: URL = {
        let destinationURL = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("Drops")
        let fm = FileManager.default
        try? fm.createDirectory(
            at: destinationURL, withIntermediateDirectories: true, attributes: nil)
        // 启动拖拽目录时顺手清理超过 1 小时的过期临时文件，避免反复拖放累积占满临时盘
        if let items = try? fm.contentsOfDirectory(
            at: destinationURL,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: []
        ) {
            let expireBefore = Date().addingTimeInterval(-3600)
            for item in items {
                if let mtime = (try? item.resourceValues(forKeys: [.contentModificationDateKey]))?.contentModificationDate,
                   mtime < expireBefore {
                    try? fm.removeItem(at: item)
                }
            }
        }
        return destinationURL
    }()

    /// Queue used for reading and writing file promises.
    private lazy var workQueue: OperationQueue = {
        let providerQueue = OperationQueue()
        providerQueue.qualityOfService = .userInitiated
        return providerQueue
    }()

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        var urls = [String]()
        let urlsLock = NSLock()

        let searchOptions: [NSPasteboard.ReadingOptionKey: Any] = [
            .urlReadingFileURLsOnly: true,
        ]

        let group = DispatchGroup()

        // retrieve NSFilePromise.
        sender.enumerateDraggingItems(
            options: [], for: nil, classes: [NSFilePromiseReceiver.self, NSURL.self],
            searchOptions: searchOptions
        ) { draggingItem, _, _ in
            switch draggingItem.item {
            case let filePromiseReceiver as NSFilePromiseReceiver:
                group.enter()
                filePromiseReceiver.receivePromisedFiles(
                    atDestination: self.destinationURL, options: [:],
                    operationQueue: self.workQueue
                ) { fileURL, error in
                    if let error = error {
                        debugPrint("error: \(error)")
                    } else {
                        urlsLock.lock()
                        urls.append(fileURL.path)
                        urlsLock.unlock()
                    }
                    group.leave()
                }
            case let fileURL as URL:
                urlsLock.lock()
                urls.append(fileURL.path)
                urlsLock.unlock()
            default: break
            }
        }

        group.notify(queue: .main) {
            urlsLock.lock()
            let collected = urls
            urlsLock.unlock()
            self.channel.invokeMethod("performOperation", arguments: collected)
        }
        return true
    }
}

class MainFlutterWindow: NSWindow {
    private var cmEverRenderedOnscreen = false
    private var cmPendingAutoMinimize = false
    private var cmAutoMinimizePolling = false
    private var cmReadyStableTicks = 0
    private var cmAutoMinimizePollCount = 0
    private static let fullscreenWorkAreaSizes = NSMapTable<NSWindow, NSValue>(
        keyOptions: [.weakMemory, .objectPointerPersonality],
        valueOptions: .strongMemory
    )
    private static let fullscreenObserver = NotificationCenter.default.addObserver(
        forName: NSWindow.willEnterFullScreenNotification,
        object: nil,
        queue: .main
    ) { notification in
        guard let window = notification.object as? NSWindow,
              let screen = window.screen else {
            return
        }
        fullscreenWorkAreaSizes.setObject(
            NSValue(size: screen.visibleFrame.size),
            forKey: window
        )
    }

    override func awakeFromNib() {
        rustdesk_core_main();
        _ = MainFlutterWindow.fullscreenObserver
        let flutterViewController = FlutterViewController.init()
        let windowFrame = self.frame
        self.contentViewController = flutterViewController
        self.setFrame(windowFrame, display: true)
        // register self method handler
        let registrar = flutterViewController.registrar(forPlugin: "RustDeskPlugin")
        setMethodHandler(registrar: registrar)

        RegisterGeneratedPlugins(registry: flutterViewController)

        FlutterMultiWindowPlugin.setOnWindowCreatedCallback { controller in
            // Register the plugin which you want access from other isolate.
            // DesktopLifecyclePlugin.register(with: controller.registrar(forPlugin: "DesktopLifecyclePlugin"))
            // Note: copy below from above RegisterGeneratedPlugins
            self.setMethodHandler(registrar: controller.registrar(forPlugin: "RustDeskPlugin"))
            // Custom: `DesktopDropPlugin.register` ignores the registrar it is handed and
            // attaches its drop target to `mainFlutterWindow` (see the plugin source), so
            // registering it here would put a *second* target on the main window while the
            // window being created still gets none. Use our own per-window target instead.
            RustDeskWindowDropTarget.register(
                with: controller.registrar(forPlugin: "RustDeskWindowDropTarget"))
            DeviceInfoPlusMacosPlugin.register(with: controller.registrar(forPlugin: "DeviceInfoPlusMacosPlugin"))
            FlutterCustomCursorPlugin.register(with: controller.registrar(forPlugin: "FlutterCustomCursorPlugin"))
            FPPPackageInfoPlusPlugin.register(with: controller.registrar(forPlugin: "FPPPackageInfoPlusPlugin"))
            PathProviderPlugin.register(with: controller.registrar(forPlugin: "PathProviderPlugin"))
            SqflitePlugin.register(with: controller.registrar(forPlugin: "SqflitePlugin"))
            // TrayManagerPlugin.register(with: controller.registrar(forPlugin: "TrayManagerPlugin"))
            UniLinksDesktopPlugin.register(with: controller.registrar(forPlugin: "UniLinksDesktopPlugin"))
            UrlLauncherPlugin.register(with: controller.registrar(forPlugin: "UrlLauncherPlugin"))
            WakelockPlusMacosPlugin.register(with: controller.registrar(forPlugin: "WakelockPlusMacosPlugin"))
            WindowSizePlugin.register(with: controller.registrar(forPlugin: "WindowSizePlugin"))
            TextureRgbaRendererPlugin.register(with: controller.registrar(forPlugin: "TextureRgbaRendererPlugin"))
        }

        super.awakeFromNib()
    }

    override public func order(_ place: NSWindow.OrderingMode, relativeTo otherWin: Int) {
        super.order(place, relativeTo: otherWin)
        hiddenWindowAtLaunch()
    }

    override public func becomeKey() {
        super.becomeKey()
        if CommandLine.arguments.contains("--cm")
            && self.isVisible
            && !self.isMiniaturized
            && self.occlusionState.contains(.visible)
        {
            cmEverRenderedOnscreen = true
            if cmPendingAutoMinimize {
                scheduleCmAutoMinimizeCheck()
            }
        }
    }

    private func performSuperMiniaturize() {
        super.miniaturize(nil)
    }

    private func isCmReadyForThumbnail() -> Bool {
        return self.isVisible
            && !self.isMiniaturized
            && self.alphaValue >= 0.99
            && self.occlusionState.contains(.visible)
    }

    private func scheduleCmAutoMinimizeCheck() {
        guard cmPendingAutoMinimize, !cmAutoMinimizePolling else { return }
        cmAutoMinimizePolling = true
        cmAutoMinimizePollCount = 0
        pollCmAutoMinimize()
    }

    private func pollCmAutoMinimize() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self = self else { return }
            guard self.cmPendingAutoMinimize, self.isVisible, !self.isMiniaturized else {
                self.cmAutoMinimizePolling = false
                self.cmPendingAutoMinimize = false
                self.cmReadyStableTicks = 0
                self.cmAutoMinimizePollCount = 0
                return
            }
            self.cmAutoMinimizePollCount += 1
            // 最多轮询 30 次（15 秒），避免被全屏应用长期遮挡时无限空转
            if self.cmAutoMinimizePollCount > 30 {
                self.cmAutoMinimizePolling = false
                self.cmPendingAutoMinimize = false
                self.cmReadyStableTicks = 0
                self.cmAutoMinimizePollCount = 0
                return
            }
            if self.isCmReadyForThumbnail() {
                self.cmEverRenderedOnscreen = true
                self.cmReadyStableTicks += 1
                // 连续两次确认窗口已真实上屏合成（约 1s），确保 Dock 抓到完整白色窗口缩略图
                if self.cmReadyStableTicks >= 2 && (Self.isWindowOnscreen(windowNumber: self.windowNumber) || self.cmReadyStableTicks >= 3) {
                    self.cmAutoMinimizePolling = false
                    self.cmPendingAutoMinimize = false
                    self.cmReadyStableTicks = 0
                    self.cmAutoMinimizePollCount = 0
                    self.displayIfNeeded()
                    self.performSuperMiniaturize()
                    return
                }
            } else {
                self.cmReadyStableTicks = 0
            }
            self.pollCmAutoMinimize()
        }
    }

    override public func miniaturize(_ sender: Any?) {
        if CommandLine.arguments.contains("--cm") {
            self.isOpaque = true
            self.alphaValue = 1.0
            self.miniwindowImage = nil
            // 自动最小化（sender == nil）时，若窗口尚未在桌面真正合成显示（如触发了调度中心），
            // 先延后并轮询等待上屏，避免 Dock 抓到空白透明缩略图，也不依赖再次 becomeKey 才能触发。
            if sender == nil && (!cmEverRenderedOnscreen || !isCmReadyForThumbnail() || !Self.isWindowOnscreen(windowNumber: self.windowNumber)) {
                cmPendingAutoMinimize = true
                cmReadyStableTicks = 0
                scheduleCmAutoMinimizeCheck()
                return
            }
            cmPendingAutoMinimize = false
            cmAutoMinimizePolling = false
            cmReadyStableTicks = 0
            self.displayIfNeeded()
        }
        super.miniaturize(sender)
    }

    override public func deminiaturize(_ sender: Any?) {
        if CommandLine.arguments.contains("--cm") {
            cmPendingAutoMinimize = false
            cmAutoMinimizePolling = false
            cmReadyStableTicks = 0
            self.miniwindowImage = nil
        }
        super.deminiaturize(sender)
    }

    private static func isWindowOnscreen(windowNumber: Int) -> Bool {
        guard windowNumber > 0,
              let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] else {
            return false
        }
        return list.contains { ($0[kCGWindowNumber as String] as? Int) == windowNumber }
    }

    /// Override window theme.
    public func setWindowInterfaceMode(window: NSWindow, themeName: String) {
        window.appearance = NSAppearance(named: themeName == "light" ? .aqua : .darkAqua)
    }

    private func enableNativeRelativeMouseMode(channel: FlutterMethodChannel) -> Bool {
        assert(Thread.isMainThread, "enableNativeRelativeMouseMode must be called on the main thread")
        let state = RelativeMouseState.shared
        if state.enabled {
            // Already enabled: update the channel so this caller receives deltas.
            state.deltaChannel = channel
            return true
        }

        // Dissociate mouse from cursor position - this locks the cursor in place
        // Do this FIRST before setting any state
        let result = CGAssociateMouseAndMouseCursorPosition(0)
        if result != CGError.success {
            NSLog("[RustDesk] Failed to dissociate mouse from cursor position: %d", result.rawValue)
            return false
        }

        // Only set state after CG call succeeds
        state.deltaChannel = channel
        state.accumulatedDeltaX = 0
        state.accumulatedDeltaY = 0

        // Add local event monitor to capture mouse delta.
        // Note: Local event monitors are always called on the main thread,
        // so accessing main-thread-only state is safe here.
        state.eventMonitor = NSEvent.addLocalMonitorForEvents(matching: [.mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged]) { [weak state] event in
            guard let state = state else { return event }
            // Guard against race: mode may be disabled between weak capture and this check.
            guard state.enabled else { return event }
            let deltaX = event.deltaX
            let deltaY = event.deltaY

            if deltaX != 0 || deltaY != 0 {
                // Accumulate delta (main thread only - NSEvent local monitors always run on main thread)
                state.accumulatedDeltaX += deltaX
                state.accumulatedDeltaY += deltaY

                // Only send if we have integer movement
                let intX = Int(state.accumulatedDeltaX)
                let intY = Int(state.accumulatedDeltaY)

                if intX != 0 || intY != 0 {
                    state.accumulatedDeltaX -= CGFloat(intX)
                    state.accumulatedDeltaY -= CGFloat(intY)

                    // Send delta to Flutter (already on main thread)
                    state.deltaChannel?.invokeMethod("onMouseDelta", arguments: ["dx": intX, "dy": intY])
                }
            }

            return event
        }

        // Check if monitor was created successfully
        if state.eventMonitor == nil {
            NSLog("[RustDesk] Failed to create event monitor for relative mouse mode")
            // Re-associate mouse since we failed
            CGAssociateMouseAndMouseCursorPosition(1)
            state.deltaChannel = nil
            return false
        }

        // Set enabled LAST after everything succeeds
        state.enabled = true
        return true
    }

    private func disableNativeRelativeMouseMode() {
        assert(Thread.isMainThread, "disableNativeRelativeMouseMode must be called on the main thread")
        let state = RelativeMouseState.shared
        if !state.enabled { return }

        state.enabled = false

        // Remove event monitor
        if let monitor = state.eventMonitor {
            NSEvent.removeMonitor(monitor)
            state.eventMonitor = nil
        }

        state.deltaChannel = nil
        state.accumulatedDeltaX = 0
        state.accumulatedDeltaY = 0

        // Re-associate mouse with cursor position (non-blocking with async retry)
        let result = CGAssociateMouseAndMouseCursorPosition(1)
        if result != CGError.success {
            NSLog("[RustDesk] Failed to re-associate mouse with cursor position: %d, scheduling retry...", result.rawValue)
            // Non-blocking retry after 50ms
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                let retryResult = CGAssociateMouseAndMouseCursorPosition(1)
                if retryResult != CGError.success {
                    NSLog("[RustDesk] Retry failed to re-associate mouse: %d. Cursor may remain locked.", retryResult.rawValue)
                }
            }
        }
    }

    public func setMethodHandler(registrar: FlutterPluginRegistrar) {
        let channel = FlutterMethodChannel(name: "org.rustdesk.rustdesk/host", binaryMessenger: registrar.messenger)
        channel.setMethodCallHandler({
            (call, result) -> Void in
                switch call.method {
                case "setWindowTheme":
                    let arg = call.arguments as! [String: Any]
                    let themeName = arg["themeName"] as? String
                    guard let window = registrar.view?.window else {
                        result(nil)
                        return
                    }
                    self.setWindowInterfaceMode(window: window,themeName: themeName ?? "light")
                    result(nil)
                    break;
                case "terminate":
                    NSApplication.shared.terminate(self)
                    result(nil)
                case "canRecordAudio":
                    switch AVCaptureDevice.authorizationStatus(for: .audio) {
                    case .authorized:
                        result(1)
                        break
                    case .notDetermined:
                        result(0)
                        break
                    default:
                        result(-1)
                        break
                    }
                case "requestRecordAudio":
                    AVCaptureDevice.requestAccess(for: .audio, completionHandler: { granted in
                        DispatchQueue.main.async {
                            result(granted)
                        }
                    })
                    break
                case "bumpMouse":
                    var dx = 0
                    var dy = 0

                    if let argMap = call.arguments as? [String: Any] {
                        dx = (argMap["dx"] as? Int) ?? 0
                        dy = (argMap["dy"] as? Int) ?? 0
                    }
                    else if let argList = call.arguments as? [Any] {
                        dx = argList.count >= 1 ? (argList[0] as? Int) ?? 0 : 0
                        dy = argList.count >= 2 ? (argList[1] as? Int) ?? 0 : 0
                    }

                    var mouseLoc: CGPoint

                    if let dummyEvent = CGEvent(source: nil) { // can this ever fail?
                        mouseLoc = dummyEvent.location
                    }
                    else if let screenFrame = NSScreen.screens.first?.frame {
                        // NeXTStep: Origin is lower-left of primary screen, positive is up
                        // Cocoa Core Graphics: Origin is upper-left of primary screen, positive is down
                        let nsMouseLoc = NSEvent.mouseLocation

                        mouseLoc = CGPoint(
                            x: nsMouseLoc.x,
                            y: NSHeight(screenFrame) - nsMouseLoc.y)
                    }
                    else {
                        result(false)
                        break
                    }

                    let newLoc = CGPoint(x: mouseLoc.x + CGFloat(dx), y: mouseLoc.y + CGFloat(dy))

                    CGDisplayMoveCursorToPoint(0, newLoc)

                    // By default, Cocoa suppresses mouse events briefly after a call to warp the
                    // cursor to a new location. This is good if you want to draw the user's
                    // attention to the fact that the mouse is now in a particular location, but
                    // it's bad in this case; we get called as part of the handling of edge
                    // scrolling, which means the mouse is typically still in motion, and we want
                    // the cursor to keep moving smoothly uninterrupted.
                    //
                    // This function's main action is to toggle whether the mouse cursor is
                    // associated with the mouse position, but setting it to true when it's
                    // already true has the side-effect of cancelling this motion suppression.
                    //
                    // However, we must NOT call this when relative mouse mode is active,
                    // as it would break the pointer lock established by enableNativeRelativeMouseMode.
                    if !RelativeMouseState.shared.enabled {
                        CGAssociateMouseAndMouseCursorPosition(1 /* true */)
                    }

                    result(true)

                case "enableNativeRelativeMouseMode":
                    let success = self.enableNativeRelativeMouseMode(channel: channel)
                    result(success)

                case "disableNativeRelativeMouseMode":
                    self.disableNativeRelativeMouseMode()
                    result(true)

                case "getMacOSWorkAreaSize":
                    guard Thread.isMainThread,
                          let window = registrar.view?.window,
                          let size = MainFlutterWindow.fullscreenWorkAreaSizes
                            .object(forKey: window)?.sizeValue else {
                        result(nil)
                        break
                    }
                    result([Double(size.width), Double(size.height)])

                default:
                    result(FlutterMethodNotImplemented)
                }
        })
    }
}
