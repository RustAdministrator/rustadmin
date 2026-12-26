import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/block_rect.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart';
import 'package:flutter_hbb/common/widgets/clipboard_diagnostics_panel.dart';
import 'package:flutter_hbb/common/widgets/shared_viewers.dart';
import 'package:flutter_hbb/common/foreground_clipboard_sync.dart';
import 'package:flutter_hbb/common/widgets/edge_thickness_control.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/mobile/widgets/floating_mouse.dart';
import 'package:flutter_hbb/mobile/widgets/floating_mouse_widgets.dart';
import 'package:flutter_hbb/mobile/widgets/gesture_help.dart';
import 'package:flutter_hbb/mobile/widgets/remote_session_controls.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_hbb/mobile/widgets/remote_text_input.dart';
import 'package:flutter_hbb/models/chat_model.dart';
import 'package:flutter_keyboard_visibility/flutter_keyboard_visibility.dart';
import 'package:flutter_svg/svg.dart';
import 'package:get/get.dart';
import 'package:provider/provider.dart';

import '../../common.dart';
import '../../common/remote_display_settings.dart';
import '../../common/session_peer_settings.dart';
import '../../common/widgets/overlay.dart';
import '../../common/widgets/dialog.dart';
import '../../common/widgets/remote_input.dart';
import '../../common/widgets/display_render_status.dart';
import '../../models/input_model.dart';
import '../../models/keyboard_intent.dart';
import '../../models/android_render_target_controller.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import '../../utils/image.dart';
import '../android_vpn_controller.dart';
import '../mobile_remote_settings_repository.dart';
import '../mobile_session_reconnect_controller.dart';
import '../mobile_modifier_state.dart';
import '../mobile_viewport.dart';
import '../android_remote_keyboard.dart';
import '../remote_text_field_keyboard.dart';
import '../widgets/custom_image_quality_widget.dart';
import '../widgets/dialog.dart';

final initText = '1' * 1024;

List<MobileRemoteToolbarMonitor> mobileRemoteToolbarMonitors({
  required PeerInfo peer,
  required bool showMonitors,
  required int currentDisplay,
  required ValueChanged<int> onSelected,
}) {
  if (!showMonitors || peer.displays.length <= 1) return const [];
  void select(int display) {
    if (currentDisplay != display) onSelected(display);
  }
  final labels = peer.monitorLabels;
  return [
    for (final index in peer.monitorOrder)
      MobileRemoteToolbarMonitor(
        value: index,
        label: labels[index],
        tooltip: '#${labels[index]} ${translate('Monitor')}',
        selected: currentDisplay == index,
        onPressed: () => select(index),
      ),
    if (peer.supportsCombinedMobileDisplays)
      MobileRemoteToolbarMonitor(
        value: kAllDisplayValue,
        label: translate('All'),
        tooltip: translate('all monitors'),
        selected: currentDisplay == kAllDisplayValue,
        allDisplays: true,
        onPressed: () => select(kAllDisplayValue),
      ),
  ];
}

bool _showMonitorsInMobileToolbarFromUserDefaults() =>
    remoteDisplaySettings.read(
      RemoteDisplaySettingsRegistry.showMonitorsToolbar,
    );

// Workaround for Android (default input method, Microsoft SwiftKey keyboard) when using physical keyboard.
// When connecting a physical keyboard, `KeyEvent.physicalKey.usbHidUsage` are wrong is using Microsoft SwiftKey keyboard.
// https://github.com/flutter/flutter/issues/159384
// https://github.com/flutter/flutter/issues/159383
void _disableAndroidSoftKeyboard({bool? isKeyboardVisible}) {
  if (isAndroid) {
    if (isKeyboardVisible != true) {
      // `enable_soft_keyboard` will be set to `true` when clicking the keyboard icon, in `openKeyboard()`.
      gFFI.invokeMethod("enable_soft_keyboard", false);
    }
  }
}

class RemotePage extends StatefulWidget {
  RemotePage({
    Key? key,
    required this.id,
    this.password,
    this.isSharedPassword,
    this.forceRelay,
  }) : super(key: key);

  final String id;
  final String? password;
  final bool? isSharedPassword;
  final bool? forceRelay;

  @override
  State<RemotePage> createState() => _RemotePageState(id);
}

class _RemotePageState extends State<RemotePage>
    with WidgetsBindingObserver, TickerProviderStateMixin {
  Timer? _timer;
  bool _showGestureHelp = false;
  String _value = '';
  Orientation? _currentOrientation;
  final _uniqueKey = UniqueKey();
  Timer? _iosKeyboardWorkaroundTimer;
  StreamSubscription<AndroidOutgoingSessionClosedEvent>?
  _outgoingSessionClosedSubscription;
  int? _outgoingSessionGeneration;
  StreamSubscription<bool>? _showMonitorsSubscription;
  StreamSubscription<bool>? _hideToolbarWithKeyboardSubscription;
  late final MobileSessionReconnectController _reconnectController;
  bool _updatingSoftKeyboardText = false;
  var _lastSoftKeyboardValue = TextEditingValue(
    text: initText,
    selection: TextSelection.collapsed(offset: initText.length),
  );

  final _blockableOverlayState = BlockableOverlayState();

  final keyboardVisibilityController = KeyboardVisibilityController();
  late final StreamSubscription<bool> keyboardSubscription;
  final FocusNode _mobileFocusNode = FocusNode();
  final FocusNode _physicalFocusNode = FocusNode();
  final GlobalKey _mobileRemoteInputRegionKey = GlobalKey();

  /// The quality monitor floats over the touch region; touches that start on it
  /// are not meant for the remote machine. Its rectangle, in the region's
  /// coordinates, is registered as blocked while it is shown.
  Rect? _qualityMonitorBlockedRect;

  void _onQualityMonitorBounds(Rect? global) {
    final previous = _qualityMonitorBlockedRect;
    if (previous != null) {
      gFFI.cursorModel.removeBlockedRect(previous);
      _qualityMonitorBlockedRect = null;
    }
    final region = _mobileRemoteInputRegionKey.currentContext?.findRenderObject();
    if (global == null || region is! RenderBox || !region.hasSize) {
      return;
    }
    final local = localBlockRect(global, region.localToGlobal(Offset.zero));
    if (local != null) {
      _qualityMonitorBlockedRect = local;
      gFFI.cursorModel.addBlockedRect(local);
    }
  }
  var _showEdit = false; // use soft keyboard
  var _showCustomButtonEditor = false;
  var _toolbarTransparencySettings =
      MobileRemoteToolbarTransparencySettings.defaults;
  var _toolbarPlacementSettings = MobileRemoteToolbarPlacementSettings.defaults;
  // Last placement stored for the session; placement moved while the soft
  // keyboard shrinks the viewport is transient and reverts on keyboard hide.
  var _persistedToolbarPlacementSettings =
      MobileRemoteToolbarPlacementSettings.defaults;
  var _cursorInertiaSettings = MobileCursorInertiaSettings.defaults;
  var _showMonitorsInToolbar = false;
  var _hideToolbarWithKeyboard = true;
  final _keyHelpToolsHeight = ValueNotifier<double>(0);
  late final _keyboardInputModes = inputModel.keyboardInputModes;
  var _quickKeyOrder = List<MobileRemoteQuickKey>.of(
    mobileRemoteDefaultQuickKeyOrder,
  );
  late final _settingsRepository =
      MobileRemoteSettingsRepository.forSession(sessionId);

  InputModel get inputModel => gFFI.inputModel;
  SessionID get sessionId => gFFI.sessionId;

  bool get _usesAndroidNativeKeyboardInput => useAndroidNativeRemoteKeyboard(
    isAndroidClient: isAndroid,
    physicalKeyCapability: gFFI.ffiModel.pi.features.keyboardV2PhysicalKey,
    inputMode: _keyboardInputModes.value.storedMode,
  );

  final _textController = MobileRemoteTextEditingController(
    text: initText,
  );

  _RemotePageState(String id) {
    initSharedStates(id);
    gFFI.chatModel.voiceCallStatus.value = VoiceCallStatus.notStarted;
    gFFI.dialogManager.loadMobileActionsOverlayVisible();
  }

  @override
  void initState() {
    super.initState();
    if (isIOS) {
      ForegroundClipboardSync.instance.setForeground(
        WidgetsBinding.instance.lifecycleState == null ||
        WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed,
      );
      ForegroundClipboardSync.instance.attach(
        this,
        canSend: () => bind.sessionCanSendClipboard(sessionId: gFFI.sessionId),
        send: (text) => bind.sessionSendClipboardText(sessionId: gFFI.sessionId, text: text),
      );
    }
    _keyboardInputModes.addListener(_onKeyboardInputModeChanged);
    gFFI.ffiModel.onRemoteTextInputFocus = _onRemoteTextInputFocus;
    _reconnectController = MobileSessionReconnectController(
      resetSession: ({required closeSession}) =>
          gFFI.resetSessionForReconnect(closeSession: closeSession),
      prepareReconnect: _prepareBackgroundReconnect,
      connect: _connectCurrentSession,
      onReconnectStarted: () {
        if (!mounted) return;
        gFFI.dialogManager.dismissAll();
        gFFI.dialogManager.showLoading(
          translate('Reconnecting...'),
          onCancel: _requestDisconnect,
          mobilePresentation: true,
        );
      },
      onReconnectFailed: (error, stackTrace) {
        debugPrint(
          'Failed to reconnect mobile background session: '
          '$error\n$stackTrace',
        );
        if (!mounted) return;
        gFFI.dialogManager.dismissAll();
        showToast(translate('Failed to reconnect'));
        closeConnection();
      },
      onNotificationDisconnect: closeConnection,
    );
    _textController.addListener(_handleSoftKeyboardEditingValue);
    final defaults = _settingsRepository.readDefaults();
    _toolbarTransparencySettings = defaults.toolbarTransparency;
    _toolbarPlacementSettings = defaults.toolbarPlacement;
    _persistedToolbarPlacementSettings = defaults.toolbarPlacement;
    _cursorInertiaSettings = defaults.cursorInertia;
    _showMonitorsInToolbar = _showMonitorsInMobileToolbarFromUserDefaults();
    _showMonitorsSubscription = remoteDisplaySettings
        .watch(RemoteDisplaySettingsRegistry.showMonitorsToolbar)
        .listen((value) {
      if (mounted) setState(() => _showMonitorsInToolbar = value);
    });
    _hideToolbarWithKeyboard = mobileRemoteDefaults.read(
      MobileRemoteSettingsRegistry.hideToolbarWithKeyboard,
    );
    _hideToolbarWithKeyboardSubscription = mobileRemoteDefaults
        .watchSetting(MobileRemoteSettingsRegistry.hideToolbarWithKeyboard)
        .listen((value) {
      if (mounted) setState(() => _hideToolbarWithKeyboard = value);
    });
    gFFI.canvasModel.initializeEdgeScrollFallback(this);
    gFFI.ffiModel.updateEventListener(sessionId, widget.id);
    if (isAndroid) {
      _outgoingSessionClosedSubscription = AndroidVpnSessionCoordinator
          .instance
          .sessionClosedEvents
          .listen(_handleOutgoingSessionClosed);
    }
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      SystemChrome.setEnabledSystemUIMode(SystemUiMode.manual, overlays: []);
      gFFI.dialogManager.showLoading(
        translate('Connecting...'),
        onCancel: closeConnection,
        mobilePresentation: true,
      );
      unawaited(_startConnection());
    });
    WakelockManager.enable(_uniqueKey);
    _physicalFocusNode.requestFocus();
    gFFI.inputModel.listenToMouse(true);
    keyboardSubscription = keyboardVisibilityController.onChange.listen(
      onSoftKeyboardChanged,
    );
    gFFI.chatModel.changeCurrentKey(
      MessageKey(widget.id, ChatModel.clientModeID),
    );
    _blockableOverlayState.applyFfi(gFFI);
    gFFI.imageModel.addCallbackOnFirstImage((String peerId) {
      gFFI.recordingModel.updateStatus(
        bind.sessionGetIsRecording(sessionId: gFFI.sessionId),
      );
      if (gFFI.recordingModel.start) {
        showToast(translate('Automatically record outgoing sessions'));
      }
      _disableAndroidSoftKeyboard(
        isKeyboardVisible: keyboardVisibilityController.isVisible,
      );
    });
    WidgetsBinding.instance.addObserver(this);
  }

  Future<void> _startConnection() async {
    try {
      await _connectCurrentSession();
    } catch (e, stackTrace) {
      debugPrint('Failed to start mobile session: $e\n$stackTrace');
      if (!mounted) return;
      gFFI.dialogManager.dismissAll();
      showToast(translate('Failed to connect'));
      closeConnection();
    }
  }

  Future<void> _connectCurrentSession() async {
    await gFFI.start(
      widget.id,
      password: widget.password,
      isSharedPassword: widget.isSharedPassword,
      forceRelay: widget.forceRelay,
    );
    if (!mounted || gFFI.closed) return;
    if (isAndroid) {
      _outgoingSessionGeneration =
          AndroidVpnSessionCoordinator.instance.activeSessionGeneration;
    }
    await _refreshMobileInputSettings();
    unawaited(gFFI.qualityMonitorModel.checkShowQualityMonitor(sessionId));
  }

  void _handleOutgoingSessionClosed(AndroidOutgoingSessionClosedEvent event) {
    if (!mounted || event.generation != _outgoingSessionGeneration) return;
    _reconnectController.handleSessionClosed(
      event.reason,
      isForeground:
          WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed,
    );
  }

  Future<void> _prepareBackgroundReconnect() async {
    if (isAndroid && widget.forceRelay != true) {
      final coordinator = AndroidVpnSessionCoordinator.instance;
      if (await coordinator.isEnabled(widget.id)) {
        final prepared = await coordinator.prepare(widget.id);
        if (!prepared.proceed) {
          throw StateError(prepared.message);
        }
      }
    }
  }

  void _requestDisconnect() {
    clientClose(sessionId, gFFI);
  }

  Future<void> _refreshMobileInputSettings() async {
    final epoch = _keyboardInputModes.epoch;
    try {
      await _keyboardInputModes.refresh();
      if (!mounted || !_keyboardInputModes.accepts(epoch)) return;
      final settings = await _settingsRepository.readSession();
      if (mounted &&
          _keyboardInputModes.accepts(epoch) &&
          (settings.toolbarTransparency != _toolbarTransparencySettings ||
              settings.cursorInertia != _cursorInertiaSettings)) {
        setState(() {
          _toolbarTransparencySettings = settings.toolbarTransparency;
          _cursorInertiaSettings = settings.cursorInertia;
        });
      }
    } catch (error) {
      debugPrint('Failed to load mobile input settings: $error');
    }
  }

  void _onKeyboardInputModeChanged() {
    if (!mounted) return;
    setState(() {});
    if (!_keyboardInputModes.canDispatch) {
      unawaited(_setAndroidRemoteKeyboardInput(false));
    } else if (_showEdit) {
      final epoch = _keyboardInputModes.epoch;
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted && _keyboardInputModes.accepts(epoch)) {
          _requestMobileSoftKeyboard();
        }
      });
    }
  }

  Future<void> _changeKeyboardInputMode(String mode, int epoch) async {
    if (!mounted || !_keyboardInputModes.accepts(epoch)) return;
    try {
      await _keyboardInputModes.setMode(mode, persist: true);
    } catch (error) {
      if (!mounted || !_keyboardInputModes.accepts(epoch)) return;
      debugPrint('Failed to change keyboard input mode: ${error.runtimeType}');
      showToast(translate('Failed to change keyboard input mode'));
    }
  }

  @override
  void dispose() {
    if (isIOS) ForegroundClipboardSync.instance.detach(this);
    final monitorRect = _qualityMonitorBlockedRect;
    if (monitorRect != null) {
      gFFI.cursorModel.removeBlockedRect(monitorRect);
      _qualityMonitorBlockedRect = null;
    }
    _keyboardInputModes.removeListener(_onKeyboardInputModeChanged);
    if (gFFI.ffiModel.onRemoteTextInputFocus == _onRemoteTextInputFocus) {
      gFFI.ffiModel.onRemoteTextInputFocus = null;
    }
    _reconnectController.dispose();
    _textController.removeListener(_handleSoftKeyboardEditingValue);
    WidgetsBinding.instance.removeObserver(this);
    final outgoingSubscriptionCancel =
        _outgoingSessionClosedSubscription?.cancel();
    final showMonitorsCancel = _showMonitorsSubscription?.cancel();
    if (showMonitorsCancel != null) unawaited(showMonitorsCancel);
    final hideToolbarWithKeyboardCancel = _hideToolbarWithKeyboardSubscription
        ?.cancel();
    if (hideToolbarWithKeyboardCancel != null) {
      unawaited(hideToolbarWithKeyboardCancel);
    }
    _keyHelpToolsHeight.dispose();
    gFFI.canvasModel.disposeEdgeScrollFallback();
    // https://github.com/flutter/flutter/issues/64935
    gFFI.dialogManager.hideMobileActionsOverlay(store: false);
    gFFI.inputModel.listenToMouse(false);
    gFFI.imageModel.disposeImage();
    gFFI.cursorModel.disposeImages();
    final remoteKeyboardCleanup = _setAndroidRemoteKeyboardInput(false);
    final softKeyboardRestore = gFFI.invokeMethod("enable_soft_keyboard", true);
    final sessionClose = gFFI.close();
    _mobileFocusNode.dispose();
    _physicalFocusNode.dispose();
    _textController.dispose();
    _timer?.cancel();
    _iosKeyboardWorkaroundTimer?.cancel();
    gFFI.dialogManager.dismissAll();
    WakelockManager.disable(_uniqueKey);
    final keyboardVisibilityCancel = keyboardSubscription.cancel();
    removeSharedStates(widget.id);
    // `on_voice_call_closed` should be called when the connection is ended.
    // The inner logic of `on_voice_call_closed` will check if the voice call is active.
    // Only one client is considered here for now.
    gFFI.chatModel.onVoiceCallClosed("End connetion");
    super.dispose();
    unawaited(
      _finishDispose(
        outgoingSubscriptionCancel: outgoingSubscriptionCancel,
        remoteKeyboardCleanup: remoteKeyboardCleanup,
        softKeyboardRestore: softKeyboardRestore,
        sessionClose: sessionClose,
        keyboardVisibilityCancel: keyboardVisibilityCancel,
      ),
    );
  }

  Future<void> _finishDispose({
    required Future<void>? outgoingSubscriptionCancel,
    required Future<void> remoteKeyboardCleanup,
    required Future<bool> softKeyboardRestore,
    required Future<void> sessionClose,
    required Future<void> keyboardVisibilityCancel,
  }) async {
    try {
      await Future.wait<void>([
        if (outgoingSubscriptionCancel != null) outgoingSubscriptionCancel,
        remoteKeyboardCleanup,
        softKeyboardRestore.then<void>((_) {}),
        sessionClose,
        keyboardVisibilityCancel,
      ]);
    } catch (error, stackTrace) {
      debugPrint('Failed to finish remote page disposal: $error\n$stackTrace');
    } finally {
      try {
        await SystemChrome.setEnabledSystemUIMode(
          SystemUiMode.manual,
          overlays: SystemUiOverlay.values,
        );
      } catch (error, stackTrace) {
        debugPrint('Failed to restore system UI: $error\n$stackTrace');
      }
    }
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (isIOS) {
      ForegroundClipboardSync.instance.setForeground(state == AppLifecycleState.resumed);
    }
    // In the background neither video nor sound runs.
    sessionReportAppLifecycle(sessionId, state);
    if (state == AppLifecycleState.resumed) {
      trySyncClipboard();
      unawaited(_reconnectController.enterForeground());
    } else if (state == AppLifecycleState.paused) {
      unawaited(
        gFFI.inputModel.resetKeyboard(
          KeyboardResetReason.applicationBackground,
          invalidatePending: true,
          allowBlockedReleases: true,
        ),
      );
      unawaited(
        _reconnectController.enterBackground(
          closeSession: isIOS,
          sessionClosed: gFFI.closed,
        ),
      );
    }
  }

  // For client side
  // When swithing from other app to this app, try to sync clipboard.
  void trySyncClipboard() {
    if (isIOS) {
      unawaited(ForegroundClipboardSync.instance.poll());
    } else {
      gFFI.invokeMethod("try_sync_clipboard");
    }
  }

  // to-do: It should be better to use transparent color instead of the bgColor.
  // But for now, the transparent color will cause the canvas to be white.
  // I'm sure that the white color is caused by the Overlay widget in BlockableOverlay.
  // But I don't know why and how to fix it.
  Widget emptyOverlay(Color bgColor) => BlockableOverlay(
    /// the Overlay key will be set with _blockableOverlayState in BlockableOverlay
    /// see override build() in [BlockableOverlay]
    state: _blockableOverlayState,
    underlying: Container(color: bgColor),
  );

  void onSoftKeyboardChanged(bool visible) {
    if (!visible) _restorePersistedToolbarPlacement();
    if (gFFI.dialogManager.hasOpenDialogs) {
      _timer?.cancel();
      _iosKeyboardWorkaroundTimer?.cancel();
      _iosKeyboardWorkaroundTimer = null;
      return;
    }

    if (!visible) {
      unawaited(
        gFFI.inputModel.resetKeyboard(
          KeyboardResetReason.keyboardHide,
          invalidatePending: true,
          allowBlockedReleases: true,
        ),
      );
      SystemChrome.setEnabledSystemUIMode(SystemUiMode.manual, overlays: []);
      unawaited(_setAndroidRemoteKeyboardInput(false));
      // [pi.version.isNotEmpty] -> check ready or not, avoid login without soft-keyboard
      if (gFFI.chatModel.chatWindowOverlayEntry == null &&
          gFFI.ffiModel.pi.version.isNotEmpty) {
        gFFI.invokeMethod("enable_soft_keyboard", false);
      }

      // Workaround for iOS: physical keyboard input fails after virtual keyboard is hidden
      // https://github.com/flutter/flutter/issues/39900
      // https://github.com/rustdesk/rustdesk/discussions/11843#discussioncomment-13499698 - Virtual keyboard issue
      if (isIOS) {
        _iosKeyboardWorkaroundTimer?.cancel();
        _iosKeyboardWorkaroundTimer = Timer(Duration(milliseconds: 100), () {
          if (!mounted) return;
          _physicalFocusNode.unfocus();
          _iosKeyboardWorkaroundTimer = Timer(Duration(milliseconds: 50), () {
            if (!mounted) return;
            _physicalFocusNode.requestFocus();
          });
        });
      }
    } else {
      _iosKeyboardWorkaroundTimer?.cancel();
      _iosKeyboardWorkaroundTimer = null;
      _timer?.cancel();
      _timer = Timer(kMobileDelaySoftKeyboardFocus, () {
        SystemChrome.setEnabledSystemUIMode(
          SystemUiMode.manual,
          overlays: SystemUiOverlay.values,
        );
        _requestMobileSoftKeyboard();
      });
    }
    // update for Scaffold
    setState(() {});
  }

  bool _softKeyboardSentinelWasReplaced(String oldValue, String newValue) {
    final firstMarkerChanged =
        oldValue.isNotEmpty &&
        newValue.isNotEmpty &&
        oldValue[0] == '1' &&
        newValue[0] != '1';
    final fullSentinelReplaced =
        oldValue.startsWith(initText) &&
        !newValue.startsWith(initText) &&
        !(oldValue == initText && newValue.length == initText.length - 1);
    return firstMarkerChanged || fullSentinelReplaced;
  }

  void _handleIOSSoftKeyboardInput(TextEditingValue newValue) {
    final oldValue = _lastSoftKeyboardValue.text == _value
        ? _lastSoftKeyboardValue
        : TextEditingValue(
            text: _value,
            selection: TextSelection.collapsed(offset: _value.length),
          );
    final edit = mobileIOSSoftKeyboardTextEdit(
      oldValue,
      newValue,
      internalSentinel: initText,
      hasPasteProvenance: _textController.consumePasteProvenance(oldValue),
    );
    _value = newValue.text;
    _lastSoftKeyboardValue = newValue;
    _inputMobileTextEdit(
      edit,
      allowModifierShortcuts: !_textController.isLiteralEdit,
    );
  }

  void _handleNonIOSSoftKeyboardInput(String newValue) {
    final oldValue = _value;
    _value = newValue;
    final replacedByClipboard = _softKeyboardSentinelWasReplaced(
      oldValue,
      newValue,
    );
    final edit = mobileCommittedTextEdit(
      oldValue,
      newValue,
      replacedByClipboard: replacedByClipboard,
    );
    _inputMobileTextEdit(
      edit,
      allowModifierShortcuts:
          !replacedByClipboard && !_textController.isLiteralEdit,
    );
    if (!replacedByClipboard &&
        oldValue.isNotEmpty &&
        edit.deleteBeforeGraphemes == 0 &&
        const {
          '""',
          '()',
          '[]',
          '<>',
          '{}',
          '“”',
          '《》',
          '（）',
          '【】',
        }.contains(edit.text)) {
      openKeyboard();
    }
  }

  // handle mobile virtual keyboard
  void _handleSoftKeyboardEditingValue() {
    if (_updatingSoftKeyboardText || !_showEdit) return;
    final returnBaseline = _textController.returnEchoBaseline;
    if (returnBaseline != null) {
      _value = returnBaseline;
      _lastSoftKeyboardValue =
          _textController.returnEchoBaselineValue ?? _textController.value;
    }
    final composing = _textController.value.composing;
    if (composing.isValid && !composing.isCollapsed) return;
    handleSoftKeyboardInput(_textController.text);
  }

  void handleSoftKeyboardInput(String newValue) {
    if (isIOS) {
      _handleIOSSoftKeyboardInput(
        _textController.value.text == newValue
            ? _textController.value
            : TextEditingValue(
                text: newValue,
                selection: TextSelection.collapsed(offset: newValue.length),
              ),
      );
    } else {
      _handleNonIOSSoftKeyboardInput(newValue);
    }
  }

  void _handleSoftKeyboardEnter() {
    if (_updatingSoftKeyboardText || !_showEdit) return;
    inputModel.inputKey('VK_ENTER');
  }

  void _inputMobileTextEdit(
    MobileCommittedTextEdit edit, {
    bool allowModifierShortcuts = false,
  }) {
    if (edit.isEmpty) return;
    inputModel.inputMobileTextEdit(
      text: edit.text,
      deleteBeforeGraphemes: edit.deleteBeforeGraphemes,
      deleteAfterGraphemes: edit.deleteAfterGraphemes,
      allowModifierShortcuts: allowModifierShortcuts,
    );
  }

  Future<void> _setAndroidRemoteKeyboardInput(bool enabled) async {
    if (!isAndroid) return;
    await gFFI.invokeMethod('set_remote_keyboard_input', {
      'enabled': enabled &&
          _keyboardInputModes.canDispatch &&
          _usesAndroidNativeKeyboardInput,
      'session_id': sessionId.toString(),
      'mode': _keyboardInputModes.value.storedMode,
    });
  }

  void _requestMobileSoftKeyboard() {
    if (!mounted || !_showEdit || !_keyboardInputModes.canDispatch) return;
    if (_usesAndroidNativeKeyboardInput) {
      _mobileFocusNode.unfocus();
      unawaited(_setAndroidRemoteKeyboardInput(true));
      return;
    }
    _mobileFocusNode.requestFocus();
    if (!isIOS) return;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted || !_showEdit || !_mobileFocusNode.hasFocus) return;
      unawaited(SystemChannels.textInput.invokeMethod<void>('TextInput.show'));
    });
  }

  // The host reports where its focus is (the option to open the keyboard for a remote text
  // field asked it to). Open the keyboard when the user has just touched a text field.
  void _onRemoteTextInputFocus(bool editable) {
    if (!mounted) return;
    final lastTouch = gFFI.inputModel.lastRemotePointerDown;
    if (!shouldOpenKeyboardForRemoteTextField(
      enabled:
          bind.mainGetLocalOption(key: kOptionShowKeyboardForTextField) == 'Y',
      editable: editable,
      keyboardVisible: keyboardVisibilityController.isVisible && _showEdit,
      canType: gFFI.ffiModel.keyboard &&
          !gFFI.ffiModel.viewOnly &&
          _keyboardInputModes.canDispatch,
      sinceLastTouch:
          lastTouch == null ? null : DateTime.now().difference(lastTouch),
    )) {
      return;
    }
    openKeyboard();
  }

  void openKeyboard() {
    gFFI.invokeMethod("enable_soft_keyboard", true);
    unawaited(_setAndroidRemoteKeyboardInput(false));
    // destroy first, so that our _value trick can work
    _value = initText;
    _updatingSoftKeyboardText = true;
    _textController.text = _value;
    _updatingSoftKeyboardText = false;
    _lastSoftKeyboardValue = TextEditingValue(
      text: _value,
      selection: TextSelection.collapsed(offset: _value.length),
    );
    setState(() => _showEdit = false);
    _timer?.cancel();
    _timer = Timer(kMobileDelaySoftKeyboard, () {
      // show now, and sleep a while to requestFocus to
      // make sure edit ready, so that keyboard won't show/hide/show/hide happen
      setState(() => _showEdit = true);
      _timer?.cancel();
      _timer = Timer(kMobileDelaySoftKeyboardFocus, () {
        SystemChrome.setEnabledSystemUIMode(
          SystemUiMode.manual,
          overlays: SystemUiOverlay.values,
        );
        _requestMobileSoftKeyboard();
      });
    });
  }

  Widget _bottomWidget() =>
      _showGestureHelp ? getGestureHelp() : const Offstage();

  @override
  Widget build(BuildContext context) {
    final keyboardIsVisible =
        keyboardVisibilityController.isVisible && _showEdit;
    final showActionButton = keyboardIsVisible || _showGestureHelp;

    return WillPopScope(
      onWillPop: () async {
        _requestDisconnect();
        return false;
      },
      child: Scaffold(
        // workaround for https://github.com/rustdesk/rustdesk/issues/3131
        floatingActionButtonLocation: keyboardIsVisible
            ? FABLocation(
                FloatingActionButtonLocation.endFloat,
                0,
                -kMobileRemoteKeyboardCollapseButtonLift,
              )
            : null,
        floatingActionButton: !showActionButton
            ? null
            : FloatingActionButton(
                mini: !keyboardIsVisible,
                child: Icon(Icons.expand_more, color: Colors.white),
                backgroundColor: MyTheme.accent,
                onPressed: () {
                  setState(() {
                    if (keyboardIsVisible) {
                      _showEdit = false;
                      gFFI.invokeMethod("enable_soft_keyboard", false);
                      unawaited(_setAndroidRemoteKeyboardInput(false));
                      _mobileFocusNode.unfocus();
                      _physicalFocusNode.requestFocus();
                    } else if (_showGestureHelp) {
                      _showGestureHelp = false;
                    }
                  });
                },
              ),
        bottomNavigationBar: Obx(
          () => Stack(
            alignment: Alignment.bottomCenter,
            children: [
              gFFI.ffiModel.pi.isSet.isTrue &&
                      gFFI.ffiModel.waitForFirstImage.isTrue
                  ? emptyOverlay(MyTheme.canvasColor)
                  : () {
                      gFFI.ffiModel.tryShowAndroidActionsOverlay();
                      return Offstage();
                    }(),
              _bottomWidget(),
              gFFI.ffiModel.pi.isSet.isFalse
                  ? emptyOverlay(MyTheme.canvasColor)
                  : Offstage(),
            ],
          ),
        ),
        body: Obx(
          () => Stack(
            children: [
              Positioned.fill(
                child: getRawPointerAndKeyBody(
                  Overlay(
                    initialEntries: [
                      OverlayEntry(
                        builder: (context) {
                          return Container(
                            color: kColorCanvas,
                            child: isWebDesktop
                                ? getBodyForDesktopWithListener()
                                : SafeArea(
                                    child: OrientationBuilder(
                                      builder: (ctx, orientation) {
                                        if (_currentOrientation !=
                                            orientation) {
                                          Timer(
                                            const Duration(milliseconds: 200),
                                            () {
                                              gFFI.dialogManager
                                                  .resetMobileActionsOverlay(
                                                    ffi: gFFI,
                                                  );
                                              _currentOrientation = orientation;
                                              gFFI.canvasModel
                                                  .updateViewStyle();
                                            },
                                          );
                                        }
                                        final inputBody = Container(
                                          color: MyTheme.canvasColor,
                                          child: getBodyForMobile(),
                                        );
                                        return KeyedSubtree(
                                          key: _mobileRemoteInputRegionKey,
                                          child:
                                              inputModel.isPhysicalMouse.value
                                              ? inputBody
                                              : RawTouchGestureDetectorRegion(
                                                  child: inputBody,
                                                  ffi: gFFI,
                                                  cursorInertiaDurationMs:
                                                      _cursorInertiaSettings
                                                          .durationMs,
                                                ),
                                        );
                                      },
                                    ),
                                  ),
                          );
                        },
                      ),
                    ],
                  ),
                ),
              ),
              DisplayRenderStatus(
                model: gFFI.displayRenderStates,
                translate: translate,
                label: (display) =>
                    '${translate("Display")} ${gFFI.ffiModel.pi.monitorLabel(display)}',
                visible: (display) =>
                    display < gFFI.ffiModel.pi.displays.length &&
                    (gFFI.ffiModel.pi.currentDisplay == kAllDisplayValue ||
                        gFFI.ffiModel.pi.currentDisplay == display),
              ),
              if (!isWebDesktop)
                SafeArea(
                  child: Align(
                    alignment: Alignment.bottomCenter,
                    child: KeyHelpTools(
                      onHeightChanged: _onKeyHelpToolsHeightChanged,
                      keyboardIsVisible: keyboardIsVisible,
                      showGestureHelp: _showGestureHelp,
                      quickKeyOrder: _quickKeyOrder,
                      remoteInputRegionKey: _mobileRemoteInputRegionKey,
                    ),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }

  Widget getRawPointerAndKeyBody(Widget child) {
    final ffiModel = Provider.of<FfiModel>(context);
    return RawPointerMouseRegion(
      cursor: ffiModel.keyboard ? SystemMouseCursors.none : MouseCursor.defer,
      inputModel: inputModel,
      // Disable RawKeyFocusScope before the connecting is established.
      // The "Delete" key on the soft keyboard may be grabbed when inputting the password dialog.
      child: gFFI.ffiModel.pi.isSet.isTrue
          ? RawKeyFocusScope(
              focusNode: _physicalFocusNode,
              inputModel: inputModel,
              child: child,
            )
          : child,
    );
  }

  void _onKeyHelpToolsHeightChanged(double height) {
    if (mounted) _keyHelpToolsHeight.value = height;
  }

  void _restorePersistedToolbarPlacement() {
    if (_toolbarPlacementSettings == _persistedToolbarPlacementSettings) {
      return;
    }
    if (mounted) {
      setState(
        () => _toolbarPlacementSettings = _persistedToolbarPlacementSettings,
      );
    }
  }

  Future<void> _toggleQualityMonitor() async {
    await LiveSessionSettingsRepository.forSession(
      sessionId,
    ).toggle(LiveSessionSettingsRegistry.showQualityMonitor);
    await gFFI.qualityMonitorModel.checkShowQualityMonitor(sessionId);
  }

  Widget getFloatingToolbar() {
    final ffiModel = Provider.of<FfiModel>(context);
    final cursorModel = Provider.of<CursorModel>(context);
    return ListenableBuilder(
      listenable: Listenable.merge([
        gFFI.qualityMonitorModel.showListenable,
        ffiModel.sharedViewers,
      ]),
      builder: (context, _) => Obx(() {
        final pi = ffiModel.pi;
        final currentDisplay = CurrentDisplayState.find(widget.id).value;
        final monitors = mobileRemoteToolbarMonitors(
          peer: pi,
          showMonitors: _showMonitorsInToolbar,
          currentDisplay: currentDisplay,
          onSelected: (display) => openMonitorInTheSameTab(display, gFFI, pi),
        );
        return MobileRemoteToolbar(
          onDisconnect: _requestDisconnect,
          onOptions: () {
            setState(() => _showEdit = false);
            showOptions(
              context,
              widget.id,
              gFFI.dialogManager,
              settingsRepository: _settingsRepository,
              toolbarTransparencySettings: _toolbarTransparencySettings,
              onToolbarTransparencySettingsChanged: (settings) {
                if (mounted) {
                  setState(() => _toolbarTransparencySettings = settings);
                }
              },
              showMonitorsInToolbar: _showMonitorsInToolbar,
              onShowMonitorsInToolbarChanged: (value) {
                if (mounted) {
                  setState(() => _showMonitorsInToolbar = value);
                }
              },
              hideToolbarWithKeyboard: _hideToolbarWithKeyboard,
              onHideToolbarWithKeyboardChanged: (value) {
                if (mounted) {
                  setState(() => _hideToolbarWithKeyboard = value);
                }
              },
              cursorInertiaSettings: _cursorInertiaSettings,
              onCursorInertiaSettingsChanged: (settings) {
                if (mounted) {
                  setState(() => _cursorInertiaSettings = settings);
                }
              },
            );
          },
          onKeyboard: openKeyboard,
          onMobileActions: () =>
              gFFI.dialogManager.toggleMobileActionsOverlay(ffi: gFFI),
          onGestureHelp: () =>
              setState(() => _showGestureHelp = !_showGestureHelp),
          onMore: () {
            setState(() => _showEdit = false);
            showActions(widget.id);
          },
          onDebug: !isWeb && kClipboardDiagnosticsEnabled &&
                  gFFI.connType == ConnType.defaultConn
              ? () {
                  setState(() => _showEdit = false);
                  showMobileRemotePopupMenu(context, [
                    MobileRemoteMenuItem(
                      child: const Text('Clipboard listener'),
                      onPressed: () => showSessionClipboardDiagnostics(context, gFFI),
                    ),
                    MobileRemoteMenuItem(
                      child: const Text('Clipboard tests: both directions'),
                      onPressed: () => showSessionClipboardDiagnostics(
                        context, gFFI, showTests: true,
                      ),
                    ),
                    MobileRemoteMenuItem(
                      child: const Text('Results and listener log'),
                      onPressed: () => showSessionClipboardDiagnostics(
                        context, gFFI, showTests: true,
                      ),
                    ),
                  ],
                    title: Text(translate('Clipboard diagnostics')),
                    dialogManager: gFFI.dialogManager,
                  );
                }
              : null,
          showInputControls:
              !isWebDesktop && !ffiModel.viewOnly && ffiModel.keyboard,
          peerIsAndroid: ffiModel.isPeerAndroid,
          touchMode: ffiModel.touchMode,
          waitForFirstImage: ffiModel.waitForFirstImage.isTrue,
          qualityMonitorVisible: gFFI.qualityMonitorModel.showListenable.value,
          onQualityMonitor: () => unawaited(_toggleQualityMonitor()),
          qualityMonitorTooltip: translate('Quality monitor'),
          sharedViewerCount: ffiModel.sharedViewers.viewers.length,
          onSharedViewers: isWeb
              ? null
              : () => unawaited(showSharedViewersDialog(gFFI)),
          sharedViewersTooltip: translate('Connected viewers'),
          monitors: monitors,
          cursorPosition:
              cursorModel.mobileViewportPosition - const Offset(8, 8),
          transparencySettings: _toolbarTransparencySettings,
          placementSettings: _toolbarPlacementSettings,
          onPlacementChanged: (settings) {
            if (mounted) {
              setState(() => _toolbarPlacementSettings = settings);
            }
            // The keyboard shrinks the toolbar area; keep such moves transient.
            if (keyboardVisibilityController.isVisible) return;
            _persistedToolbarPlacementSettings = settings;
            unawaited(
              _settingsRepository.storePlacement(settings),
            );
          },
        );
      }),
    );
  }

  bool get showCursorPaint =>
      !gFFI.ffiModel.isPeerAndroid &&
      !gFFI.canvasModel.cursorEmbedded &&
      !gFFI.inputModel.relativeMouseMode.value;

  Widget getBodyForMobile() {
    final keyboardIsVisible = keyboardVisibilityController.isVisible;
    return Listener(
      onPointerSignal: (event) {
        if (event is! PointerScrollEvent || event.scrollDelta.dy == 0) return;
        final factor = math.exp(-event.scrollDelta.dy / 200);
        gFFI.canvasModel.updateScale(factor, event.localPosition);
      },
      child: Container(
        color: MyTheme.canvasColor,
        child: Stack(
          children: () {
            final paints = [
              const ImagePaint(),
              PositionedQualityMonitor(
                qualityMonitorModel: gFFI.qualityMonitorModel,
                onBoundsChanged: _onQualityMonitorBounds,
              ),
              SizedBox(
                width: 0,
                height: 0,
                child: !_showEdit || _usesAndroidNativeKeyboardInput
                    ? Container()
                    : MobileRemoteTextInput(
                        focusNode: _mobileFocusNode,
                        controller: _textController,
                        onEnter: _handleSoftKeyboardEnter,
                      ).workaroundFreezeLinuxMint(),
              ),
            ];
            if (showCursorPaint) {
              paints.add(mobileRemoteCursorOverlay(widget.id));
            }
            if (gFFI.ffiModel.touchMode) {
              paints.add(FloatingMouse(ffi: gFFI));
            } else {
              paints.add(FloatingMouseWidgets(ffi: gFFI));
            }
            if (gFFI.ffiModel.pi.displays.isNotEmpty) {
              paints.add(
                Positioned.fill(
                  child: Visibility(
                    visible: mobileRemoteToolbarVisibleWithKeyboard(
                      keyboardVisible: keyboardIsVisible,
                      hideWithKeyboard: _hideToolbarWithKeyboard,
                    ),
                    maintainState: true,
                    child: ValueListenableBuilder<double>(
                      valueListenable: _keyHelpToolsHeight,
                      builder: (context, keyHelpToolsHeight, toolbar) =>
                          Padding(
                            padding: EdgeInsets.fromLTRB(
                              8,
                              8,
                              8,
                              8 +
                                  mobileRemoteToolbarKeyboardBottomReserve(
                                    keyboardVisible: keyboardIsVisible,
                                    keyHelpToolsHeight: keyHelpToolsHeight,
                                    collapseButtonVisible:
                                        keyboardIsVisible && _showEdit,
                                  ),
                            ),
                            child: toolbar,
                          ),
                      child: getFloatingToolbar(),
                    ),
                  ),
                ),
              );
            }
            if (_showCustomButtonEditor) {
              paints.add(
                Positioned.fill(child: _buildCustomButtonEditor(context)),
              );
            }
            return paints;
          }(),
        ),
      ),
    );
  }

  Widget getBodyForDesktopWithListener() {
    final ffiModel = Provider.of<FfiModel>(context);
    var paints = <Widget>[const ImagePaint()];
    if (showCursorPaint) {
      final cursor = LiveSessionSettingsRepository.forSession(
        sessionId,
      ).readSync(LiveSessionSettingsRegistry.showRemoteCursor);
      if (ffiModel.keyboard || cursor) {
        paints.add(mobileRemoteCursorOverlay(widget.id));
      }
    }
    return Container(
      color: MyTheme.canvasColor,
      child: Stack(children: paints),
    );
  }

  List<TTextMenu> _getMobileActionMenus() {
    if (!gFFI.ffiModel.pi.capabilities.mobileSystemActions ||
        !gFFI.ffiModel.keyboard) {
      return [];
    }
    final enabled = versionCmp(gFFI.ffiModel.pi.version, '1.2.7') >= 0;
    if (!enabled) return [];
    return [
      TTextMenu(
        child: Text(translate('Back')),
        onPressed: () => gFFI.inputModel.onMobileBack(),
      ),
      TTextMenu(
        child: Text(translate('Home')),
        onPressed: () => gFFI.inputModel.onMobileHome(),
      ),
      TTextMenu(
        child: Text(translate('Apps')),
        onPressed: () => gFFI.inputModel.onMobileApps(),
      ),
      TTextMenu(
        child: Text(translate('Volume up')),
        onPressed: () => gFFI.inputModel.onMobileVolumeUp(),
      ),
      TTextMenu(
        child: Text(translate('Volume down')),
        onPressed: () => gFFI.inputModel.onMobileVolumeDown(),
      ),
      TTextMenu(
        child: Text(translate('Power')),
        onPressed: () => gFFI.inputModel.onMobilePower(),
      ),
    ];
  }

  void showActions(String id) async {
    final modeEpoch = _keyboardInputModes.epoch;
    final mobileActionMenus = _getMobileActionMenus();
    final keyboardToggles = toolbarKeyboardToggles(gFFI);
    final currentKeyboardMode =
        await bind.sessionGetKeyboardMode(sessionId: gFFI.sessionId) ??
        kKeyLegacyMode;
    if (!mounted || !_keyboardInputModes.accepts(modeEpoch)) return;
    final keyboardV2Supported =
        gFFI.ffiModel.pi.capabilities.keyboardV2CommittedText;
    final physicalKeyInputSupported =
        gFFI.ffiModel.pi.capabilities.physicalKeyInput(
      translateModeSupported: bind.sessionIsKeyboardModeSupported(
        sessionId: gFFI.sessionId,
        mode: kKeyTranslateMode,
      ),
    );
    const keyboardModeLabels = <String, String>{
      kKeyLegacyMode: 'Legacy mode',
      kKeyMapMode: 'Map mode',
      kKeyTranslateMode: 'Translate mode',
    };
    final keyboardModes = <MobileRemoteRadioItem>[
      for (final entry in keyboardModeLabels.entries)
        if ((gFFI.ffiModel.isPeerAndroid
            ? entry.key == kKeyLegacyMode
            : bind.sessionIsKeyboardModeSupported(
                sessionId: gFFI.sessionId,
                mode: entry.key,
              )))
          MobileRemoteRadioItem(
            value: entry.key,
            child: Text(
              translate(entry.value) +
                  (entry.key == kKeyTranslateMode ? ' beta' : ''),
            ),
            onChanged: gFFI.ffiModel.viewOnly
                ? null
                : (value) async {
                    if (value == null) return;
                    await gFFI.inputModel.resetKeyboard(
                      KeyboardResetReason.inputModeChange,
                      invalidatePending: true,
                      allowBlockedReleases: true,
                    );
                    await bind.sessionSetKeyboardMode(
                      sessionId: gFFI.sessionId,
                      value: value,
                    );
                    await gFFI.inputModel.updateKeyboardMode();
                  },
          ),
    ];
    final keyboardInputModes = keyboardV2Supported
        ? <MobileRemoteRadioItem>[
            for (final entry in const <String, String>{
              kKeyboardInputModeAuto: 'Auto',
              kKeyboardInputModeText: 'Text input',
              kKeyboardInputModePhysical: 'Physical keys',
            }.entries)
              if (entry.key != kKeyboardInputModePhysical ||
                  physicalKeyInputSupported)
                MobileRemoteRadioItem(
                  value: entry.key,
                  child: Text(translate(entry.value)),
                  onChanged: gFFI.ffiModel.viewOnly
                      ? null
                      : (value) async {
                          if (value == null) return;
                          await _changeKeyboardInputMode(value, modeEpoch);
                        },
                ),
          ]
        : const <MobileRemoteRadioItem>[];
    if (!mounted) return;
    gFFI.dialogManager
        .show(
          (setDialogState, close, dialogContext) {
            final menus = toolbarControls(
              context,
              id,
              gFFI,
              closeMenu: close,
            );
            MobileRemoteActionItem actionItem(TTextMenu menu) =>
                MobileRemoteActionItem(
                  child: menu.getChild(wrapLabel: useMobileModalDesign),
                  onPressed: menu.onPressed == null
                      ? null
                      : () {
                          close();
                          Future<void>.delayed(Duration.zero, menu.onPressed!);
                        },
                );

            Widget buildDialog(BuildContext context, Widget? child) =>
                _mobileRemoteMenuDialog(
              dialogContext: dialogContext,
              title: translate('More actions'),
              onClose: close,
              scrollable: true,
              child: MobileRemoteActionsContent(
                showTitle: !useMobileModalDesign,
                primarySections: [
                  if (gFFI.ffiModel.keyboard)
                    MobileRemoteActionSection(
                      id: 'keyboard',
                      title: Text(translate('Keyboard Settings')),
                      content: MobileRemoteKeyboardSettingsContent(
                        mode: currentKeyboardMode,
                        modes: keyboardModes,
                        modeHeading: translate('Keyboard mode'),
                        inputMode: keyboardV2Supported
                            ? _keyboardInputModes.value.storedMode
                            : null,
                        inputModes: keyboardInputModes,
                        inputModeHeading: translate('Input mode'),
                        toggles: [
                          if (!keyboardV2Supported && physicalKeyInputSupported)
                            MobileRemoteToggleItem(
                              id: 'physical-key-input',
                              commitSelection: false,
                              value: _keyboardInputModes.value.physicalKeyInput,
                              child: Text(
                                translate(
                                  'Physical key input (VM compatibility)',
                                ),
                              ),
                              onChanged: gFFI.ffiModel.viewOnly
                                  ? null
                                  : (value) async {
                                      if (value == null) return;
                                      final mode = value
                                          ? kKeyboardInputModeAuto
                                          : kKeyboardInputModeText;
                                      await _changeKeyboardInputMode(
                                        mode,
                                        modeEpoch,
                                      );
                                    },
                            ),
                          for (var i = 0; i < keyboardToggles.length; i++)
                            MobileRemoteToggleItem(
                              id: 'keyboard-$i',
                              value: keyboardToggles[i].value,
                              child: keyboardToggles[i].child,
                              onChanged: keyboardToggles[i].onChanged,
                            ),
                        ],
                        actions: [
                          if (!gFFI.ffiModel.viewOnly)
                            MobileRemoteActionItem(
                              child: Text(translate('Trackpad speed')),
                              onPressed: () {
                                close();
                                Future<void>.delayed(Duration.zero, () {
                                  trackpadSpeedDialog(gFFI.sessionId, gFFI);
                                });
                              },
                            ),
                        ],
                      ),
                    ),
                ],
                sections: [
                  if (mobileActionMenus.isNotEmpty)
                    MobileRemoteActionSection(
                      id: 'android',
                      title: Text(translate('Android device actions')),
                      actions: [
                        for (final menu in mobileActionMenus) actionItem(menu),
                      ],
                    ),
                ],
                actions: [
                  if (!isWeb)
                    MobileRemoteActionItem(
                      child: Text(translate('Chat')),
                      onPressed: () {
                        close();
                        Future<void>.delayed(Duration.zero, _openChat);
                      },
                    ),
                  for (final menu in menus) actionItem(menu),
                ],
                navigationItems: [
                  if (!gFFI.ffiModel.viewOnly)
                    MobileRemoteNavigationItem(
                      id: 'custom-buttons',
                      child: Text(translate('Customize keyboard buttons')),
                      onPressed: () {
                        close();
                        setState(() => _showCustomButtonEditor = true);
                      },
                    ),
                ],
              ),
            );
            return AnimatedBuilder(
              animation: _keyboardInputModes,
              builder: buildDialog,
            );
          },
          clickMaskDismiss: true,
          backDismiss: true,
        )
        .then((_) {
          _disableAndroidSoftKeyboard();
        });
  }

  Widget _buildCustomButtonEditor(BuildContext context) {
    final isMac = gFFI.ffiModel.pi.capabilities.isMacOS;
    return Material(
      color: Theme.of(context).colorScheme.surface,
      child: SafeArea(
        child: Column(
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 8, 12, 4),
              child: Row(
                children: [
                  MobileMenuBackButton(
                    key: const Key('mobile-remote-custom-buttons-back'),
                    label: translate('Back'),
                    onPressed: () =>
                        setState(() => _showCustomButtonEditor = false),
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      translate('Customize keyboard buttons'),
                      style: Theme.of(context).textTheme.titleLarge,
                    ),
                  ),
                  TextButton.icon(
                    key: const Key('mobile-remote-custom-buttons-reset'),
                    onPressed: () => setState(() {
                      _quickKeyOrder = List<MobileRemoteQuickKey>.of(
                        mobileRemoteDefaultQuickKeyOrder,
                      );
                    }),
                    icon: const Icon(Icons.restart_alt),
                    label: Text(translate('Reset')),
                  ),
                ],
              ),
            ),
            const Divider(height: 1),
            Expanded(
              child: ReorderableListView.builder(
                key: const Key('mobile-remote-custom-buttons-list'),
                padding: const EdgeInsets.fromLTRB(0, 12, 0, 24),
                itemCount: _quickKeyOrder.length,
                onReorderItem: (oldIndex, newIndex) {
                  setState(() {
                    final item = _quickKeyOrder.removeAt(oldIndex);
                    _quickKeyOrder.insert(newIndex, item);
                  });
                },
                itemBuilder: (context, index) {
                  final item = _quickKeyOrder[index];
                  return MobileMenuRow(
                    key: ValueKey(item),
                    leading: const Icon(Icons.drag_handle),
                    title: Text(mobileRemoteQuickKeyLabel(item, isMac: isMac)),
                    subtitle: Text(translate('Drag to reorder')),
                    trailing: Text('${index + 1}'),
                  );
                },
              ),
            ),
          ],
        ),
      ),
    );
  }

  Future<void> _openChat() async {
    final supportsVoice = isAndroid &&
        await gFFI.invokeMethod('get_value', 'KEY_IS_SUPPORT_VOICE_CALL') == true;
    if (!mounted) return;
    if (supportsVoice) {
      await showChatOptions(widget.id);
    } else {
      onPressedTextChat(widget.id);
    }
  }

  onPressedTextChat(String id) {
    gFFI.chatModel.changeCurrentKey(MessageKey(id, ChatModel.clientModeID));
    gFFI.chatModel.toggleChatOverlay();
  }

  showChatOptions(String id) async {
    onPressVoiceCall() => bind.sessionRequestVoiceCall(sessionId: sessionId);
    onPressEndVoiceCall() => bind.sessionCloseVoiceCall(sessionId: sessionId);

    makeTextMenu(
      String label,
      Widget icon,
      VoidCallback onPressed, {
      TextStyle? labelStyle,
    }) => TTextMenu(
      child: Text(translate(label), style: labelStyle),
      trailingIcon: Transform.scale(
        scale: (isDesktop || isWebDesktop) ? 0.8 : 1,
        child: IgnorePointer(child: IconButton(onPressed: null, icon: icon)),
      ),
      onPressed: onPressed,
    );

    final isInVoice = [
      VoiceCallStatus.waitingForResponse,
      VoiceCallStatus.connected,
    ].contains(gFFI.chatModel.voiceCallStatus.value);
    final menus = [
      makeTextMenu(
        'Text chat',
        Icon(Icons.message, color: MyTheme.accent),
        () => onPressedTextChat(widget.id),
      ),
      isInVoice
          ? makeTextMenu(
              'End voice call',
              SvgPicture.asset(
                'assets/call_wait.svg',
                colorFilter: ColorFilter.mode(
                  Colors.redAccent,
                  BlendMode.srcIn,
                ),
              ),
              onPressEndVoiceCall,
              labelStyle: TextStyle(color: Colors.redAccent),
            )
          : makeTextMenu(
              'Voice call',
              SvgPicture.asset(
                'assets/call_wait.svg',
                colorFilter: ColorFilter.mode(MyTheme.accent, BlendMode.srcIn),
              ),
              onPressVoiceCall,
            ),
    ];

    Future.delayed(Duration.zero, () async {
      await showMobileRemotePopupMenu(context, [
        for (final menu in menus)
          MobileRemoteMenuItem(
            child: menu.getChild(wrapLabel: useMobileModalDesign),
            onPressed: menu.onPressed,
          ),
        ],
        title: Text(translate('Chat')),
        dialogManager: gFFI.dialogManager,
      );
    });
  }

  /// aka changeTouchMode
  BottomAppBar getGestureHelp() {
    return BottomAppBar(
      child: SingleChildScrollView(
        controller: ScrollController(),
        padding: EdgeInsets.symmetric(vertical: 10),
        child: GestureHelp(
          touchMode: gFFI.ffiModel.touchMode,
          onTouchModeChange: (t) {
            gFFI.ffiModel.toggleTouchMode();
            unawaited(
              _settingsRepository.storeTouchMode(gFFI.ffiModel.touchMode),
            );
          },
          virtualMouseMode: gFFI.ffiModel.virtualMouseMode,
          inputModel: gFFI.inputModel,
        ),
      ),
    );
  }
}

class KeyHelpTools extends StatefulWidget {
  final bool keyboardIsVisible;
  final bool showGestureHelp;
  final List<MobileRemoteQuickKey> quickKeyOrder;
  final GlobalKey remoteInputRegionKey;

  /// Reports the height occupied by the tools, or zero while they are hidden.
  final ValueChanged<double>? onHeightChanged;

  /// need to show by external request, etc [keyboardIsVisible] or [changeTouchMode]
  bool get requestShow => keyboardIsVisible || showGestureHelp;

  const KeyHelpTools({
    this.onHeightChanged,
    required this.keyboardIsVisible,
    required this.showGestureHelp,
    required this.quickKeyOrder,
    required this.remoteInputRegionKey,
  });

  @override
  State<KeyHelpTools> createState() => _KeyHelpToolsState();
}

class _KeyHelpToolsState extends State<KeyHelpTools>
    with WidgetsBindingObserver {
  var _more = true;
  var _fn = false;
  final _key = GlobalKey();
  double? _reportedHeight;

  InputModel get inputModel => gFFI.inputModel;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  // The bar sits on the soft keyboard. It is first measured when the keyboard begins to
  // slide in, while it is still at the bottom of the screen; measure it again as the
  // window's insets change, so that the canvas and the blocked area follow where it ends.
  @override
  void didChangeMetrics() => _scheduleRectUpdate();

  void _scheduleRectUpdate() {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) _updateRect();
    });
  }

  void _reportHeight(double height) {
    if (_reportedHeight == height) return;
    _reportedHeight = height;
    widget.onHeightChanged?.call(height);
  }

  _updateRect() {
    RenderObject? renderObject = _key.currentContext?.findRenderObject();
    if (renderObject == null) {
      return;
    }
    if (renderObject is RenderBox) {
      final size = renderObject.size;
      _reportHeight(size.height);
      final globalPosition = renderObject.localToGlobal(Offset.zero);
      final globalRect = globalPosition & size;
      final inputRenderObject = widget.remoteInputRegionKey.currentContext
          ?.findRenderObject();
      final inputRect =
          inputRenderObject is RenderBox && inputRenderObject.attached
          ? mobileRemoteInputLocalRect(
              globalRect: globalRect,
              inputRegionGlobalOrigin: inputRenderObject.localToGlobal(
                Offset.zero,
              ),
            )
          : globalRect;
      gFFI.cursorModel.keyHelpToolsVisibilityChanged(
        inputRect,
        globalRect,
        widget.keyboardIsVisible,
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: inputModel.mobileModifierState,
      builder: (context, child) => _buildTools(context),
    );
  }

  Widget _buildTools(BuildContext context) {
    final hasModifierOn =
        inputModel.ctrl ||
        inputModel.alt ||
        inputModel.shift ||
        inputModel.command;

    if (!hasModifierOn && !widget.requestShow) {
      gFFI.cursorModel.keyHelpToolsVisibilityChanged(
        null,
        null,
        widget.keyboardIsVisible,
      );
      if (_reportedHeight != 0) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted) _reportHeight(0);
        });
      }
      return Offstage();
    }

    final pi = gFFI.ffiModel.pi;
    final isMac = pi.capabilities.isMacOS;
    final isWin = pi.capabilities.isWindows;
    final isLinux = pi.capabilities.isLinux;
    final modifiers = inputModel.mobileModifierState;
    _scheduleRectUpdate();
    return MobileRemoteKeyHelpTools(
      key: _key,
      ctrlActive: inputModel.ctrl,
      altActive: inputModel.alt,
      shiftActive: inputModel.shift,
      commandActive: inputModel.command,
      ctrlLocked:
          modifiers.modeFor(MobileModifierKey.ctrl) ==
          MobileModifierMode.locked,
      altLocked:
          modifiers.modeFor(MobileModifierKey.alt) == MobileModifierMode.locked,
      shiftLocked:
          modifiers.modeFor(MobileModifierKey.shift) ==
          MobileModifierMode.locked,
      commandLocked:
          modifiers.modeFor(MobileModifierKey.command) ==
          MobileModifierMode.locked,
      functionKeysActive: _fn,
      moreKeysActive: _more,
      isMac: isMac,
      showWindowsLinuxKeys: isWin || isLinux,
      quickKeyOrder: widget.quickKeyOrder,
      onCtrl: () => inputModel.tapMobileModifier(MobileModifierKey.ctrl),
      onAlt: () => inputModel.tapMobileModifier(MobileModifierKey.alt),
      onShift: () => inputModel.tapMobileModifier(MobileModifierKey.shift),
      onCommand: () => inputModel.tapMobileModifier(MobileModifierKey.command),
      onCtrlDoubleTap: () =>
          inputModel.lockMobileModifier(MobileModifierKey.ctrl),
      onAltDoubleTap: () =>
          inputModel.lockMobileModifier(MobileModifierKey.alt),
      onShiftDoubleTap: () =>
          inputModel.lockMobileModifier(MobileModifierKey.shift),
      onCommandDoubleTap: () =>
          inputModel.lockMobileModifier(MobileModifierKey.command),
      onFunctionKeys: () {
        setState(() {
          _fn = !_fn;
        });
      },
      onMoreKeys: () {
        setState(() {
          _more = !_more;
        });
      },
      onKeyPressed: inputModel.inputKey,
      onShortcutPressed: (key) => sendPrompt(isMac, key),
      labelBuilder: translate,
    );
  }
}

class ImagePaint extends StatelessWidget {
  const ImagePaint({Key? key}) : super(key: key);

  void _requestTarget(
    ImageModel model,
    AndroidTextureTarget? target,
    int intentEpoch,
  ) {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      unawaited(
        model.requireAndroidTextureTarget(target, intentEpoch: intentEpoch),
      );
    });
  }

  @override
  Widget build(BuildContext context) {
    final m = Provider.of<ImageModel>(context);
    final c = Provider.of<CanvasModel>(context);
    final ffiModel = Provider.of<FfiModel>(context);
    var s = c.scale;
    if (!isMobileClient && ffiModel.isPeerLinux) {
      final displays = ffiModel.pi.getCurDisplays();
      if (displays.isNotEmpty) {
        s = s / displays[0].scale;
      }
    }
    final adjust = c.getAdjustY();
    if (ffiModel.pi.currentDisplay == kAllDisplayValue) {
      final bounds = ffiModel.displaysRect();
      return Stack(
        fit: StackFit.expand,
        children: [
          if (bounds != null)
            for (var index = 0; index < ffiModel.pi.displays.length; index++)
              if (m.imageForDisplay(index) != null)
                Positioned(
                  left: c.x + (ffiModel.pi.displays[index].x - bounds.left) * s,
                  top: c.y + adjust +
                      (ffiModel.pi.displays[index].y - bounds.top) * s,
                  width: ffiModel.pi.displays[index].width * s /
                      (ffiModel.isPeerLinux ? ffiModel.pi.displays[index].scale : 1),
                  height: ffiModel.pi.displays[index].height * s /
                      (ffiModel.isPeerLinux ? ffiModel.pi.displays[index].scale : 1),
                  child: RawImage(
                    key: ValueKey('mobile-combined-display-$index'),
                    image: m.imageForDisplay(index),
                    fit: BoxFit.fill,
                    filterQuality: mobileRemoteTextureFilterQuality(logicalScale: s),
                  ),
                ),
        ],
      );
    }
    final softwarePaint = CustomPaint(
      painter: ImagePainter(
        image: m.image,
        x: c.x / s,
        y: (c.y + adjust) / s,
        scale: s,
        filterQuality: isMobileClient
            ? mobileRemoteTextureFilterQuality(logicalScale: s)
            : null,
      ),
    );
    final display = ffiModel.pi.currentDisplay;
    final displayInfo = ffiModel.pi.tryGetDisplayIfNotAllDisplay();
    final intentEpoch = m.androidRenderTargetEpoch;
    if (!isAndroid ||
        !m.useTextureRender ||
        displayInfo == null ||
        displayInfo.width <= 0 ||
        displayInfo.height <= 0) {
      if (m.androidRenderTarget.phase != AndroidRenderTargetPhase.none) {
        _requestTarget(m, null, intentEpoch);
      }
      return softwarePaint;
    }
    final target = AndroidTextureTarget(
      display: display,
      width: displayInfo.width,
      height: displayInfo.height,
    );
    _requestTarget(m, target, intentEpoch);
    final snapshot = m.androidRenderTarget;
    if (!snapshot.canRenderTexture || snapshot.target != target) {
      return softwarePaint;
    }
    return Stack(
      fit: StackFit.expand,
      children: [
        Positioned(
          left: c.x,
          top: c.y + adjust,
          width: displayInfo.width * s,
          height: displayInfo.height * s,
          child: Texture(
            textureId: snapshot.textureId!,
            filterQuality: mobileRemoteTextureFilterQuality(logicalScale: s),
          ),
        ),
      ],
    );
  }
}

Widget mobileRemoteCursorOverlay(String id) =>
    Positioned.fill(child: IgnorePointer(child: CursorPaint(id)));

class CursorPaint extends StatelessWidget {
  late final String id;
  CursorPaint(this.id);

  @override
  Widget build(BuildContext context) {
    final m = Provider.of<CursorModel>(context);
    final c = Provider.of<CanvasModel>(context);
    final ffiModel = Provider.of<FfiModel>(context);
    final s = c.scale;
    double hotx = m.hotx;
    double hoty = m.hoty;
    var image = m.image;
    if (image == null) {
      if (preDefaultCursor.image != null) {
        image = preDefaultCursor.image;
        hotx = preDefaultCursor.image!.width / 2;
        hoty = preDefaultCursor.image!.height / 2;
      }
    }
    if (preForbiddenCursor.image != null &&
        !ffiModel.viewOnly &&
        !ffiModel.keyboard &&
        !ShowRemoteCursorState.find(id).value) {
      image = preForbiddenCursor.image;
      hotx = preForbiddenCursor.image!.width / 2;
      hoty = preForbiddenCursor.image!.height / 2;
    }
    if (image == null) {
      return Offstage();
    }

    final minSize = 12.0;
    double mins =
        minSize / (image.width > image.height ? image.width : image.height);
    double factor = 1.0;
    if (s < mins) {
      factor = s / mins;
    }
    final s2 = s < mins ? mins : s;
    final adjust = c.getAdjustY();
    return CustomPaint(
      painter: ImagePainter(
        image: image,
        x: (m.x - hotx) * factor + c.x / s2,
        y: (m.y - hoty) * factor + (c.y + adjust) / s2,
        scale: s2,
      ),
    );
  }
}

Widget _mobileRemoteMenuDialog({
  required BuildContext dialogContext,
  required String title,
  required VoidCallback onClose,
  required Widget child,
  required bool scrollable,
}) {
  if (useMobileModalDesign) {
    return MobileMenuSheet(
      title: Text(title),
      onClose: onClose,
      scrollable: scrollable,
      child: child,
    );
  }
  return CustomAlertDialog(
    scrollable: scrollable,
    contentBoxConstraints: BoxConstraints(
      maxWidth: 500,
      maxHeight: MediaQuery.sizeOf(dialogContext).height * 0.9,
    ),
    content: child,
  );
}

void showOptions(
  BuildContext context,
  String id,
  OverlayDialogManager dialogManager, {
  required MobileRemoteSettingsRepository settingsRepository,
  required MobileRemoteToolbarTransparencySettings toolbarTransparencySettings,
  required ValueChanged<MobileRemoteToolbarTransparencySettings>
  onToolbarTransparencySettingsChanged,
  required bool showMonitorsInToolbar,
  required ValueChanged<bool> onShowMonitorsInToolbarChanged,
  required bool hideToolbarWithKeyboard,
  required ValueChanged<bool> onHideToolbarWithKeyboardChanged,
  required MobileCursorInertiaSettings cursorInertiaSettings,
  required ValueChanged<MobileCursorInertiaSettings>
  onCursorInertiaSettingsChanged,
}) async {
  final menuEpoch = gFFI.screenViewAuthority.epoch;
  var displays = <Widget>[];
  final pi = gFFI.ffiModel.pi;
  final image = gFFI.ffiModel.getConnectionImageText();
  if (image != null) {
    displays.add(Padding(padding: const EdgeInsets.only(top: 8), child: image));
  }
  if (pi.displays.length > 1 && pi.currentDisplay != kAllDisplayValue) {
    final cur = pi.currentDisplay;
    final monitorLabels = pi.monitorLabels;
    displays.add(
      Padding(
        padding: const EdgeInsets.only(top: 8),
        child: MobileMenuGroup(
          children: [
            for (final i in pi.monitorOrder)
              MobileMenuRow(
                title: Text(monitorLabels[i]),
                selected: i == cur,
                trailing: mobileRemoteChoiceAffordance(
                  context,
                  selected: i == cur,
                ),
                onTap: () {
                  if (i == cur) return;
                  openMonitorInTheSameTab(i, gFFI, pi);
                  gFFI.dialogManager.dismissAll();
                },
              ),
          ],
        ),
      ),
    );
  }

  final selectedViewMode = gFFI.canvasModel.mobileViewScaleMode;
  final viewStyleRadios = <TRadioMenu<String>>[
    for (final mode in MobileRemoteViewScaleMode.values)
      TRadioMenu<String>(
        child: Text(translate(mode.label)),
        value: mode.value,
        groupValue: selectedViewMode.value,
        onChanged: (_) => gFFI.canvasModel.applyMobileViewScaleMode(mode),
      ),
  ];
  final selectedScrollStyle = normalizeMobileRemoteScrollStyle(
    await bind.sessionGetScrollStyle(sessionId: gFFI.sessionId) ?? '',
  );
  var activeEdgeThickness = gFFI.canvasModel.edgeScrollEdgeThickness.toDouble();
  final scrollStyleRadios = <TRadioMenu<String>>[
    for (final entry in <(String, String)>[
      (kRemoteScrollStyleAuto, 'ScrollAuto'),
      (kRemoteScrollStyleEdge, 'ScrollEdge'),
      (kRemoteScrollStyleEdgeAcceleration, 'ScrollEdgeAcceleration'),
    ])
      TRadioMenu<String>(
        child: Text(translate(entry.$2)),
        value: entry.$1,
        groupValue: selectedScrollStyle,
        onChanged: (value) async {
          if (value == null) return;
          await bind.sessionSetScrollStyle(
            sessionId: gFFI.sessionId,
            value: value,
          );
          await gFFI.canvasModel.updateScrollStyle();
        },
      ),
  ];
  var activeShowMonitorsInToolbar = showMonitorsInToolbar;
  var activeHideToolbarWithKeyboard = hideToolbarWithKeyboard;
  var activeToolbarTransparencySettings = toolbarTransparencySettings;
  var activeQualityMonitorFadeSettings = qualityMonitorSettings.read();

  Future<void> persistQualityMonitorFadeSettings(
    QualityMonitorFadeSettings settings,
  ) => qualityMonitorSettings.write(settings);

  var activeCursorInertiaSettings = cursorInertiaSettings;
  List<TRadioMenu<String>> imageQualityRadios = await toolbarImageQuality(
    context,
    id,
    gFFI,
    openCustomDialog: false,
  );
  List<TRadioMenu<String>> captureBackendRadios = await toolbarCaptureBackend(
    gFFI,
  );
  List<TRadioMenu<String>> qualityMonitorRadios =
      await toolbarQualityMonitorPosition(gFFI);
  List<TRadioMenu<String>> qualityMonitorDetailsRadios =
      await toolbarQualityMonitorDetails(gFFI);
  List<TRadioMenu<String>> clipboardRadios = await toolbarClipboardDirection(
    gFFI,
  );
  List<TToggleMenu> cursorToggles = await toolbarCursor(context, id, gFFI);
  List<TToggleMenu> displayToggles = await toolbarDisplayToggle(
    context,
    id,
    gFFI,
  );
  if (isAndroid && bind.mainHasGpuTextureRender()) {
    displayToggles.add(
      TToggleMenu(
        value: gFFI.imageModel.useTextureRender,
        onChanged: (value) async {
          if (value == null) return;
          await settingsRepository.storeTextureRender(value);
        },
        child: Text(translate('Use texture rendering')),
      ),
    );
  }

  List<TToggleMenu> privacyModeList = [];
  // privacy mode
  final privacyModeState = PrivacyModeState.find(id);
  if (gFFI.ffiModel.keyboard && gFFI.ffiModel.pi.features.privacyMode) {
    privacyModeList = toolbarPrivacyMode(privacyModeState, context, id, gFFI);
    if (privacyModeList.length == 1) {
      displayToggles.add(privacyModeList[0]);
    }
  }

  if (!context.mounted || !gFFI.screenViewAuthority.accepts(menuEpoch)) return;

  dialogManager
      .show(
        (setState, close, context) {
          MobileRemoteRadioSection radioSection(
            String sectionId,
            List<TRadioMenu<String>> source, {
            Widget? heading,
            String? submenuId,
            bool honorEnabled = false,
            Widget Function(String value)? selectionDetailsBuilder,
          }) {
            return MobileRemoteRadioSection(
              id: sectionId,
              value: source.isEmpty ? '' : source.first.groupValue,
              heading: heading,
              submenuId: submenuId,
              selectionDetailsBuilder: selectionDetailsBuilder,
              items: [
                for (final item in source)
                  MobileRemoteRadioItem(
                    value: item.value,
                    child: item.child,
                    onChanged: item.onChanged,
                    commitSelection: !honorEnabled || item.enabled,
                  ),
              ],
            );
          }

          final resolution = getResolutionMenu(gFFI, id);
          final virtualDisplayMenu = getVirtualDisplayMenu(gFFI, id);
          return _mobileRemoteMenuDialog(
            dialogContext: context,
            title: translate('Display and session options'),
            onClose: close,
            scrollable: false,
            child: MobileRemoteOptionsContent(
              showTitle: !useMobileModalDesign,
              header: [
                ...displays,
                if (pi.displays.length > 1)
                  mobileRemoteToggleTile(
                    key: const Key('mobile-remote-show-monitors-toolbar'),
                    value: activeShowMonitorsInToolbar,
                    title: Text(translate('show_monitors_tip')),
                    onChanged: (value) async {
                      if (value == null) return;
                      setState(() => activeShowMonitorsInToolbar = value);
                      await remoteDisplaySettings.write(
                        RemoteDisplaySettingsRegistry.showMonitorsToolbar,
                        value,
                      );
                      onShowMonitorsInToolbarChanged(value);
                    },
                  ),
              ],
              radioSections: [
                radioSection(
                  'view-style',
                  viewStyleRadios,
                  heading: Text(translate('Scale')),
                ),
                radioSection(
                  'scroll-style',
                  scrollStyleRadios,
                  heading: Text(translate('Screen scrolling')),
                  selectionDetailsBuilder: (value) {
                    final usesEdgeThickness =
                        value == kRemoteScrollStyleEdge ||
                        value == kRemoteScrollStyleEdgeAcceleration;
                    return Column(
                      mainAxisSize: MainAxisSize.min,
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        if (usesEdgeThickness)
                          EdgeThicknessControl(
                            key: const Key('mobile-remote-edge-thickness'),
                            value: activeEdgeThickness,
                            onChanged: (value) {
                              final thickness = value.round();
                              activeEdgeThickness = thickness.toDouble();
                              gFFI.canvasModel.updateEdgeScrollEdgeThickness(
                                thickness,
                              );
                              unawaited(
                                bind.sessionSetEdgeScrollEdgeThickness(
                                  sessionId: gFFI.sessionId,
                                  value: thickness,
                                ),
                              );
                            },
                          ),
                        const SizedBox(height: 8),
                        Text(translate('Cursor inertia time')),
                        MobileCursorInertiaControl(
                          key: const Key('mobile-remote-cursor-inertia'),
                          durationMs: activeCursorInertiaSettings.durationMs,
                          onChanged: (durationMs) {
                            activeCursorInertiaSettings =
                                activeCursorInertiaSettings.copyWith(
                                  durationMs: durationMs,
                                );
                            onCursorInertiaSettingsChanged(
                              activeCursorInertiaSettings,
                            );
                          },
                          onChangeEnd: (durationMs) {
                            unawaited(
                              settingsRepository.storeCursorInertia(
                                durationMs,
                              ),
                            );
                          },
                        ),
                      ],
                    );
                  },
                ),
                MobileRemoteRadioSection(
                  id: 'overlay-appearance',
                  value: '',
                  items: const [],
                  heading: Text(translate('Overlay appearance')),
                  content: MobileOverlayAppearanceControls(
                    toolbarTitle: translate('Toolbar'),
                    toolbarOpacityLabel: translate('Opacity under cursor'),
                    qualityMonitorTitle: translate('Quality monitor'),
                    inactiveOpacityLabel: translate('Inactive opacity'),
                    fadeDelayLabel: translate('Fade delay'),
                    fadeDurationLabel: translate('Fade duration'),
                    toolbarSettings: activeToolbarTransparencySettings,
                    qualityMonitorSettings: activeQualityMonitorFadeSettings,
                    toolbarEnabled: !isOptionFixed(
                      kOptionMobileRemoteToolbarOverlapOpacityPercent,
                    ),
                    hideToolbarWithKeyboardLabel: translate(
                      'Hide toolbar when keyboard is shown',
                    ),
                    hideToolbarWithKeyboard: activeHideToolbarWithKeyboard,
                    hideToolbarWithKeyboardEnabled: !isOptionFixed(
                      kOptionMobileRemoteToolbarHideWithKeyboard,
                    ),
                    onHideToolbarWithKeyboardChanged: (value) {
                      activeHideToolbarWithKeyboard = value;
                      onHideToolbarWithKeyboardChanged(value);
                      unawaited(
                        mobileRemoteDefaults.write(
                          MobileRemoteSettingsRegistry.hideToolbarWithKeyboard,
                          value,
                        ),
                      );
                    },
                    qualityMonitorOpacityEnabled: !isOptionFixed(
                      kOptionQualityMonitorInactiveOpacityPercent,
                    ),
                    qualityMonitorDelayEnabled: !isOptionFixed(
                      kOptionQualityMonitorDimDelayMs,
                    ),
                    qualityMonitorDurationEnabled: !isOptionFixed(
                      kOptionQualityMonitorDimDurationMs,
                    ),
                    onToolbarChanged: (settings) {
                      activeToolbarTransparencySettings = settings;
                      onToolbarTransparencySettingsChanged(settings);
                    },
                    onToolbarChangeEnd: (settings) {
                      activeToolbarTransparencySettings = settings;
                      onToolbarTransparencySettingsChanged(settings);
                      unawaited(
                        settingsRepository.storeToolbarOverlap(
                          settings.overlapOpacityPercent,
                        ),
                      );
                    },
                    onQualityMonitorChanged: (settings) {
                      activeQualityMonitorFadeSettings = settings;
                    },
                    onQualityMonitorChangeEnd: (settings) {
                      activeQualityMonitorFadeSettings = settings;
                      unawaited(persistQualityMonitorFadeSettings(settings));
                    },
                  ),
                ),
                radioSection(
                  'image-quality',
                  imageQualityRadios,
                  heading: Text(translate('Image Quality')),
                  selectionDetailsBuilder: (value) =>
                      value == kRemoteImageQualityCustom
                      ? MobileCustomImageQualityControls(
                          key: const ValueKey('mobile-custom-image-quality'),
                          peerId: id,
                          ffi: gFFI,
                        )
                      : const SizedBox.shrink(),
                ),
                MobileRemoteRadioSection(
                  id: 'codec',
                  value: '',
                  items: const [],
                  heading: Text(translate('Decoder')),
                  content: SessionDecoderMenuBuilder(
                    key: ValueKey('codec-capabilities-${gFFI.sessionId}'),
                    id: id,
                    ffi: gFFI,
                    builder: (context, codecRadios) =>
                        DecoderRadioList(radios: codecRadios),
                  ),
                ),
                radioSection(
                  'capture-backend',
                  captureBackendRadios,
                  heading: Text(translate('Capture')),
                ),
                radioSection(
                  'quality-monitor',
                  qualityMonitorRadios,
                  heading: Text(translate('Quality monitor')),
                  submenuId: 'quality-monitor',
                ),
                radioSection(
                  'quality-monitor-details',
                  qualityMonitorDetailsRadios,
                  heading: Text(translate('Quality monitor details')),
                  submenuId: 'quality-monitor',
                ),
                radioSection(
                  'clipboard',
                  clipboardRadios,
                  heading: Text(translate('Clipboard')),
                ),
              ],
              actions: [
                if (resolution != null)
                  MobileRemoteActionItem(
                    child: resolution.child,
                    onPressed: () {
                      close();
                      resolution.onPressed?.call();
                    },
                  ),
                if (virtualDisplayMenu != null)
                  MobileRemoteActionItem(
                    child: virtualDisplayMenu.child,
                    onPressed: () {
                      close();
                      virtualDisplayMenu.onPressed?.call();
                    },
                  ),
              ],
              toggles: [
                for (var i = 0; i < cursorToggles.length; i++)
                  MobileRemoteToggleItem(
                    id: 'cursor-$i',
                    value: cursorToggles[i].value,
                    child: cursorToggles[i].child,
                    onChanged: cursorToggles[i].onChanged,
                  ),
                for (var i = 0; i < displayToggles.length; i++)
                  MobileRemoteToggleItem(
                    id: 'display-$i',
                    value: displayToggles[i].value,
                    child: displayToggles[i].child,
                    onChanged: displayToggles[i].onChanged,
                    dividerBefore: i == 0 && cursorToggles.isNotEmpty,
                  ),
              ],
              footer: [
                if (privacyModeList.length > 1)
                  MobileMenuRow(
                    title: Text(translate('Privacy mode')),
                    trailing: const Icon(Icons.chevron_right),
                    onTap: () => setPrivacyModeDialog(
                      dialogManager,
                      privacyModeList,
                      privacyModeState,
                    ),
                  ),
              ],
            ),
          );
        },
        clickMaskDismiss: true,
        backDismiss: true,
      )
      .then((value) {
        _disableAndroidSoftKeyboard();
      });
}

Widget _mobileVirtualDisplayMenuContent(
  FFI ffi,
  String id,
  VoidCallback close,
) {
  final pi = ffi.ffiModel.pi;
  final privacyModeState = PrivacyModeState.find(id);
  bool canChange() => privacyModeState.isEmpty;

  if (pi.isRustDeskIdd) {
    return MobileMenuGroup(
      children: [
        for (var index = 0; index < kMaxVirtualDisplayCount; index++)
          Obx(() {
            final value = pi.RustDeskVirtualDisplays.contains(index + 1);
            final onChanged = canChange()
                ? (bool? next) {
                    if (next == null) return;
                    bind.sessionToggleVirtualDisplay(
                      sessionId: ffi.sessionId,
                      index: index + 1,
                      on: next,
                    );
                    close();
                  }
                : null;
            return mobileRemoteToggleTile(
              value: value,
              onChanged: onChanged,
              title: Text('${translate('Virtual display')} ${index + 1}'),
            );
          }),
        Obx(
          () => MobileMenuRow(
            title: Text(translate('Plug out all')),
            enabled: canChange(),
            destructive: true,
            onTap: canChange()
                ? () {
                    bind.sessionToggleVirtualDisplay(
                      sessionId: ffi.sessionId,
                      index: kAllVirtualDisplay,
                      on: false,
                    );
                    close();
                  }
                : null,
          ),
        ),
      ],
    );
  }

  if (pi.isAmyuniIdd) {
    return Obx(() {
      final count = pi.amyuniVirtualDisplayCount;
      final canRemove = canChange() && count > 0;
      final canAdd = canChange() && count < 4;
      return MobileMenuGroup(
        children: [
          MobileMenuRow(
            title: Text('${translate('Virtual display')}: $count'),
            trailing: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                IconButton(
                  tooltip: translate('Remove'),
                  onPressed: canRemove
                      ? () {
                          bind.sessionToggleVirtualDisplay(
                            sessionId: ffi.sessionId,
                            index: 0,
                            on: false,
                          );
                          close();
                        }
                      : null,
                  icon: const Icon(Icons.remove),
                ),
                IconButton(
                  tooltip: translate('Add'),
                  onPressed: canAdd
                      ? () {
                          bind.sessionToggleVirtualDisplay(
                            sessionId: ffi.sessionId,
                            index: 0,
                            on: true,
                          );
                          close();
                        }
                      : null,
                  icon: const Icon(Icons.add),
                ),
              ],
            ),
          ),
          MobileMenuRow(
            title: Text(translate('Plug out all')),
            enabled: canRemove,
            destructive: true,
            onTap: canRemove
                ? () {
                    bind.sessionToggleVirtualDisplay(
                      sessionId: ffi.sessionId,
                      index: kAllVirtualDisplay,
                      on: false,
                    );
                    close();
                  }
                : null,
          ),
        ],
      );
    });
  }

  return const SizedBox.shrink();
}

TTextMenu? getVirtualDisplayMenu(FFI ffi, String id) {
  if (!showVirtualDisplayMenu(ffi)) {
    return null;
  }
  return TTextMenu(
    child: Text(translate("Virtual display")),
    onPressed: () {
      ffi.dialogManager
          .show(
            (setState, close, context) {
              if (useMobileModalDesign) {
                return Align(
                  alignment: Alignment.bottomCenter,
                  child: MobileMenuSheet(
                    title: Text(translate('Virtual display')),
                    onClose: close,
                    child: _mobileVirtualDisplayMenuContent(ffi, id, close),
                  ),
                );
              }
              final children = getVirtualDisplayMenuChildren(ffi, id, close);
              return CustomAlertDialog(
                title: Text(translate('Virtual display')),
                content: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: children,
                ),
              );
            },
            clickMaskDismiss: true,
            backDismiss: true,
          )
          .then((value) {
            _disableAndroidSoftKeyboard();
          });
    },
  );
}

TTextMenu? getResolutionMenu(FFI ffi, String id) {
  final ffiModel = ffi.ffiModel;
  final pi = ffiModel.pi;
  final resolutions = pi.resolutions;
  final display = pi.tryGetDisplayIfNotAllDisplay(display: pi.currentDisplay);

  final visible =
      ffiModel.keyboard && (resolutions.length > 1) && display != null;
  if (!visible) return null;

  return TTextMenu(
    child: Text(translate("Resolution")),
    onPressed: () {
      ffi.dialogManager
          .show(
            (setState, close, context) {
              final children = resolutions
                  .map(
                    (e) => getRadio<String>(
                      Text('${e.width}x${e.height}'),
                      '${e.width}x${e.height}',
                      '${display.width}x${display.height}',
                      (value) {
                        close();
                        bind.sessionChangeResolution(
                          sessionId: ffi.sessionId,
                          display: pi.currentDisplay,
                          width: e.width,
                          height: e.height,
                        );
                      },
                    ),
                  )
                  .toList();
              if (useMobileModalDesign) {
                return Align(
                  alignment: Alignment.bottomCenter,
                  child: MobileMenuSheet(
                    title: Text(translate('Resolution')),
                    onClose: close,
                    child: MobileMenuGroup(
                      children: [
                        for (final resolution in resolutions)
                          MobileMenuRow(
                            title: Text(
                              '${resolution.width}x${resolution.height}',
                            ),
                            selected:
                                '${resolution.width}x${resolution.height}' ==
                                '${display.width}x${display.height}',
                            trailing: mobileRemoteChoiceAffordance(
                              context,
                              selected:
                                  '${resolution.width}x${resolution.height}' ==
                                  '${display.width}x${display.height}',
                            ),
                            onTap: () {
                              close();
                              bind.sessionChangeResolution(
                                sessionId: ffi.sessionId,
                                display: pi.currentDisplay,
                                width: resolution.width,
                                height: resolution.height,
                              );
                            },
                          ),
                      ],
                    ),
                  ),
                );
              }
              return CustomAlertDialog(
                title: Text(translate('Resolution')),
                content: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: children,
                ),
              );
            },
            clickMaskDismiss: true,
            backDismiss: true,
          )
          .then((value) {
            _disableAndroidSoftKeyboard();
          });
    },
  );
}

void sendPrompt(bool isMac, String key) {
  gFFI.inputModel.inputKeyWithTemporaryMobileModifier(
    key,
    isMac ? MobileModifierKey.command : MobileModifierKey.ctrl,
  );
}

class FABLocation extends FloatingActionButtonLocation {
  FloatingActionButtonLocation location;
  double offsetX;
  double offsetY;
  FABLocation(this.location, this.offsetX, this.offsetY);

  @override
  Offset getOffset(ScaffoldPrelayoutGeometry scaffoldGeometry) {
    final offset = location.getOffset(scaffoldGeometry);
    return Offset(offset.dx + offsetX, offset.dy + offsetY);
  }
}
