import Cocoa
import AVFoundation
import FlutterMacOS
import desktop_multi_window
// import bitsdojo_window_macos

import app_links
import desktop_drop
import device_info_plus
import flutter_custom_cursor
import package_info_plus
import screen_retriever
import sqflite_darwin
// import tray_manager
import url_launcher_macos
import wakelock_plus
import window_manager
import window_size
import texture_rgba_renderer

// A Space switch can leave the pointer stationary over a fullscreen viewer.
// Observe each engine's own window for the lifetime of its Dart subscription.
private final class KeyboardWindowFocus: NSObject, FlutterStreamHandler {
    private weak var view: NSView?
    private var sink: FlutterEventSink?

    init(view: NSView?) {
        self.view = view
        super.init()
    }

    static func isFocused(_ window: NSWindow) -> Bool {
        return NSApp.isActive && window.isKeyWindow && window.isOnActiveSpace
            && window.isVisible && !window.isMiniaturized
    }

    func onListen(withArguments arguments: Any?, eventSink events: @escaping FlutterEventSink) -> FlutterError? {
        stop()
        sink = events
        let center = NotificationCenter.default
        for name in [NSApplication.didBecomeActiveNotification,
                     NSApplication.didResignActiveNotification,
                     NSWindow.didBecomeKeyNotification,
                     NSWindow.didResignKeyNotification] {
            center.addObserver(self, selector: #selector(updateFocus(_:)), name: name, object: nil)
        }
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(updateFocus(_:)),
            name: NSWorkspace.activeSpaceDidChangeNotification, object: nil)
        return nil
    }

    @objc private func updateFocus(_ notification: Notification) {
        guard let window = view?.window else { return }
        if let changed = notification.object as? NSWindow, changed !== window { return }
        sink?(Self.isFocused(window))
    }

    func onCancel(withArguments arguments: Any?) -> FlutterError? {
        stop()
        return nil
    }

    private func stop() {
        NotificationCenter.default.removeObserver(self)
        NSWorkspace.shared.notificationCenter.removeObserver(self)
        sink = nil
    }

    deinit { stop() }
}

// Global state for relative mouse mode
// All properties and methods must be accessed on the main thread since they
// interact with NSEvent monitors, CoreGraphics APIs, and Flutter channels.
// Keep this state explicitly main-thread confined for synchronous callbacks.
class RelativeMouseState {
    static let shared = RelativeMouseState()

    var enabled = false
    var eventMonitor: Any?
    var deltaChannel: FlutterMethodChannel?
    var accumulatedDeltaX: CGFloat = 0
    var accumulatedDeltaY: CGFloat = 0

    private init() {}
}

private struct TabMenuEntry {
    let windowId: Int
    let tabId: String
    let title: String
    let selected: Bool
}

private final class TabMenuSelection: NSObject {
    let windowId: Int
    let tabId: String

    init(windowId: Int, tabId: String) {
        self.windowId = windowId
        self.tabId = tabId
    }
}

private final class TabMenuManager: NSObject {
    static let shared = TabMenuManager()

    private var mainChannel: FlutterMethodChannel?
    private var entriesByWindowId: [Int: [TabMenuEntry]] = [:]
    private var tabsInFullscreen = false
    private let tabsMenu = NSMenu(title: "Tabs")
    private weak var tabsMenuItem: NSMenuItem?

    private override init() {
        tabsMenu.autoenablesItems = false
        super.init()
    }

    func setMainChannel(_ channel: FlutterMethodChannel) {
        if mainChannel == nil {
            mainChannel = channel
        }
    }

    func update(windowId: Int, rawEntries: [[String: Any]], tabsInFullscreen: Bool?) {
        assert(Thread.isMainThread, "Tab menu updates must run on the main thread")
        ensureMenuInstalled()

        if let tabsInFullscreen = tabsInFullscreen {
            self.tabsInFullscreen = tabsInFullscreen
        }

        let entries = rawEntries.compactMap { raw -> TabMenuEntry? in
            guard let tabId = raw["tabId"] as? String, !tabId.isEmpty else {
                return nil
            }
            let title = (raw["title"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? tabId
            let selected = Self.boolValue(raw["selected"]) ?? false
            return TabMenuEntry(windowId: windowId, tabId: tabId, title: title, selected: selected)
        }

        if entries.isEmpty {
            entriesByWindowId.removeValue(forKey: windowId)
        } else {
            entriesByWindowId[windowId] = entries
        }

        rebuildMenu()
    }

    func updateTabsInFullscreen(_ value: Bool) {
        assert(Thread.isMainThread, "Tab menu updates must run on the main thread")
        tabsInFullscreen = value
        ensureMenuInstalled()
        rebuildMenu()
    }

    private func ensureMenuInstalled() {
        guard tabsMenuItem == nil else { return }
        guard let windowMenu = NSApplication.shared.windowsMenu
            ?? NSApplication.shared.mainMenu?.item(withTitle: "Window")?.submenu else {
            return
        }

        if NSApplication.shared.windowsMenu == nil {
            NSApplication.shared.windowsMenu = windowMenu
        }

        let item = NSMenuItem(title: "Tabs", action: nil, keyEquivalent: "")
        item.submenu = tabsMenu

        if let separatorIndex = windowMenu.items.firstIndex(where: { $0.isSeparatorItem }) {
            windowMenu.insertItem(item, at: separatorIndex)
        } else {
            windowMenu.addItem(NSMenuItem.separator())
            windowMenu.addItem(item)
        }

        tabsMenuItem = item
    }

    private func rebuildMenu() {
        tabsMenu.removeAllItems()

        let visibilityItem = NSMenuItem(
            title: "Tabs in fullscreen",
            action: #selector(toggleTabsInFullscreen(_:)),
            keyEquivalent: ""
        )
        visibilityItem.target = self
        visibilityItem.state = tabsInFullscreen ? .on : .off
        tabsMenu.addItem(visibilityItem)
        tabsMenu.addItem(NSMenuItem.separator())

        let sortedWindowIds = entriesByWindowId.keys.sorted()
        if sortedWindowIds.isEmpty {
            let emptyItem = NSMenuItem(title: "No Tabs", action: nil, keyEquivalent: "")
            emptyItem.isEnabled = false
            tabsMenu.addItem(emptyItem)
            return
        }

        var addedAnyItem = false
        for windowId in sortedWindowIds {
            guard let entries = entriesByWindowId[windowId], !entries.isEmpty else {
                continue
            }
            if addedAnyItem {
                tabsMenu.addItem(NSMenuItem.separator())
            }
            for entry in entries {
                let item = NSMenuItem(title: entry.title, action: #selector(selectTab(_:)), keyEquivalent: "")
                item.target = self
                item.state = entry.selected ? .on : .off
                item.representedObject = TabMenuSelection(windowId: entry.windowId, tabId: entry.tabId)
                tabsMenu.addItem(item)
                addedAnyItem = true
            }
        }
    }

    @objc private func selectTab(_ sender: NSMenuItem) {
        guard let selection = sender.representedObject as? TabMenuSelection else {
            return
        }
        mainChannel?.invokeMethod("activateTab", arguments: [
            "windowId": selection.windowId,
            "tabId": selection.tabId,
        ])
    }

    @objc private func toggleTabsInFullscreen(_ sender: NSMenuItem) {
        tabsInFullscreen.toggle()
        rebuildMenu()
        mainChannel?.invokeMethod("setTabsInFullscreen", arguments: [
            "value": tabsInFullscreen,
        ])
    }

    static func boolValue(_ value: Any?) -> Bool? {
        if let value = value as? Bool {
            return value
        }
        if let value = value as? NSNumber {
            return value.boolValue
        }
        return nil
    }

    static func intValue(_ value: Any?) -> Int? {
        if let value = value as? Int {
            return value
        }
        if let value = value as? NSNumber {
            return value.intValue
        }
        return nil
    }
}

class MainFlutterWindow: NSWindow {
    private var mainHostChannel: FlutterMethodChannel?

    func persistGeometryBeforeExit(completion: @escaping () -> Void) {
        guard let channel = mainHostChannel else {
            completion()
            return
        }
        channel.invokeMethod("saveWindowGeometry", arguments: nil) { _ in
            completion()
        }
    }

    override func awakeFromNib() {
        rustdesk_core_main();
        let flutterViewController = FlutterViewController.init()
        let windowFrame = self.frame
        self.contentViewController = flutterViewController
        self.setFrame(windowFrame, display: true)
        // register self method handler
        let registrar = flutterViewController.registrar(forPlugin: "RustDeskPlugin")
        setMethodHandler(registrar: registrar, isMainWindow: true)

        RegisterGeneratedPlugins(registry: flutterViewController)

        FlutterMultiWindowPlugin.setOnWindowCreatedCallback { controller in
            // Register the plugin which you want access from other isolate.
            // DesktopLifecyclePlugin.register(with: controller.registrar(forPlugin: "DesktopLifecyclePlugin"))
            // Note: copy below from above RegisterGeneratedPlugins
            self.setMethodHandler(registrar: controller.registrar(forPlugin: "RustDeskPlugin"))
            AppLinksMacosPlugin.register(with: controller.registrar(forPlugin: "AppLinksMacosPlugin"))
            DesktopDropPlugin.register(with: controller.registrar(forPlugin: "DesktopDropPlugin"))
            DeviceInfoPlusMacosPlugin.register(with: controller.registrar(forPlugin: "DeviceInfoPlusMacosPlugin"))
            FlutterCustomCursorPlugin.register(with: controller.registrar(forPlugin: "FlutterCustomCursorPlugin"))
            FPPPackageInfoPlusPlugin.register(with: controller.registrar(forPlugin: "FPPPackageInfoPlusPlugin"))
            SqflitePlugin.register(with: controller.registrar(forPlugin: "SqflitePlugin"))
            // TrayManagerPlugin.register(with: controller.registrar(forPlugin: "TrayManagerPlugin"))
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

    private func focusArgument(from arguments: Any?) -> Bool? {
        guard let arguments = arguments else {
            return true
        }
        guard let argumentMap = arguments as? [String: Any] else {
            return nil
        }
        guard let focusValue = argumentMap["focus"] else {
            return true
        }
        if let focus = focusValue as? NSNumber {
            let objCType = String(cString: focus.objCType)
            guard objCType == "c" || objCType == "B" else {
                return nil
            }
            return focus.boolValue
        }
        return nil
    }

    private func showConnectionWindow(window: NSWindow, focus: Bool) -> Bool {
        if focus {
            window.makeKeyAndOrderFront(nil)
            NSApplication.shared.activate(ignoringOtherApps: true)
            return true
        }

        // AppKit documents ordering without changing key/main status, but does
        // not specify activation behavior for deminiaturize.
        if window.isMiniaturized {
            window.deminiaturize(nil)
        }
        window.orderFrontRegardless()
        return true
    }

    private func isConnectionWindowFocused(window: NSWindow) -> Bool {
        return KeyboardWindowFocus.isFocused(window)
    }

    public func setMethodHandler(registrar: FlutterPluginRegistrar, isMainWindow: Bool = false) {
        let focusChannel = FlutterEventChannel(
            name: "org.rustdesk.rustdesk/keyboardFocus", binaryMessenger: registrar.messenger)
        focusChannel.setStreamHandler(KeyboardWindowFocus(view: registrar.view))
        let channel = FlutterMethodChannel(name: "org.rustdesk.rustdesk/host", binaryMessenger: registrar.messenger)
        if isMainWindow {
            mainHostChannel = channel
            TabMenuManager.shared.setMainChannel(channel)
        }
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
                case "showConnectionWindow":
                    guard let window = registrar.view?.window,
                          let focus = self.focusArgument(from: call.arguments) else {
                        result(false)
                        break
                    }
                    result(self.showConnectionWindow(window: window, focus: focus))
                case "isConnectionWindowFocused":
                    guard let window = registrar.view?.window else {
                        result(false)
                        break
                    }
                    result(self.isConnectionWindowFocused(window: window))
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

                case "updateTabMenu":
                    guard let argMap = call.arguments as? [String: Any],
                          let windowId = TabMenuManager.intValue(argMap["windowId"]),
                          let entries = argMap["entries"] as? [[String: Any]] else {
                        result(false)
                        break
                    }
                    TabMenuManager.shared.update(
                        windowId: windowId,
                        rawEntries: entries,
                        tabsInFullscreen: TabMenuManager.boolValue(argMap["tabsInFullscreen"])
                    )
                    result(true)

                case "updateTabsInFullscreen":
                    guard let argMap = call.arguments as? [String: Any],
                          let value = TabMenuManager.boolValue(argMap["value"]) else {
                        result(false)
                        break
                    }
                    TabMenuManager.shared.updateTabsInFullscreen(value)
                    result(true)

                default:
                    result(FlutterMethodNotImplemented)
                }
        })
    }
}
