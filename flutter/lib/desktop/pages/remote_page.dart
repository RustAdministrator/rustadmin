import 'package:flutter_hbb/utils/platform_channel.dart';
import 'dart:async';

import 'package:desktop_multi_window/desktop_multi_window.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter/scheduler.dart';
import 'package:get/get.dart';
import 'package:provider/provider.dart';
import 'package:uuid/uuid.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:window_manager/window_manager.dart';

import '../../consts.dart';
import '../../common/widgets/overlay.dart';
import '../../common/widgets/remote_input.dart';
import '../../common/widgets/display_render_status.dart';
import '../../common.dart';
import '../../common/resource_modes.dart';
import '../../common/session_peer_settings.dart';
import '../../common/widgets/dialog.dart';
import '../../common/widgets/toolbar.dart';
import '../../models/model.dart';
import '../../models/input_model.dart';
import '../../models/platform_model.dart';
import '../../common/shared_state.dart';
import '../../utils/image.dart';
import '../../utils/viewer_refresh_rate.dart';
import '../widgets/remote_toolbar.dart';
import '../widgets/kb_layout_type_chooser.dart';
import '../widgets/tabbar_widget.dart';
import '../session_tab.dart';
import 'quality_monitor_window.dart';
import '../../models/handoff_start_watch.dart';

import 'package:flutter_hbb/native/custom_cursor.dart'
    if (dart.library.html) 'package:flutter_hbb/web/custom_cursor.dart';

final SimpleWrapper<bool> _firstEnterImage = SimpleWrapper(false);

// Used to skip session close if "move to new window" is clicked.
final Map<String, bool> closeSessionOnDispose = {};

void initializeDesktopRemoteInputSource() {
  bind.mainInitInputSource();
  stateGlobal.getInputSource(force: true);
}

bool shouldRearmDesktopRemoteInputOnPointerDown({
  required bool isWindowsPlatform,
  required bool isMacOSPlatform,
  required bool cursorOverImage,
}) {
  return isWindowsPlatform || isMacOSPlatform || !cursorOverImage;
}

class RemotePage extends StatefulWidget {
  RemotePage({
    Key? key,
    required this.id,
    required this.toolbarState,
    this.sessionId,
    this.tabWindowId,
    this.transferSourceSessionId,
    this.password,
    this.display,
    this.displays,
    this.tabController,
    this.switchUuid,
    this.forceRelay,
    this.isSharedPassword,
    this.pendingCachedPeerData,
    this.sessionTabKey,
    this.windowHost,
    this.focusOnOpen = true,
  }) : super(key: key) {
    initSharedStates(id);
  }

  final String id;
  final SessionID? sessionId;
  final int? tabWindowId;
  final String? transferSourceSessionId;
  final int? display;
  final List<int>? displays;
  final String? password;
  final ToolbarState toolbarState;
  final String? switchUuid;
  final bool? forceRelay;
  final bool? isSharedPassword;
  final String? pendingCachedPeerData;
  final SessionTabKey? sessionTabKey;
  final SessionWindowHost? windowHost;
  final bool focusOnOpen;
  final SimpleWrapper<State<RemotePage>?> _lastState = SimpleWrapper(null);
  final DesktopTabController? tabController;

  FFI get ffi => (_lastState.value! as _RemotePageState)._ffi;

  void reconnectIfStaleOnActivation() {
    final state = _lastState.value;
    if (state is _RemotePageState) {
      state.reconnectIfStaleOnActivation();
    }
  }

  void requestKeyboardFocus({bool preserveEditableTextFocus = false}) {
    final state = _lastState.value;
    if (state is _RemotePageState) {
      state.scheduleKeyboardFocus(
        preserveEditableTextFocus: preserveEditableTextFocus,
      );
    }
  }

  void activateKeyboardInput() {
    final state = _lastState.value;
    if (state is _RemotePageState) {
      state.activateKeyboardInput();
    }
  }

  Future<void> prepareForSessionTransfer() async {
    final state = _lastState.value;
    if (state is _RemotePageState) {
      await state.prepareForSessionTransfer();
    }
  }

  @override
  State<RemotePage> createState() {
    final state = _RemotePageState(id);
    _lastState.value = state;
    return state;
  }
}

class _RemotePageState extends State<RemotePage>
    with
        AutomaticKeepAliveClientMixin,
        MultiWindowListener,
        WindowListener,
        WidgetsBindingObserver,
        TickerProviderStateMixin {
  Timer? _timer;
  Timer? _handoffStartTimer;
  bool _disposed = false;
  bool _awaitingWindowActivation = false;
  bool _windowMinimized = false;
  bool _videoVisibilityReady = false;
  bool _videoVisibilitySawFirstImage = false;
  late final String _videoVisibilityOwner;
  late final VideoVisibilityReporter _videoVisibilityReporter;
  StreamSubscription<DesktopTabState>? _tabStateSubscription;
  DesktopQualityMonitorWindowController? _qualityMonitorWindowController;
  int _keyboardFocusGeneration = 0;
  final _keyboardActivation = RemoteKeyboardActivation();
  StreamSubscription<bool>? _macKeyboardFocus;
  late bool _wasActiveTab;
  bool _transferring = false;
  String keyboardMode = "legacy";
  bool _isWindowBlur = false;
  final _cursorOverImage = false.obs;
  late RxBool _showRemoteCursor;
  late RxBool _zoomCursor;
  late RxBool _remoteCursorMoved;
  late RxBool _keyboardEnabled;
  final _uniqueKey = UniqueKey();

  var _blockableOverlayState = BlockableOverlayState();

  final FocusNode _rawKeyFocusNode = FocusNode(debugLabel: "rawkeyFocusNode");

  // Debounce timer for pointer lock center updates during window events.
  // Uses kDefaultPointerLockCenterThrottleMs from consts.dart for the duration.
  Timer? _pointerLockCenterDebounceTimer;

  // We need `_instanceIdOnEnterOrLeaveImage4Toolbar` together with `_onEnterOrLeaveImage4Toolbar`
  // to identify the toolbar instance and its callback function.
  int? _instanceIdOnEnterOrLeaveImage4Toolbar;
  Function(bool)? _onEnterOrLeaveImage4Toolbar;
  int? _instanceIdOnImagePointerState4Toolbar;
  ToolbarImagePointerHandler? _onImagePointerState4Toolbar;
  int? _instanceIdOnWindowPointerState4Toolbar;
  ToolbarWindowPointerHandler? _onWindowPointerState4Toolbar;
  Rect? _qualityMonitorBounds;

  late FFI _ffi;

  SessionID get sessionId => _ffi.sessionId;
  String get _sessionRegistrationKey =>
      widget.sessionTabKey?.value ?? widget.id;
  String get _tabControllerKey {
    final controller = widget.tabController;
    if (controller != null) {
      for (final tab in controller.state.value.tabs) {
        if (identical(tab.page, widget)) {
          return tab.key;
        }
      }
    }
    return widget.sessionTabKey?.value ?? widget.id;
  }

  bool get _isActiveTab {
    final controller = widget.tabController;
    if (controller == null) {
      return true;
    }
    final tabState = controller.state.value;
    if (tabState.tabs.isEmpty ||
        tabState.selected < 0 ||
        tabState.selected >= tabState.tabs.length) {
      return false;
    }
    return identical(tabState.selectedTabInfo.page, widget);
  }

  void _reportVideoVisibility() {
    if (_disposed || !_videoVisibilityReady) return;
    final visible = shouldKeepRemoteVideoVisible(
      activeTab: _isActiveTab,
      windowMinimized: _windowMinimized,
      recording: _ffi.recordingModel.start,
    );
    unawaited(_videoVisibilityReporter.update(visible));
  }

  void _onTabStateChanged(DesktopTabState _) {
    _reportVideoVisibility();
    final active = _isActiveTab;
    if (_wasActiveTab && !active) {
      _releaseKeyboardCapture();
    }
    _wasActiveTab = active;
  }

  // The refresh rate of the screen this window is on, for the playout clock of
  // the Movie profile.
  final _refreshRateReporter = ViewerRefreshRateReporter(
    (millihz) => bind.mainSetCommon(
      key: 'viewer-display-refresh-millihz',
      value: millihz.toString(),
    ),
  );

  void _reportDisplayRefreshRate() {
    // The web client has no native playout clock to tell.
    if (isWeb) return;
    final views = WidgetsBinding.instance.platformDispatcher.views;
    _refreshRateReporter.updateFromView(views.firstOrNull);
  }

  @override
  void didChangeMetrics() {
    super.didChangeMetrics();
    // The window may have moved to a screen with another refresh rate.
    _reportDisplayRefreshRate();
  }

  void _onRecordingChanged() => _reportVideoVisibility();

  Future<void> _unregisterVideoVisibility() async {
    try {
      await _videoVisibilityReporter.update(null);
    } catch (error, stackTrace) {
      debugPrint('Failed to unregister video visibility: $error');
      debugPrintStack(stackTrace: stackTrace);
    }
  }

  bool get _hasEditableTextFocus {
    final context = FocusManager.instance.primaryFocus?.context;
    if (context == null) {
      return false;
    }
    return context.widget is EditableText ||
        context.findAncestorWidgetOfExactType<EditableText>() != null;
  }

  void _requestKeyboardFocusNow({
    required bool preserveEditableTextFocus,
  }) {
    if (!mounted ||
        _disposed ||
        _transferring ||
        _windowMinimized ||
        !shouldRestoreRemoteKeyboardFocus(
          windowBlurred: _isWindowBlur,
          activationPending: _awaitingWindowActivation || stateGlobal.connectionActivationPending,
          canRequestFocus: _rawKeyFocusNode.canRequestFocus,
          activeTab: _isActiveTab,
          editableTextFocused:
              preserveEditableTextFocus && _hasEditableTextFocus,
        )) {
      return;
    }
    if (!_rawKeyFocusNode.hasFocus) {
      _rawKeyFocusNode.requestFocus();
    }
  }

  void scheduleKeyboardFocus({bool preserveEditableTextFocus = false}) {
    final generation = ++_keyboardFocusGeneration;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || generation != _keyboardFocusGeneration) {
        return;
      }
      _requestKeyboardFocusNow(
        preserveEditableTextFocus: preserveEditableTextFocus,
      );
    });
    // A static desktop may not produce another video frame after a switch.
    WidgetsBinding.instance.ensureVisualUpdate();
  }

  bool get _canActivate =>
      mounted && !_disposed && !_transferring && !_windowMinimized && _isActiveTab;

  bool get _restoreCaptureOnFocus => shouldResumeRemoteKeyboardCapture(
        cursorOverImage: _cursorOverImage.value,
        macOSFullscreen: isMacOS && stateGlobal.fullscreen.value,
        windowsCanvasFocused: isWindows && _rawKeyFocusNode.hasFocus,
      );

  void activateKeyboardInput() async {
    if (!_canActivate) return;
    if (_isWindowBlur ||
        _awaitingWindowActivation ||
        stateGlobal.connectionActivationPending) {
      if (!await _verifyWindowFocus() || !_canActivate) return;
      _isWindowBlur = false;
      _awaitingWindowActivation = false;
      stateGlobal.connectionActivationPending = false;
    }
    scheduleKeyboardFocus();
    if (_restoreCaptureOnFocus) _enterRemoteInput();
  }

  Future<bool> _verifyWindowFocus() async {
    try {
      return await _keyboardActivation.verify(
        RdPlatformChannel.instance.isConnectionWindowFocused,
      );
    } on PlatformException {
      return false;
    } on MissingPluginException {
      return false;
    }
  }

  void _releaseKeyboardCapture() {
    _keyboardActivation.cancel();
    _keyboardFocusGeneration++;
    if (!_transferring) _ffi.inputModel.setNativeKeyboardFocus(false);
  }

  void _enterRemoteInput({bool keyboardOnly = false}) async {
    if (!_canActivate ||
        _awaitingWindowActivation ||
        stateGlobal.connectionActivationPending) {
      return;
    }
    if (isWindows || isMacOS) {
      if (!await _verifyWindowFocus() ||
          !_canActivate ||
          _isWindowBlur ||
          _awaitingWindowActivation ||
          stateGlobal.connectionActivationPending ||
          !_rawKeyFocusNode.canRequestFocus ||
          _hasEditableTextFocus) {
        return;
      }
    }
    if (keyboardOnly) {
      _ffi.inputModel.setNativeKeyboardFocus(true);
    } else {
      _ffi.inputModel.enterOrLeave(true);
    }
  }

  void _onMacKeyboardFocus(bool focused) {
    if (!mounted || _disposed || _transferring) return;
    if (focused) {
      onWindowFocus();
    } else {
      onWindowBlur();
    }
  }

  void _handleToolbarMenuFocusChanged(bool menuOpen) {
    _keyboardFocusGeneration += 1;
    _rawKeyFocusNode.canRequestFocus = !menuOpen;
    if (menuOpen) {
      if (isWindows || isMacOS) _releaseKeyboardCapture();
    } else {
      scheduleKeyboardFocus(preserveEditableTextFocus: true);
      if ((isWindows || isMacOS) && _restoreCaptureOnFocus) {
        _enterRemoteInput(keyboardOnly: true);
      }
    }
  }

  Future<void> prepareForSessionTransfer() async {
    _releaseKeyboardCapture();
    // The destination reuses the session ID. Late focus and dispose events
    // from this page must not take or release its keyboard.
    _transferring = true;
    // Stop the native renderer before the destination registers a texture for
    // this same Rust session/display. Closing a still-registered plugin texture
    // can race the render thread and crash inside texture_rgba_renderer.
    try {
      await _ffi.textureModel.onRemotePageDispose(true);
    } catch (_) {
      _transferring = false;
      activateKeyboardInput();
      rethrow;
    }
  }

  _RemotePageState(String id) {
    _initStates(id);
  }

  void _initStates(String id) {
    _zoomCursor = PeerBoolOption.find(id, kOptionZoomCursor);
    _showRemoteCursor = ShowRemoteCursorState.find(id);
    _keyboardEnabled = KeyboardEnabledState.find(id);
    _remoteCursorMoved = RemoteCursorMovedState.find(id);
  }

  @override
  void initState() {
    super.initState();
    // Detached sessions initialize this in DesktopRemoteScreen, but sessions
    // hosted by the main window construct RemotePage directly.
    initializeDesktopRemoteInputSource();
    WidgetsBinding.instance.addObserver(this);
    _reportDisplayRefreshRate();
    _awaitingWindowActivation = !widget.focusOnOpen;
    _ffi = FFI(widget.sessionId);
    _ffi.dialogManager.sessionTabKey = widget.sessionTabKey?.value;
    _videoVisibilityOwner = 'remote-page:${Uuid().v4()}';
    _videoVisibilityReporter = VideoVisibilityReporter(
      (visible) => bind.sessionUpdateVideoVisibility(
        sessionId: _ffi.sessionId,
        owner: _videoVisibilityOwner,
        visible: visible,
      ),
    );
    _windowMinimized = stateGlobal.isMinimized;
    _ffi.recordingModel.addListener(_onRecordingChanged);
    _wasActiveTab = _isActiveTab;
    if (isMacOS) {
      _macKeyboardFocus = RdPlatformChannel.instance.keyboardWindowFocus.listen(
        _onMacKeyboardFocus,
      );
    }
    _tabStateSubscription = widget.tabController?.state.listen(
      _onTabStateChanged,
    );
    _ffi.ffiModel.reconnectController.attachFreshRestart(_restartStaleSession);
    Get.put<FFI>(_ffi, tag: _sessionRegistrationKey);
    _ffi.imageModel.addCallbackOnFirstImage((String peerId) {
      _ffi.canvasModel.activateLocalCursor();
      showKBLayoutTypeChooserIfNeeded(
        _ffi.ffiModel.pi.platform,
        _ffi.dialogManager,
      );
      _ffi.recordingModel.updateStatus(
        bind.sessionGetIsRecording(sessionId: _ffi.sessionId),
      );
      // onEvent2UIRgba invokes this after waitForFirstImage is rearmed by a
      // reconnect, so start a new native visibility epoch at that boundary.
      if (_videoVisibilityReady && _videoVisibilitySawFirstImage) {
        _videoVisibilityReporter.reset();
        _reportVideoVisibility();
      }
      _videoVisibilitySawFirstImage = true;
    });
    _ffi.canvasModel.initializeEdgeScrollFallback(this);
    final startFuture = _ffi.start(
      widget.id,
      password: widget.password,
      isSharedPassword: widget.isSharedPassword,
      switchUuid: widget.switchUuid,
      forceRelay: widget.forceRelay,
      tabWindowId: widget.tabWindowId,
      display: widget.display,
      displays: widget.displays,
      attachExisting: widget.pendingCachedPeerData != null,
      cachedPeerData: widget.pendingCachedPeerData,
      hostWindowId: widget.windowHost?.windowId,
      transferSourceSessionId: widget.transferSourceSessionId,
    );
    final startWatch = HandoffStartWatch(
      handoff: widget.pendingCachedPeerData != null,
    );
    final startStopwatch = Stopwatch()..start();
    if (startWatch.handoff) {
      _handoffStartTimer = Timer(HandoffStartWatch.warnAfter, () {
        if (_disposed || !startWatch.stuck) return;
        logUiEvent(
            'remote tab: the session handed over after login has not started after '
            '${HandoffStartWatch.warnAfter.inSeconds} s, session=$sessionId',
            level: 'warn');
      });
    }
    unawaited(
      startFuture.then<void>(
        (_) {
          startWatch.started();
          _handoffStartTimer?.cancel();
          if (startWatch.handoff) {
            logUiEvent('remote tab: the handed-over session started, session=$sessionId, '
                'elapsed_ms=${startStopwatch.elapsedMilliseconds}');
          }
          if (!mounted || _disposed) return;
          _videoVisibilityReporter.reset();
          _videoVisibilityReady = true;
          _reportVideoVisibility();
        },
        onError: (Object error, StackTrace stackTrace) {
          _handoffStartTimer?.cancel();
          logUiEvent(
              'remote tab: session start failed, session=$sessionId, '
              'handoff=${startWatch.handoff}: $error\n$stackTrace',
              level: 'error');
          if (!startWatch.failed() || !mounted || _disposed) return;
          _startHandedOverSessionAgain();
        },
      ),
    );
    WidgetsBinding.instance.addPostFrameCallback((_) {
      SystemChrome.setEnabledSystemUIMode(SystemUiMode.manual, overlays: []);
      if (widget.pendingCachedPeerData == null) {
        _ffi.dialogManager.showLoading(translate('Connecting...'),
            onCancel: _ffi.dialogManager.closeSession);
      }
    });
    WakelockManager.enable(_uniqueKey);

    _ffi.ffiModel.updateEventListener(sessionId, widget.id);
    if (!isWeb) bind.pluginSyncUi(syncTo: kAppTypeDesktopRemote);
    _ffi.qualityMonitorModel.checkShowQualityMonitor(sessionId);
    _qualityMonitorWindowController = DesktopQualityMonitorWindowController(
      model: _ffi.qualityMonitorModel,
      peerId: widget.id,
      sessionId: sessionId.toString(),
      sourceWindowId: widget.windowHost?.windowId ?? kMainWindowId,
    )..start();
    _ffi.dialogManager.loadMobileActionsOverlayVisible();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      // Session option should be set after models.dart/FFI.start
      final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
      _showRemoteCursor.value = liveSettings.readSync(
        LiveSessionSettingsRegistry.showRemoteCursor,
      );
      _zoomCursor.value = liveSettings.readSync(
        LiveSessionSettingsRegistry.zoomCursor,
      );
    });
    DesktopMultiWindow.addListener(this);
    if (widget.windowHost?.isMainWindow == true) {
      windowManager.addListener(this);
    }
    // if (!_isCustomCursorInited) {
    //   customCursorController.registerNeedUpdateCursorCallback(
    //       (String? lastKey, String? currentKey) async {
    //     if (_firstEnterImage.value) {
    //       _firstEnterImage.value = false;
    //       return true;
    //     }
    //     return lastKey == null || lastKey != currentKey;
    //   });
    //   _isCustomCursorInited = true;
    // }

    _blockableOverlayState.applyFfi(_ffi);
    // Call onSelected in post frame callback, since we cannot guarantee that the callback will not call setState.
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || _disposed || !_isActiveTab) return;
      widget.tabController?.onSelected?.call(_tabControllerKey);
    });

    // Register callback to cancel debounce timer when relative mouse mode is disabled
    _ffi.inputModel.onRelativeMouseModeDisabled =
        _cancelPointerLockCenterDebounceTimer;
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    super.didChangeAppLifecycleState(state);
    if (state == AppLifecycleState.resumed) {
      _ffi.ffiModel.reconnectController.checkElapsed();
    }
  }

  /// The session this tab took over after login did not start: start it again from this
  /// tab instead of leaving it empty. A second failure is shown.
  void _startHandedOverSessionAgain() {
    logUiEvent('remote tab: starting the session again from this tab, session=$sessionId',
        level: 'warn');
    unawaited(_restartStaleSession(
      widget.forceRelay == true,
      () => mounted && !_disposed,
    ).catchError((Object error, StackTrace stackTrace) {
      logUiEvent(
          'remote tab: starting the session again failed, session=$sessionId: '
          '$error\n$stackTrace',
          level: 'error');
      if (!mounted || _disposed) return;
      msgBox(sessionId, 'error', 'Connection Error', error.toString(), '',
          _ffi.dialogManager);
    }));
  }

  void reconnectIfStaleOnActivation() {
    _ffi.ffiModel.reconnectController.checkElapsed();
  }

  Future<void> _restartStaleSession(
      bool forceRelay, bool Function() isCurrent) async {
    if (_disposed || !isCurrent()) return;
    debugPrint('Fresh restart after desktop suspension: session=$sessionId');
    _videoVisibilityReady = false;
    await _unregisterVideoVisibility();
    _timer?.cancel();
    _timer = null;
    _ffi.dialogManager.dismissAll();
    _ffi.dialogManager.showLoading(translate('Connecting...'), onCancel: () {
      _ffi.ffiModel.reconnectController.stop();
      closeConnection(id: _tabControllerKey);
    });

    // Never close Rust behind SessionHandle's back: retire and drain the old
    // event lease, release native resources, then create a new single-use handle.
    await _ffi.resetSessionForReconnect(closeSession: true);
    if (_disposed || !isCurrent()) return;
    setState(() {});
    await _ffi.start(
      widget.id,
      password: widget.password,
      isSharedPassword: widget.isSharedPassword,
      switchUuid: widget.switchUuid,
      forceRelay: forceRelay || widget.forceRelay == true,
      display: widget.display,
      displays: widget.displays,
      hostWindowId: widget.windowHost?.windowId,
    );
    if (_disposed || !isCurrent()) return;
    _ffi.ffiModel.updateEventListener(sessionId, widget.id);
    if (!isWeb) bind.pluginSyncUi(syncTo: kAppTypeDesktopRemote);
    _ffi.qualityMonitorModel.checkShowQualityMonitor(sessionId);
    _videoVisibilityReporter.reset();
    _videoVisibilityReady = true;
    _reportVideoVisibility();
  }

  /// Cancel the pointer lock center debounce timer
  void _cancelPointerLockCenterDebounceTimer() {
    _pointerLockCenterDebounceTimer?.cancel();
    _pointerLockCenterDebounceTimer = null;
  }

  @override
  void onWindowBlur() {
    super.onWindowBlur();
    if (_disposed || _transferring) return;
    if (isWindows || isMacOS) {
      _isWindowBlur = true;
      _releaseKeyboardCapture();
      if (isWindows) _rawKeyFocusNode.unfocus();
    } else {
      // X11 grabs themselves cause focus changes. Keep Linux pointer-driven.
      _keyboardFocusGeneration++;
    }
    stateGlobal.isFocused.value = false;

    // Release remote keyboard state even when relative mouse mode is disabled.
    _ffi.inputModel.onWindowBlur();
  }

  @override
  void onWindowFocus() {
    super.onWindowFocus();
    if (_disposed || _transferring) return;
    _isWindowBlur = false;
    stateGlobal.isFocused.value = true;
    if (!_canActivate) return;
    _awaitingWindowActivation = false;
    stateGlobal.connectionActivationPending = false;
    if (_restoreCaptureOnFocus && !_hasEditableTextFocus) {
      _enterRemoteInput(keyboardOnly: isMacOS);
    }
    scheduleKeyboardFocus(preserveEditableTextFocus: true);

    // Restore relative mouse mode constraints when window regains focus.
    if (_ffi.inputModel.relativeMouseMode.value) {
      _rawKeyFocusNode.requestFocus();
      _ffi.inputModel.onWindowFocus();
    }
  }

  @override
  void onWindowRestore() {
    super.onWindowRestore();
    // On windows, we use `onWindowRestore` way to handle window restore from
    // a minimized state.
    if (isWindows) {
      _isWindowBlur = false;
    }
    _windowMinimized = false;
    _reportVideoVisibility();
    WakelockManager.enable(_uniqueKey);
    _restoreAfterMinimize();
    // Update pointer lock center when window is restored
    _updatePointerLockCenterIfNeeded();
  }

  void _restoreAfterMinimize() {
    if (!_canActivate) return;
    scheduleKeyboardFocus(preserveEditableTextFocus: true);
    if ((isWindows || isMacOS) && _restoreCaptureOnFocus) {
      _enterRemoteInput(keyboardOnly: true);
    }
  }

  // When the window is unminimized, onWindowMaximize or onWindowRestore can be called when the old state was maximized or not.
  @override
  void onWindowMaximize() {
    super.onWindowMaximize();
    final wasMinimized = _windowMinimized;
    _windowMinimized = false;
    if (wasMinimized) _restoreAfterMinimize();
    _reportVideoVisibility();
    WakelockManager.enable(_uniqueKey);
    // Update pointer lock center when window is maximized
    _updatePointerLockCenterIfNeeded();
  }

  @override
  void onWindowResize() {
    super.onWindowResize();
    // Update pointer lock center when window is resized
    _updatePointerLockCenterIfNeeded();
  }

  @override
  void onWindowMove() {
    super.onWindowMove();
    // Update pointer lock center when window is moved
    _updatePointerLockCenterIfNeeded();
  }

  /// Update pointer lock center with debouncing to avoid excessive updates
  /// during rapid window move/resize events.
  void _updatePointerLockCenterIfNeeded() {
    if (!_ffi.inputModel.relativeMouseMode.value) return;

    // Cancel any pending update and schedule a new one (debounce pattern)
    _pointerLockCenterDebounceTimer?.cancel();
    _pointerLockCenterDebounceTimer = Timer(
      const Duration(milliseconds: kDefaultPointerLockCenterThrottleMs),
      () {
        if (!mounted) return;
        if (_ffi.inputModel.relativeMouseMode.value) {
          _ffi.inputModel.updatePointerLockCenter();
        }
      },
    );
  }

  @override
  void onWindowMinimize() {
    super.onWindowMinimize();
    _windowMinimized = true;
    if (isWindows || isMacOS) _releaseKeyboardCapture();
    _reportVideoVisibility();
    WakelockManager.disable(_uniqueKey);
    // Release cursor constraints when minimized
    if (_ffi.inputModel.relativeMouseMode.value) {
      _ffi.inputModel.onWindowBlur();
    }
  }

  @override
  void onWindowEnterFullScreen() {
    super.onWindowEnterFullScreen();
    if (isMacOS) {
      final host = widget.windowHost;
      if (host == null) {
        stateGlobal.setFullscreen(true);
      } else {
        host.syncFullscreenState(true);
      }
    }
  }

  @override
  void onWindowLeaveFullScreen() {
    super.onWindowLeaveFullScreen();
    if (isMacOS) {
      final host = widget.windowHost;
      if (host == null) {
        stateGlobal.setFullscreen(false);
      } else {
        host.syncFullscreenState(false);
      }
    }
  }

  @override
  Future<void> dispose() async {
    _disposed = true;
    _releaseKeyboardCapture();
    unawaited(_macKeyboardFocus?.cancel());
    _macKeyboardFocus = null;
    _handoffStartTimer?.cancel();
    _videoVisibilityReady = false;
    _tabStateSubscription?.cancel();
    _tabStateSubscription = null;
    _ffi.recordingModel.removeListener(_onRecordingChanged);
    await _unregisterVideoVisibility();
    _ffi.ffiModel.reconnectController.stop();
    await _qualityMonitorWindowController?.dispose();
    _qualityMonitorWindowController = null;
    _keyboardFocusGeneration += 1;
    final closeSession =
        closeSessionOnDispose.remove(_sessionRegistrationKey) ?? true;

    WidgetsBinding.instance.removeObserver(this);
    // https://github.com/flutter/flutter/issues/64935
    super.dispose();
    debugPrint("REMOTE PAGE dispose session $sessionId ${widget.id}");

    // Defensive cleanup: ensure host system-key propagation is reset even if
    // MouseRegion.onExit never fired (e.g., tab closed while cursor inside).
    if (!isWeb) bind.hostStopSystemKeyPropagate(stopped: true);

    _pointerLockCenterDebounceTimer?.cancel();
    _pointerLockCenterDebounceTimer = null;
    // Clear callback reference to prevent memory leaks and stale references
    _ffi.inputModel.onRelativeMouseModeDisabled = null;
    // Relative mouse mode cleanup is centralized in FFI.close(closeSession: ...).
    await _ffi.textureModel.onRemotePageDispose(true);
    if (closeSession) {
      // ensure we leave this session, this is a double check
      _ffi.inputModel.enterOrLeave(false);
    }
    DesktopMultiWindow.removeListener(this);
    if (widget.windowHost?.isMainWindow == true) {
      windowManager.removeListener(this);
    }
    _ffi.dialogManager.hideMobileActionsOverlay();
    _ffi.imageModel.disposeImage();
    _ffi.cursorModel.disposeImages();
    _rawKeyFocusNode.dispose();
    await _ffi.close(closeSession: closeSession);
    _timer?.cancel();
    _ffi.dialogManager.dismissAll();
    if (closeSession) {
      await SystemChrome.setEnabledSystemUIMode(SystemUiMode.manual,
          overlays: SystemUiOverlay.values);
    }
    WakelockManager.disable(_uniqueKey);
    await Get.delete<FFI>(tag: _sessionRegistrationKey);
    removeSharedStates(widget.id);
  }

  Widget emptyOverlay() => BlockableOverlay(
        /// the Overlay key will be set with _blockableOverlayState in BlockableOverlay
        /// see override build() in [BlockableOverlay]
        state: _blockableOverlayState,
        underlying: Container(
          color: Colors.transparent,
        ),
      );

  Widget buildBody(BuildContext context) {
    remoteToolbar(BuildContext context) => RemoteToolbar(
          id: widget.id,
          ffi: _ffi,
          state: widget.toolbarState,
          onEnterOrLeaveImageSetter: (id, func) {
            _instanceIdOnEnterOrLeaveImage4Toolbar = id;
            _onEnterOrLeaveImage4Toolbar = func;
          },
          onEnterOrLeaveImageCleaner: (id) {
            // If _instanceIdOnEnterOrLeaveImage4Toolbar != id
            // it means `_onEnterOrLeaveImage4Toolbar` is not set or it has been changed to another toolbar.
            if (_instanceIdOnEnterOrLeaveImage4Toolbar == id) {
              _instanceIdOnEnterOrLeaveImage4Toolbar = null;
              _onEnterOrLeaveImage4Toolbar = null;
            }
          },
          onImagePointerStateSetter: (id, func) {
            _instanceIdOnImagePointerState4Toolbar = id;
            _onImagePointerState4Toolbar = func;
          },
          onImagePointerStateCleaner: (id) {
            if (_instanceIdOnImagePointerState4Toolbar == id) {
              _instanceIdOnImagePointerState4Toolbar = null;
              _onImagePointerState4Toolbar = null;
            }
          },
          onWindowPointerStateSetter: (id, func) {
            _instanceIdOnWindowPointerState4Toolbar = id;
            _onWindowPointerState4Toolbar = func;
          },
          onWindowPointerStateCleaner: (id) {
            if (_instanceIdOnWindowPointerState4Toolbar == id) {
              _instanceIdOnWindowPointerState4Toolbar = null;
              _onWindowPointerState4Toolbar = null;
            }
          },
          onMenuFocusChanged: _handleToolbarMenuFocusChanged,
          onCloseConnection: () => closeConnection(id: _tabControllerKey),
          windowHost: widget.windowHost,
          setRemoteState: setState,
        );

    bodyWidget() {
      return MouseRegion(
        onEnter: (evt) {
          _onWindowPointerState4Toolbar?.call(evt.localPosition);
        },
        onHover: (evt) {
          _onWindowPointerState4Toolbar?.call(evt.localPosition);
        },
        onExit: (_) {
          _onWindowPointerState4Toolbar?.call(null);
        },
        child: Stack(
          children: [
            Container(
                color: kColorCanvas,
                child: RawKeyFocusScope(
                    focusNode: _rawKeyFocusNode,
                    onFocusChange: (bool imageFocused) {
                      if (_disposed || _transferring) return;
                      debugPrint(
                          "onFocusChange(window active:${!_isWindowBlur}) $imageFocused");
                      // See [onWindowBlur].
                      if (isWindows) {
                        if (_isWindowBlur) {
                          imageFocused = false;
                          Future.delayed(Duration.zero, () {
                            if (!_disposed && _isWindowBlur) {
                              _rawKeyFocusNode.unfocus();
                            }
                          });
                        }
                        if (imageFocused) {
                          _enterRemoteInput();
                        } else {
                          _keyboardActivation.cancel();
                          _ffi.inputModel.enterOrLeave(false);
                        }
                      }
                    },
                    inputModel: _ffi.inputModel,
                    child: getBodyForDesktop(context))),
            Stack(
              children: [
                _ffi.ffiModel.pi.isSet.isTrue &&
                        _ffi.ffiModel.waitForFirstImage.isTrue
                    ? emptyOverlay()
                    : () {
                        if (!_ffi.ffiModel.isPeerAndroid) {
                          return Offstage();
                        } else {
                          return Obx(() => Offstage(
                                offstage: _ffi.dialogManager
                                    .mobileActionsOverlayVisible.isFalse,
                                child: Overlay(initialEntries: [
                                  makeMobileActionsOverlayEntry(
                                    () => _ffi.dialogManager
                                        .setMobileActionsOverlayVisible(false),
                                    ffi: _ffi,
                                  )
                                ]),
                              ));
                        }
                      }(),
                // Use Overlay to enable rebuild every time on menu button click.
                // Hide toolbar when relative mouse mode is active to prevent
                // cursor from escaping to toolbar area.
                Obx(() => _ffi.inputModel.relativeMouseMode.value
                    ? const Offstage()
                    : _ffi.ffiModel.pi.isSet.isTrue
                        ? Overlay(initialEntries: [
                            OverlayEntry(builder: remoteToolbar)
                          ])
                        : remoteToolbar(context)),
                _ffi.ffiModel.pi.isSet.isFalse ? emptyOverlay() : Offstage(),
              ],
            ),
          ],
        ),
      );
    }

    return Scaffold(
      backgroundColor: Theme.of(context).colorScheme.background,
      body: Obx(() {
        final imageReady = _ffi.ffiModel.pi.isSet.isTrue &&
            _ffi.ffiModel.waitForFirstImage.isFalse;
        if (imageReady) {
          // If the privacy mode(disable physical displays) is switched,
          // we should not dismiss the dialog immediately.
          if (DateTime.now().difference(togglePrivacyModeTime) >
              const Duration(milliseconds: 3000)) {
            // `dismissAll()` is to ensure that the state is clean.
            // It's ok to call dismissAll() here.
            _ffi.dialogManager.dismissAll();
            // Recreate the block state to refresh the state.
            _blockableOverlayState = BlockableOverlayState();
            _blockableOverlayState.applyFfi(_ffi);
          }
          // Block the whole `bodyWidget()` when dialog shows.
          return BlockableOverlay(
            underlying: bodyWidget(),
            state: _blockableOverlayState,
          );
        } else {
          // `_blockableOverlayState` is not recreated here.
          // The toolbar's block state won't work properly when reconnecting, but that's okay.
          return bodyWidget();
        }
      }),
    );
  }

  @override
  Widget build(BuildContext context) {
    super.build(context);
    return WillPopScope(
        onWillPop: () async {
          clientClose(sessionId, _ffi);
          return false;
        },
        child: MultiProvider(providers: [
          ChangeNotifierProvider.value(value: _ffi.ffiModel),
          ChangeNotifierProvider.value(value: _ffi.imageModel),
          ChangeNotifierProvider.value(value: _ffi.cursorModel),
          ChangeNotifierProvider.value(value: _ffi.canvasModel),
          ChangeNotifierProvider.value(value: _ffi.recordingModel),
        ], child: buildBody(context)));
  }

  void enterView(PointerEnterEvent evt) {
    _ffi.canvasModel.rearmEdgeScroll();

    _cursorOverImage.value = true;
    _firstEnterImage.value = true;
    if (_onImagePointerState4Toolbar != null) {
      try {
        _onImagePointerState4Toolbar!(ToolbarImagePointerState(
          insideImage: true,
          localPosition: evt.localPosition,
        ));
      } catch (e) {
        //
      }
    }
    if (_onEnterOrLeaveImage4Toolbar != null) {
      try {
        _onEnterOrLeaveImage4Toolbar!(true);
      } catch (e) {
        //
      }
    }

    // See [onWindowBlur].
    if (!isWindows) {
      _requestKeyboardFocusNow(preserveEditableTextFocus: false);
      _enterRemoteInput();
    }
  }

  void leaveView(PointerExitEvent evt) {
    _ffi.canvasModel.disableEdgeScroll();

    if (_ffi.ffiModel.keyboard && !_isInsideQualityMonitor(evt.position)) {
      _ffi.inputModel.tryMoveEdgeOnExit(evt.position);
    }

    _cursorOverImage.value = false;
    _firstEnterImage.value = false;
    if (_onImagePointerState4Toolbar != null) {
      try {
        _onImagePointerState4Toolbar!(
            const ToolbarImagePointerState(insideImage: false));
      } catch (e) {
        //
      }
    }
    if (_onEnterOrLeaveImage4Toolbar != null) {
      try {
        _onEnterOrLeaveImage4Toolbar!(false);
      } catch (e) {
        //
      }
    }

    // See [onWindowBlur].
    if (!isWindows && !_transferring && !_disposed) {
      _keyboardActivation.cancel();
      _ffi.inputModel.enterOrLeave(false);
    }
  }

  void hoverView(PointerHoverEvent evt) {
    if (_onImagePointerState4Toolbar != null) {
      try {
        _onImagePointerState4Toolbar!(ToolbarImagePointerState(
          insideImage: true,
          localPosition: evt.localPosition,
        ));
      } catch (e) {
        //
      }
    }
  }

  bool _isInsideQualityMonitor(Offset globalPosition) {
    final bounds = _qualityMonitorBounds;
    return bounds != null && bounds.inflate(1).contains(globalPosition);
  }

  Widget _buildRawTouchAndPointerRegion(
    Widget child,
    PointerEnterEventListener? onEnter,
    PointerExitEventListener? onExit,
    PointerHoverEventListener? onHover,
  ) {
    return RawTouchGestureDetectorRegion(
      child: _buildRawPointerMouseRegion(child, onEnter, onExit, onHover),
      ffi: _ffi,
    );
  }

  Widget _buildRawPointerMouseRegion(
    Widget child,
    PointerEnterEventListener? onEnter,
    PointerExitEventListener? onExit,
    PointerHoverEventListener? onHover,
  ) {
    return RawPointerMouseRegion(
      onEnter: onEnter,
      onExit: onExit,
      onHover: onHover,
      onPointerDown: (event) {
        if (!_canActivate) return;
        // A click can be the first focus signal after Alt+Tab or a Space
        // switch. A cached hover flag says nothing about the native grab.
        _isWindowBlur = false;
        final activationWasPending =
            _awaitingWindowActivation || stateGlobal.connectionActivationPending;
        _awaitingWindowActivation = false;
        stateGlobal.connectionActivationPending = false;
        _requestKeyboardFocusNow(preserveEditableTextFocus: false);
        if (activationWasPending ||
            shouldRearmDesktopRemoteInputOnPointerDown(
              isWindowsPlatform: isWindows,
              isMacOSPlatform: isMacOS,
              cursorOverImage: _cursorOverImage.value,
            )) {
          final alreadyInside = _cursorOverImage.value;
          _cursorOverImage.value = true;
          _enterRemoteInput(keyboardOnly: alreadyInside && !activationWasPending);
        }
      },
      inputModel: _ffi.inputModel,
      child: child,
    );
  }

  Widget getBodyForDesktop(BuildContext context) {
    var paints = <Widget>[
      MouseRegion(
        onEnter: (evt) {
          if (!isWeb) bind.hostStopSystemKeyPropagate(stopped: false);
        },
        onExit: (evt) {
          if (!isWeb) bind.hostStopSystemKeyPropagate(stopped: true);
        },
        child: _ViewStyleUpdater(
          canvasModel: _ffi.canvasModel,
          inputModel: _ffi.inputModel,
          child: Builder(builder: (context) {
            final peerDisplay = CurrentDisplayState.find(widget.id);
            return Obx(
              () => _ffi.ffiModel.pi.isSet.isFalse
                  ? Container(color: Colors.transparent)
                  : Obx(() {
                      _ffi.textureModel.updateCurrentDisplay(peerDisplay.value);
                      return ImagePaint(
                        id: widget.id,
                        zoomCursor: _zoomCursor,
                        cursorOverImage: _cursorOverImage,
                        keyboardEnabled: _keyboardEnabled,
                        remoteCursorMoved: _remoteCursorMoved,
                        listenerBuilder: (child) =>
                            _buildRawTouchAndPointerRegion(
                                child, enterView, leaveView, hoverView),
                        ffi: _ffi,
                      );
                    }),
            );
          }),
        ),
      )
    ];

    if (!_ffi.canvasModel.cursorEmbedded) {
      paints
          .add(Obx(() => _showRemoteCursor.isFalse || _remoteCursorMoved.isFalse
              ? Offstage()
              : CursorPaint(
                  id: widget.id,
                  zoomCursor: _zoomCursor,
                )));
    }
    paints.add(PositionedQualityMonitor(
      qualityMonitorModel: _ffi.qualityMonitorModel,
      onBoundsChanged: (bounds) => _qualityMonitorBounds = bounds,
    ));
    paints.add(DisplayRenderStatus(
      model: _ffi.displayRenderStates,
      translate: translate,
      label: (display) =>
          '${translate("Display")} ${_ffi.ffiModel.pi.monitorLabel(display)}',
      visible: (display) =>
          display < _ffi.ffiModel.pi.displays.length &&
          (_ffi.ffiModel.pi.currentDisplay == kAllDisplayValue ||
              _ffi.ffiModel.pi.currentDisplay == display),
    ));
    return Stack(
      children: paints,
    );
  }

  @override
  bool get wantKeepAlive => true;
}

/// A widget that tracks the view size and updates CanvasModel.updateViewStyle()
/// and InputModel.updateImageWidgetSize() only when size actually changes.
/// This avoids scheduling post-frame callbacks on every LayoutBuilder rebuild.
class _ViewStyleUpdater extends StatefulWidget {
  final CanvasModel canvasModel;
  final InputModel inputModel;
  final Widget child;

  const _ViewStyleUpdater({
    Key? key,
    required this.canvasModel,
    required this.inputModel,
    required this.child,
  }) : super(key: key);

  @override
  State<_ViewStyleUpdater> createState() => _ViewStyleUpdaterState();
}

class _ViewStyleUpdaterState extends State<_ViewStyleUpdater> {
  Size? _lastSize;
  bool _callbackScheduled = false;

  @override
  Widget build(BuildContext context) {
    return LayoutBuilder(
      builder: (context, constraints) {
        final maxWidth = constraints.maxWidth;
        final maxHeight = constraints.maxHeight;
        // Guard against infinite constraints (e.g., unconstrained ancestor).
        if (!maxWidth.isFinite || !maxHeight.isFinite) {
          return widget.child;
        }
        final newSize = Size(maxWidth, maxHeight);
        if (_lastSize != newSize) {
          _lastSize = newSize;
          // Schedule the update for after the current frame to avoid setState during build.
          // Use _callbackScheduled flag to prevent accumulating multiple callbacks
          // when size changes rapidly before any callback executes.
          if (!_callbackScheduled) {
            _callbackScheduled = true;
            SchedulerBinding.instance.addPostFrameCallback((_) {
              _callbackScheduled = false;
              final currentSize = _lastSize;
              if (mounted && currentSize != null) {
                widget.canvasModel.updateViewStyle();
                widget.inputModel.updateImageWidgetSize(currentSize);
              }
            });
          }
        }
        return widget.child;
      },
    );
  }
}

class ImagePaint extends StatefulWidget {
  final FFI ffi;
  final String id;
  final RxBool zoomCursor;
  final RxBool cursorOverImage;
  final RxBool keyboardEnabled;
  final RxBool remoteCursorMoved;
  final Widget Function(Widget)? listenerBuilder;

  ImagePaint(
      {Key? key,
      required this.ffi,
      required this.id,
      required this.zoomCursor,
      required this.cursorOverImage,
      required this.keyboardEnabled,
      required this.remoteCursorMoved,
      this.listenerBuilder})
      : super(key: key);

  @override
  State<StatefulWidget> createState() => _ImagePaintState();
}

class _ImagePaintState extends State<ImagePaint> {
  bool _lastRemoteCursorMoved = false;

  String get id => widget.id;
  RxBool get zoomCursor => widget.zoomCursor;
  RxBool get cursorOverImage => widget.cursorOverImage;
  RxBool get keyboardEnabled => widget.keyboardEnabled;
  RxBool get remoteCursorMoved => widget.remoteCursorMoved;
  Widget Function(Widget)? get listenerBuilder => widget.listenerBuilder;

  @override
  Widget build(BuildContext context) {
    final m = Provider.of<ImageModel>(context);
    var c = Provider.of<CanvasModel>(context);
    final s = c.scale;

    bool isViewAdaptive() => c.viewStyle.style == kRemoteViewStyleAdaptive;
    bool isViewOriginal() => c.viewStyle.style == kRemoteViewStyleOriginal;

    // Only the cursor of the mouse region depends on the cursor model: a change
    // of it rebuilds this region, not the whole picture.
    mouseRegion({child}) => Consumer<CursorModel>(
        builder: (cursorContext, _, regionChild) => Obx(() {
          double getCursorScale() {
            var c = Provider.of<CanvasModel>(context);
            var cursorScale = 1.0;
            if (isWindows) {
              // debug win10
              if (zoomCursor.value && isViewAdaptive()) {
                cursorScale = s * c.devicePixelRatio;
              }
            } else {
              if (zoomCursor.value || isViewOriginal()) {
                cursorScale = s;
              }
            }
            return cursorScale;
          }

          return MouseRegion(
              cursor: cursorOverImage.isTrue
                  ? c.cursorEmbedded
                      ? SystemMouseCursors.none
                      // Hide cursor when relative mouse mode is active
                      : widget.ffi.inputModel.relativeMouseMode.value
                          ? SystemMouseCursors.none
                          : keyboardEnabled.isTrue
                              ? (() {
                                  if (remoteCursorMoved.isTrue) {
                                    _lastRemoteCursorMoved = true;
                                    return SystemMouseCursors.none;
                                  } else {
                                    if (_lastRemoteCursorMoved) {
                                      _lastRemoteCursorMoved = false;
                                      _firstEnterImage.value = true;
                                    }
                                    return _buildCustomCursor(
                                        cursorContext, getCursorScale());
                                  }
                                }())
                              : _buildDisabledCursor(
                                  cursorContext, getCursorScale())
                  : MouseCursor.defer,
              onHover: (evt) {},
              child: regionChild);
        }),
        child: child);
    if (c.imageOverflow.isTrue && c.scrollStyle != ScrollStyle.scrollauto) {
      final paintWidth = c.getDisplayWidth() * s;
      final paintHeight = c.getDisplayHeight() * s;
      final paintSize = Size(paintWidth, paintHeight);
      final paintWidget =
          m.useTextureRender || widget.ffi.ffiModel.pi.forceTextureRender
              ? _BuildPaintTextureRender(
                  c, s, Offset.zero, paintSize, isViewOriginal())
              : _buildScrollbarNonTextureRender(m, paintSize, s);
      return NotificationListener<ScrollNotification>(
          onNotification: (notification) {
            c.updateScrollPercent();
            return false;
          },
          child: mouseRegion(
            child: Obx(() => _buildCrossScrollbarFromLayout(
                  context,
                  _buildListener(paintWidget),
                  c.size,
                  paintSize,
                  c.scrollHorizontal,
                  c.scrollVertical,
                  showScrollbars: c.scrollStyle != ScrollStyle.scrolledgeaccel,
                )),
          ));
    } else {
      if (c.size.width > 0 && c.size.height > 0) {
        final paintWidget =
            m.useTextureRender || widget.ffi.ffiModel.pi.forceTextureRender
                ? _BuildPaintTextureRender(
                    c,
                    s,
                    Offset(
                      isLinux ? c.x.toInt().toDouble() : c.x,
                      isLinux ? c.y.toInt().toDouble() : c.y,
                    ),
                    c.size,
                    isViewOriginal())
                : _buildScrollAutoNonTextureRender(m, c, s);
        return mouseRegion(child: _buildListener(paintWidget));
      } else {
        return Container();
      }
    }
  }

  Widget _buildScrollbarNonTextureRender(
      ImageModel m, Size imageSize, double s) {
    return CustomPaint(
      size: imageSize,
      painter: ImagePainter(image: m.image, x: 0, y: 0, scale: s),
    );
  }

  Widget _buildScrollAutoNonTextureRender(
      ImageModel m, CanvasModel c, double s) {
    double sizeScale = s;
    if (widget.ffi.ffiModel.isPeerLinux) {
      final displays = widget.ffi.ffiModel.pi.getCurDisplays();
      if (displays.isNotEmpty) {
        sizeScale = s / displays[0].scale;
      }
    }
    return CustomPaint(
      size: Size(c.size.width, c.size.height),
      painter: ImagePainter(
          image: m.image,
          x: c.x / sizeScale,
          y: c.y / sizeScale,
          scale: sizeScale),
    );
  }

  Widget _BuildPaintTextureRender(
      CanvasModel c, double s, Offset offset, Size size, bool isViewOriginal) {
    final ffiModel = c.parent.target!.ffiModel;
    final displays = ffiModel.pi.getCurDisplays();
    final children = <Widget>[];
    final rect = ffiModel.rect;
    if (rect == null) {
      return Container();
    }
    final isPeerLinux = ffiModel.isPeerLinux;
    final curDisplay = ffiModel.pi.currentDisplay;
    for (var i = 0; i < displays.length; i++) {
      final textureId = widget.ffi.textureModel
          .getTextureId(curDisplay == kAllDisplayValue ? i : curDisplay);
      if (true) {
        // both "textureId.value != -1" and "true" seems ok
        final sizeScale = isPeerLinux ? s / displays[i].scale : s;
        children.add(Positioned(
          left: (displays[i].x - rect.left) * s + offset.dx,
          top: (displays[i].y - rect.top) * s + offset.dy,
          width: displays[i].width * sizeScale,
          height: displays[i].height * sizeScale,
          child: Obx(() => Texture(
                textureId: textureId.value,
                filterQuality:
                    isViewOriginal ? FilterQuality.none : FilterQuality.low,
              )),
        ));
      }
    }
    return SizedBox(
      width: size.width,
      height: size.height,
      child: Stack(children: children),
    );
  }

  MouseCursor _buildCustomCursor(BuildContext context, double scale) {
    final cursor = Provider.of<CursorModel>(context);
    return buildCursorOfCache(cursor, scale, cursor.cache);
  }

  MouseCursor _buildDisabledCursor(BuildContext context, double scale) {
    final cursor = Provider.of<CursorModel>(context);
    final cache = preForbiddenCursor.cache;
    return buildCursorOfCache(cursor, scale, cache);
  }

  Widget _buildCrossScrollbarFromLayout(
    BuildContext context,
    Widget child,
    Size layoutSize,
    Size size,
    ScrollController horizontal,
    ScrollController vertical, {
    required bool showScrollbars,
  }) {
    var widget = child;
    if (layoutSize.width < size.width) {
      widget = ScrollConfiguration(
        behavior: ScrollConfiguration.of(context).copyWith(scrollbars: false),
        child: SingleChildScrollView(
          controller: horizontal,
          scrollDirection: Axis.horizontal,
          physics: cursorOverImage.isTrue
              ? const NeverScrollableScrollPhysics()
              : null,
          child: widget,
        ),
      );
    } else {
      widget = Row(
        children: [
          Container(
            width: ((layoutSize.width - size.width) ~/ 2).toDouble(),
          ),
          widget,
        ],
      );
    }
    if (layoutSize.height < size.height) {
      widget = ScrollConfiguration(
        behavior: ScrollConfiguration.of(context).copyWith(scrollbars: false),
        child: SingleChildScrollView(
          controller: vertical,
          physics: cursorOverImage.isTrue
              ? const NeverScrollableScrollPhysics()
              : null,
          child: widget,
        ),
      );
    } else {
      widget = Column(
        children: [
          Container(
            height: ((layoutSize.height - size.height) ~/ 2).toDouble(),
          ),
          widget,
        ],
      );
    }
    if (showScrollbars && layoutSize.width < size.width) {
      widget = RawScrollbar(
        thickness: kScrollbarThickness,
        thumbColor: Colors.grey,
        controller: horizontal,
        thumbVisibility: false,
        trackVisibility: false,
        notificationPredicate: layoutSize.height < size.height
            ? (notification) => notification.depth == 1
            : defaultScrollNotificationPredicate,
        child: widget,
      );
    }
    if (showScrollbars && layoutSize.height < size.height) {
      widget = RawScrollbar(
        thickness: kScrollbarThickness,
        thumbColor: Colors.grey,
        controller: vertical,
        thumbVisibility: false,
        trackVisibility: false,
        child: widget,
      );
    }

    return Container(
      child: widget,
      width: layoutSize.width,
      height: layoutSize.height,
    );
  }

  Widget _buildListener(Widget child) {
    if (listenerBuilder != null) {
      return listenerBuilder!(child);
    } else {
      return child;
    }
  }
}

class CursorPaint extends StatelessWidget {
  final String id;
  final RxBool zoomCursor;

  const CursorPaint({
    Key? key,
    required this.id,
    required this.zoomCursor,
  }) : super(key: key);

  @override
  Widget build(BuildContext context) {
    final m = Provider.of<CursorModel>(context);
    final c = Provider.of<CanvasModel>(context);
    if (m.image == null) {
      return const SizedBox.shrink();
    }
    double hotx = m.hotx;
    double hoty = m.hoty;

    double cx = c.x;
    double cy = c.y;
    if (c.viewStyle.style == kRemoteViewStyleOriginal &&
        c.scrollStyle == ScrollStyle.scrollbar) {
      final rect = c.parent.target!.ffiModel.rect;
      if (rect == null) {
        // unreachable!
        debugPrint('unreachable! The displays rect is null.');
        return Container();
      }
      if (cx < 0) {
        final imageWidth = rect.width * c.scale;
        cx = -imageWidth * c.scrollX;
      }
      if (cy < 0) {
        final imageHeight = rect.height * c.scale;
        cy = -imageHeight * c.scrollY;
      }
    }

    double x = (m.x - hotx) * c.scale + cx;
    double y = (m.y - hoty) * c.scale + cy;
    double scale = 1.0;
    final isViewOriginal = c.viewStyle.style == kRemoteViewStyleOriginal;
    if (zoomCursor.value || isViewOriginal) {
      x = m.x - hotx + cx / c.scale;
      y = m.y - hoty + cy / c.scale;
      scale = c.scale;
    }

    return CustomPaint(
      painter: ImagePainter(
        image: m.image,
        x: x,
        y: y,
        scale: scale,
      ),
    );
  }
}
