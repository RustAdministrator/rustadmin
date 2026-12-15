import 'dart:async';
import 'dart:convert';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/main.dart';
import 'package:flutter_hbb/mobile/pages/settings_page.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_hbb/models/chat_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';
import 'package:window_manager/window_manager.dart';

import '../common.dart';
import '../common/formatter/id_formatter.dart';
import '../desktop/pages/server_page.dart' as desktop;
import '../desktop/widgets/tabbar_widget.dart';
import '../mobile/pages/server_page.dart';
import 'model.dart';
import 'session_event.dart';

const kLoginDialogTag = "LOGIN";

const kUseTemporaryPassword = "use-temporary-password";
const kUsePermanentPassword = "use-permanent-password";
const kUseBothPasswords = "use-both-passwords";

/// How long the service keeps a permission request open; the prompt is dropped
/// at the same time so that a stale answer is never offered.
const Duration kPermissionRequestExpiry = Duration(seconds: 120);

class PermissionRequestPrompt {
  const PermissionRequestPrompt({
    required this.client,
    required this.requestId,
    required this.name,
    required this.enabled,
    required this.title,
    required this.risk,
  });

  final Client client;
  final String requestId;
  final String name;
  final bool enabled;
  final String title;
  final String risk;

  bool matches(PermissionRequestPrompt other) =>
      client.id == other.client.id && requestId == other.requestId;
}

/// What tapping "Screen Capture" on the Android host page does.
enum ScreenCaptureTap { requestCapture, scamWarning, toggleService }

/// The service can run without the screen capture (stopped from the status bar, ended by the
/// system, or started at boot and not agreed to yet). Then the row asks for the capture
/// again; before, it offered to stop the whole service, whose button was hidden.
ScreenCaptureTap screenCaptureTap({
  required bool isStart,
  required bool mediaOk,
  required bool scamWarning,
}) {
  if (isStart && !mediaOk) return ScreenCaptureTap.requestCapture;
  if (!mediaOk && scamWarning) return ScreenCaptureTap.scamWarning;
  return ScreenCaptureTap.toggleService;
}

/// "Stop service" follows the service, not the screen capture.
bool showStopService({required bool isStart, required bool hideStopService}) =>
    isStart && !hideStopService;

class ServerModel with ChangeNotifier {
  bool _isStart = false; // Android MainService status
  bool _mediaOk = false;
  bool _inputOk = false;
  bool _audioOk = false;
  bool _fileOk = false;
  bool _clipboardOk = false;
  bool _showElevation = false;
  bool hideCm = false;
  bool? _focusIncomingConnectionWindow;
  bool _savingIncomingConnectionFocus = false;
  int _connectStatus = 0; // Rendezvous Server status
  String _verificationMethod = "";
  String _temporaryPasswordLength = "";
  bool _allowNumericOneTimePassword = false;
  String _approveMode = "";
  int _zeroClientLengthCounter = 0;

  late String _emptyIdShow;
  late final IDTextEditingController _serverId;
  final _serverPasswd =
      TextEditingController(text: translate("Generating ..."));

  final tabController = DesktopTabController(tabType: DesktopTabType.cm);

  final List<Client> _clients = [];
  final List<PermissionRequestPrompt> _permissionRequests = [];
  final Map<String, Timer> _permissionRequestTimers = {};
  bool? _permissionRequestPreviousAlwaysOnTop;

  Timer? cmHiddenTimer;
  Timer? _statusPollTimer;
  bool _statusPollRunning = false;
  bool _statusPollPending = false;

  final _wakelockKey = UniqueKey();

  bool get isStart => _isStart;

  bool get mediaOk => _mediaOk;

  bool get inputOk => _inputOk;

  bool get audioOk => _audioOk;

  bool get fileOk => _fileOk;

  bool get clipboardOk => _clipboardOk;

  bool get showElevation => _showElevation;

  bool get focusIncomingConnectionWindow =>
      _focusIncomingConnectionWindow ?? focusIncomingConnectionWindowDefault();

  bool get savingIncomingConnectionFocus => _savingIncomingConnectionFocus;

  Future<void> setFocusIncomingConnectionWindow(bool value) async {
    if (_savingIncomingConnectionFocus) return;
    final previous = focusIncomingConnectionWindow;
    _focusIncomingConnectionWindow = value;
    _savingIncomingConnectionFocus = true;
    notifyListeners();
    try {
      await mainSetLocalBoolOption(kOptionFocusIncomingConnectionWindow, value);
    } catch (_) {
      _focusIncomingConnectionWindow = previous;
      rethrow;
    } finally {
      _savingIncomingConnectionFocus = false;
      notifyListeners();
    }
    if (desktopType == DesktopType.cm && !value) {
      await prepareInactiveCmWindow();
    }
  }

  int get connectStatus => _connectStatus;

  String get verificationMethod {
    final index = [
      kUseTemporaryPassword,
      kUsePermanentPassword,
      kUseBothPasswords
    ].indexOf(_verificationMethod);
    if (index < 0) {
      return kUseBothPasswords;
    }
    return _verificationMethod;
  }

  String get approveMode => _approveMode;

  setVerificationMethod(String method) async {
    await bind.mainSetOption(key: kOptionVerificationMethod, value: method);
    /*
    if (method != kUsePermanentPassword) {
      await bind.mainSetOption(
          key: 'allow-hide-cm', value: bool2option('allow-hide-cm', false));
    }
    */
  }

  String get temporaryPasswordLength {
    final lengthIndex = ["6", "8", "10"].indexOf(_temporaryPasswordLength);
    if (lengthIndex < 0) {
      return "6";
    }
    return _temporaryPasswordLength;
  }

  setTemporaryPasswordLength(String length) async {
    await bind.mainSetOption(key: "temporary-password-length", value: length);
    if (_temporaryPasswordLength != length) {
      await bind.mainUpdateTemporaryPassword();
    }
  }

  setApproveMode(String mode) async {
    await bind.mainSetOption(key: kOptionApproveMode, value: mode);
    /*
    if (mode != 'password') {
      await bind.mainSetOption(
          key: 'allow-hide-cm', value: bool2option('allow-hide-cm', false));
    }
    */
  }

  bool get allowNumericOneTimePassword => _allowNumericOneTimePassword;
  switchAllowNumericOneTimePassword() async {
    await mainSetBoolOption(
        kOptionAllowNumericOneTimePassword, !_allowNumericOneTimePassword);
    await bind.mainUpdateTemporaryPassword();
  }

  TextEditingController get serverId => _serverId;

  TextEditingController get serverPasswd => _serverPasswd;

  List<Client> get clients => _clients;

  PermissionRequestPrompt? get permissionRequest =>
      _permissionRequests.firstOrNull;

  final controller = ScrollController();

  WeakReference<FFI> parent;

  ServerModel(this.parent) {
    _emptyIdShow = translate("Generating ...");
    _serverId = IDTextEditingController(text: _emptyIdShow);

    /*
    // initital _hideCm at startup
    final verificationMethod =
        bind.mainGetOptionSync(key: kOptionVerificationMethod);
    final approveMode = bind.mainGetOptionSync(key: kOptionApproveMode);
    _hideCm = option2bool(
        'allow-hide-cm', bind.mainGetOptionSync(key: 'allow-hide-cm'));
    if (!(approveMode == 'password' &&
        verificationMethod == kUsePermanentPassword)) {
      _hideCm = false;
    }
    */

    timerCallback() async {
      final connectionStatus =
          jsonDecode(await bind.mainGetConnectStatus()) as Map<String, dynamic>;
      final statusNum = connectionStatus['status_num'] as int;
      if (statusNum != _connectStatus) {
        _connectStatus = statusNum;
        notifyListeners();
      }

      if (desktopType == DesktopType.cm) {
        final res = await bind.cmCheckClientsLength(length: _clients.length);
        if (res != null) {
          debugPrint("clients not match!");
          updateClientState(res);
        } else {
          if (_clients.isEmpty) {
            hideCmWindow();
            if (_zeroClientLengthCounter++ == 12) {
              // 6 second
              windowManager.close();
            }
          } else {
            _zeroClientLengthCounter = 0;
            if (!hideCm) showCmWindow();
          }
        }
      }

      await updatePasswordModel();
    }

    if (!isTest) {
      Future.delayed(Duration.zero, () => _runStatusPoll(timerCallback));
      _statusPollTimer = Timer.periodic(
        const Duration(milliseconds: 500),
        (_) => _runStatusPoll(timerCallback),
      );
    }

    // Initial keyboard status is off on mobile
    if (isMobile) {
      bind.mainSetOption(key: kOptionEnableKeyboard, value: 'N');
    }
  }

  /// 1. check android permission
  /// 2. check config
  /// audio true by default (if permission on) (false default < Android 10)
  /// file true by default (if permission on)
  checkAndroidPermission() async {
    // audio
    if (androidVersion < 30 ||
        !await AndroidPermissionManager.check(kRecordAudio)) {
      _audioOk = false;
      bind.mainSetOption(key: kOptionEnableAudio, value: "N");
    } else {
      final audioOption = await bind.mainGetOption(key: kOptionEnableAudio);
      _audioOk = audioOption != 'N';
    }

    // file
    if (!await AndroidPermissionManager.check(kManageExternalStorage)) {
      _fileOk = false;
      bind.mainSetOption(key: kOptionEnableFileTransfer, value: "N");
    } else {
      final fileOption =
          await bind.mainGetOption(key: kOptionEnableFileTransfer);
      _fileOk = fileOption != 'N';
    }

    // clipboard
    final clipOption = await bind.mainGetOption(key: kOptionEnableClipboard);
    _clipboardOk = clipOption != 'N';

    notifyListeners();
  }

  updatePasswordModel() async {
    var update = false;
    final temporaryPassword = await bind.mainGetTemporaryPassword();
    final verificationMethod =
        await bind.mainGetOption(key: kOptionVerificationMethod);
    final temporaryPasswordLength =
        await bind.mainGetOption(key: "temporary-password-length");
    final approveMode = await bind.mainGetOption(key: kOptionApproveMode);
    final numericOneTimePassword =
        await mainGetBoolOption(kOptionAllowNumericOneTimePassword);
    /*
    var hideCm = option2bool(
        'allow-hide-cm', await bind.mainGetOption(key: 'allow-hide-cm'));
    if (!(approveMode == 'password' &&
        verificationMethod == kUsePermanentPassword)) {
      hideCm = false;
    }
    */
    if (_approveMode != approveMode) {
      _approveMode = approveMode;
      update = true;
    }
    var stopped = await mainGetBoolOption(kOptionStopService);
    final oldPwdText = _serverPasswd.text;
    if (stopped ||
        verificationMethod == kUsePermanentPassword ||
        _approveMode == 'click') {
      _serverPasswd.text = '-';
    } else {
      if (_serverPasswd.text != temporaryPassword &&
          temporaryPassword.isNotEmpty) {
        _serverPasswd.text = temporaryPassword;
      }
    }
    if (oldPwdText != _serverPasswd.text) {
      update = true;
    }
    if (_verificationMethod != verificationMethod) {
      _verificationMethod = verificationMethod;
      update = true;
    }
    if (_temporaryPasswordLength != temporaryPasswordLength) {
      // Polling must not rotate the displayed one-time password.
      _temporaryPasswordLength = temporaryPasswordLength;
      update = true;
    }
    if (_allowNumericOneTimePassword != numericOneTimePassword) {
      _allowNumericOneTimePassword = numericOneTimePassword;
      update = true;
    }
    /*
    if (_hideCm != hideCm) {
      _hideCm = hideCm;
      if (desktopType == DesktopType.cm) {
        if (hideCm) {
          await hideCmWindow();
        } else {
          await showCmWindow();
        }
      }
      update = true;
    }
    */
    if (update) {
      notifyListeners();
    }
  }

  Future<void> _runStatusPoll(Future<void> Function() timerCallback) async {
    if (_statusPollRunning) {
      _statusPollPending = true;
      return;
    }
    _statusPollRunning = true;
    try {
      do {
        _statusPollPending = false;
        if (await bind.optionSynced()) {
          await timerCallback();
        }
      } while (_statusPollPending);
    } catch (e) {
      debugPrint('ServerModel status poll failed: $e');
    } finally {
      _statusPollRunning = false;
    }
  }

  toggleAudio() async {
    if (clients.isNotEmpty) {
      await showClientsMayNotBeChangedAlert(parent.target);
    }
    if (!_audioOk && !await AndroidPermissionManager.check(kRecordAudio)) {
      final res = await AndroidPermissionManager.request(kRecordAudio);
      if (!res) {
        showToast(translate('Failed'));
        return;
      }
    }

    _audioOk = !_audioOk;
    bind.mainSetOption(
        key: kOptionEnableAudio, value: _audioOk ? defaultOptionYes : 'N');
    notifyListeners();
  }

  toggleFile() async {
    if (clients.isNotEmpty) {
      await showClientsMayNotBeChangedAlert(parent.target);
    }
    if (!_fileOk &&
        !await AndroidPermissionManager.check(kManageExternalStorage)) {
      final res =
          await AndroidPermissionManager.request(kManageExternalStorage);
      if (!res) {
        showToast(translate('Failed'));
        return;
      }
    }

    _fileOk = !_fileOk;
    bind.mainSetOption(
        key: kOptionEnableFileTransfer,
        value: _fileOk ? defaultOptionYes : 'N');
    notifyListeners();
  }

  toggleClipboard() async {
    _clipboardOk = !clipboardOk;
    bind.mainSetOption(
        key: kOptionEnableClipboard,
        value: clipboardOk ? defaultOptionYes : 'N');
    notifyListeners();
  }

  toggleInput() async {
    if (clients.isNotEmpty) {
      await showClientsMayNotBeChangedAlert(parent.target);
    }
    if (_inputOk) {
      parent.target?.invokeMethod("stop_input");
      bind.mainSetOption(key: kOptionEnableKeyboard, value: 'N');
    } else {
      if (parent.target != null) {
        /// the result of toggle-on depends on user actions in the settings page.
        /// handle result, see [ServerModel.changeStatue]
        showInputWarnAlert(parent.target!);
      }
    }
  }

  Future<bool> checkRequestNotificationPermission() async {
    debugPrint("androidVersion $androidVersion");
    if (androidVersion < 33) {
      return true;
    }
    if (await AndroidPermissionManager.check(kAndroid13Notification)) {
      debugPrint("notification permission already granted");
      return true;
    }
    var res = await AndroidPermissionManager.request(kAndroid13Notification);
    debugPrint("notification permission request result: $res");
    return res;
  }

  Future<bool> checkFloatingWindowPermission() async {
    debugPrint("androidVersion $androidVersion");
    if (androidVersion < 23) {
      return false;
    }
    if (await AndroidPermissionManager.check(kSystemAlertWindow)) {
      debugPrint("alert window permission already granted");
      return true;
    }
    var res = await AndroidPermissionManager.request(kSystemAlertWindow);
    debugPrint("alert window permission request result: $res");
    return res;
  }

  /// Toggle the screen sharing service.
  toggleService() async {
    if (_isStart) {
      final res = await parent.target?.dialogManager
          .show<bool>((setState, close, context) {
        submit() => close(true);
        return CustomAlertDialog(
          title: Row(children: [
            const Icon(Icons.warning_amber_sharp,
                color: Colors.redAccent, size: 28),
            const SizedBox(width: 10),
            Text(translate("Warning")),
          ]),
          content: Text(translate("android_stop_service_tip")),
          actions: [
            TextButton(onPressed: close, child: Text(translate("Cancel"))),
            TextButton(onPressed: submit, child: Text(translate("OK"))),
          ],
          onSubmit: submit,
          onCancel: close,
        );
      });
      if (res == true) {
        stopService();
      }
    } else {
      await checkRequestNotificationPermission();
      if (bind.mainGetLocalOption(key: kOptionDisableFloatingWindow) != 'Y') {
        await checkFloatingWindowPermission();
      }
      if (!await AndroidPermissionManager.check(kManageExternalStorage)) {
        await AndroidPermissionManager.request(kManageExternalStorage);
      }
      final res = await parent.target?.dialogManager
          .show<bool>((setState, close, context) {
        submit() => close(true);
        return CustomAlertDialog(
          title: Row(children: [
            const Icon(Icons.warning_amber_sharp,
                color: Colors.redAccent, size: 28),
            const SizedBox(width: 10),
            Text(translate("Warning")),
          ]),
          content: Text(translate("android_service_will_start_tip")),
          actions: [
            dialogButton("Cancel", onPressed: close, isOutline: true),
            dialogButton("OK", onPressed: submit),
          ],
          onSubmit: submit,
          onCancel: close,
        );
      });
      if (res == true) {
        startService();
      }
    }
  }

  /// The service runs without the screen capture: the user stopped the capture from the
  /// status bar, the system ended it, or the service started at boot and was never agreed to.
  /// Asks for the capture again; the service and its connections stay.
  Future<void> requestScreenCapture() async {
    await parent.target?.invokeMethod("init_service");
  }

  /// Start the screen sharing service.
  Future<void> startService() async {
    _isStart = true;
    notifyListeners();
    parent.target?.ffiModel.updateEventListener(parent.target!.sessionId, "");
    await parent.target?.invokeMethod("init_service");
    // ugly is here, because for desktop, below is useless
    await bind.mainStartService();
    updateClientState();
    if (isAndroid) {
      androidUpdatekeepScreenOn();
    }
  }

  /// Stop the screen sharing service.
  Future<void> stopService() async {
    _isStart = false;
    closeAll();
    await parent.target?.invokeMethod("stop_service");
    await bind.mainStopService();
    notifyListeners();
    // for androidUpdatekeepScreenOn only
    WakelockManager.disable(_wakelockKey);
  }

  fetchID() async {
    final id = await bind.mainGetMyId();
    if (id != _serverId.id) {
      _serverId.id = id;
      notifyListeners();
    }
  }

  changeStatue(String name, bool value) {
    debugPrint("changeStatue value $value");
    switch (name) {
      case "media":
        _mediaOk = value;
        if (value && !_isStart) {
          startService();
        }
        break;
      case "input":
        if (_inputOk != value) {
          bind.mainSetOption(
              key: kOptionEnableKeyboard,
              value: value ? defaultOptionYes : 'N');
        }
        _inputOk = value;
        break;
      default:
        return;
    }
    notifyListeners();
  }

  // force
  updateClientState([String? json]) async {
    if (isTest) return;
    var res = await bind.cmGetClientsState();
    List<dynamic> clientsJson;
    try {
      clientsJson = jsonDecode(res);
    } catch (e) {
      debugPrint("Failed to decode clientsJson: '$res', error $e");
      return;
    }

    final oldClientLenght = _clients.length;
    _clients.clear();
    tabController.state.value.tabs.clear();

    for (var clientJson in clientsJson) {
      try {
        final client = Client.fromJson(clientJson);
        _clients.add(client);
        _addTab(client);
      } catch (e) {
        debugPrint("Failed to decode clientJson '$clientJson', error $e");
      }
    }
    if (desktopType == DesktopType.cm) {
      if (_clients.isEmpty) {
        hideCmWindow();
      } else if (!hideCm) {
        showCmWindow();
      }
    }
    _prunePermissionRequests();
    if (_clients.length != oldClientLenght) {
      notifyListeners();
      if (isAndroid) androidUpdatekeepScreenOn();
    }
  }

  void addConnectionEvent(SessionClientValue value) {
    try {
      final client = Client.fromSessionValue(value);
      var activeClient = client;
      if (client.authorized) {
        parent.target?.dialogManager.dismissByTag(getLoginDialogTag(client.id));
        final index = _clients.indexWhere((c) => c.id == client.id);
        if (index < 0) {
          _clients.add(client);
        } else {
          _clients[index].updateFrom(client);
          activeClient = _clients[index];
        }
      } else {
        if (_clients.any((c) => c.id == client.id)) {
          return;
        }
        _clients.add(client);
      }
      _addTab(activeClient);
      // remove disconnected
      final index_disconnected = _clients
          .indexWhere((c) => c.disconnected && c.peerId == client.peerId);
      if (index_disconnected >= 0) {
        _clients.removeAt(index_disconnected);
        tabController.remove(index_disconnected);
      }
      if (desktopType == DesktopType.cm && !hideCm) {
        showCmWindow();
      }
      scrollToBottom();
      notifyListeners();
      if (isAndroid && !client.authorized) showLoginDialog(client);
      if (isAndroid) androidUpdatekeepScreenOn();
    } catch (e) {
      debugPrint("Failed to call loginRequest,error:$e");
    }
  }

  void updateClientPermissionEvent(ClientPermissionSessionEvent event) {
    try {
      final index =
          _clients.indexWhere((client) => client.id == event.clientId);
      if (index < 0) {
        return;
      }
      if (_clients[index].setPermission(event.name, event.enabled)) {
        notifyListeners();
      }
    } catch (e) {
      debugPrint("updateClientPermission failed: $e");
    }
  }

  void _addTab(Client client) {
    tabController.add(TabInfo(
        key: client.id.toString(),
        label: client.name,
        closable: false,
        onTap: () {},
        page: desktop.buildConnectionCard(client)));
    Future.delayed(Duration.zero, () async {
      if (!hideCm) {
        if (desktopType == DesktopType.cm) {
          await raiseCmWindowForConnection();
        } else {
          await windowOnTop(null);
        }
      }
    });
    // Only do the hidden task when on Desktop.
    if (client.authorized && isDesktop) {
      cmHiddenTimer = Timer(const Duration(seconds: 3), () {
        if (!hideCm) windowManager.minimize();
        cmHiddenTimer = null;
      });
    }
    parent.target?.chatModel
        .updateConnIdOfKey(MessageKey(client.peerId, client.id));
  }

  void showLoginDialog(Client client) {
    showClientDialog(
      client,
      client.isFileTransfer
          ? "Transfer file"
          : client.isViewCamera
              ? "View camera"
              : client.isTerminal
                  ? "Terminal"
                  : "Share screen",
      'Do you accept?',
      'android_new_connection_tip',
      () => sendLoginResponse(client, false),
      () => sendLoginResponse(client, true),
    );
  }

  handleVoiceCall(Client client, bool accept) {
    parent.target?.invokeMethod("cancel_notification", client.id);
    bind.cmHandleIncomingVoiceCall(id: client.id, accept: accept);
  }

  showVoiceCallDialog(Client client) {
    showClientDialog(
      client,
      'Voice call',
      'Do you accept?',
      'android_new_voice_call_tip',
      () => handleVoiceCall(client, false),
      () => handleVoiceCall(client, true),
    );
  }

  String _permissionRequestTitle(String name) {
    switch (name) {
      case 'clipboard':
        return 'Clipboard';
      case 'audio':
        return 'Audio';
      case 'file':
        return 'File copy and paste';
      case 'file_transfer':
        return 'File transfer';
      case 'restart':
        return 'Remote restart';
      case 'recording':
        return 'Session recording';
      case 'block_input':
        return 'Block local input';
      case 'port_forward':
        return 'TCP tunneling';
      case 'view_camera':
        return 'View camera';
      case 'terminal':
        return 'Terminal';
      case 'switch_sides':
        return 'Switch sides';
      default:
        return 'Permission';
    }
  }

  String _permissionRequestRisk(String name) {
    switch (name) {
      case 'clipboard':
        return 'The remote user can read and write clipboard data during this session.';
      case 'audio':
        return 'The remote user can receive audio from this device during this session.';
      case 'file':
        return 'The remote user can use file copy and paste during this session.';
      case 'file_transfer':
        return 'The remote user can browse, upload, download, rename, and delete files through the file-transfer tool.';
      case 'restart':
        return 'The remote user can restart this computer.';
      case 'recording':
        return 'The remote user can record the remote-support session.';
      case 'block_input':
        return 'The remote user can block the local keyboard and mouse.';
      case 'port_forward':
        return 'The remote user can create a TCP tunnel to a service on this computer or network.';
      case 'view_camera':
        return 'The remote user can view a camera connected to this device.';
      case 'terminal':
        return 'The remote user can run shell commands on this computer.';
      case 'switch_sides':
        return 'The remote user asks this computer to end the current session and open a connection back to theirs, so that you control their computer instead.';
      default:
        return 'The remote user is requesting an additional permission for this session.';
    }
  }

  void handlePermissionRequestEvent(ClientPermissionSessionEvent event) {
    if (!event.enabled) {
      return;
    }
    final client =
        _clients.firstWhereOrNull((c) => c.id == event.clientId);
    if (client == null) {
      return;
    }

    if (_permissionRequests
        .any((r) => r.client.id == client.id && r.requestId == event.requestId)) {
      return;
    }

    if (desktopType == DesktopType.cm) {
      Future.delayed(Duration.zero, _raisePermissionRequestWindow);
    }
    final prompt = PermissionRequestPrompt(
      client: client,
      requestId: event.requestId,
      name: event.name,
      enabled: event.enabled,
      title:
          '${translate('Allow')} ${translate(_permissionRequestTitle(event.name))}?',
      risk: translate(_permissionRequestRisk(event.name)),
    );
    _permissionRequests.add(prompt);
    _permissionRequestTimers[_permissionRequestKey(prompt)] =
        Timer(kPermissionRequestExpiry, () => _dropPermissionRequest(prompt));
    notifyListeners();
  }

  String _permissionRequestKey(PermissionRequestPrompt prompt) =>
      '${prompt.client.id}-${prompt.requestId}';

  /// Removes a prompt without answering it (expired, or its client is gone).
  void _dropPermissionRequest(PermissionRequestPrompt prompt) {
    _permissionRequestTimers.remove(_permissionRequestKey(prompt))?.cancel();
    final index = _permissionRequests.indexWhere((r) => r.matches(prompt));
    if (index < 0) {
      return;
    }
    _permissionRequests.removeAt(index);
    if (_permissionRequests.isEmpty) {
      _restorePermissionRequestWindowTop();
    }
    notifyListeners();
  }

  /// Drops prompts whose client has been removed or disconnected.
  void _prunePermissionRequests() {
    final stale = _permissionRequests
        .where((r) => !_clients.any((c) => c.id == r.client.id && !c.disconnected))
        .toList();
    for (final prompt in stale) {
      _dropPermissionRequest(prompt);
    }
  }

  void respondPermissionRequest(
      PermissionRequestPrompt request, bool approved) {
    final index = _permissionRequests.indexWhere((r) => r.matches(request));
    if (index < 0) {
      return;
    }
    bind.cmRespondPermissionRequest(
        connId: request.client.id,
        requestId: request.requestId,
        name: request.name,
        enabled: request.enabled,
        approved: approved);
    _permissionRequestTimers.remove(_permissionRequestKey(request))?.cancel();
    _permissionRequests.removeAt(index);
    if (_permissionRequests.isEmpty) {
      _restorePermissionRequestWindowTop();
    }
    notifyListeners();
  }

  Future<void> _raisePermissionRequestWindow() async {
    await windowOnTop(null);
    if (!isDesktop) {
      return;
    }
    try {
      _permissionRequestPreviousAlwaysOnTop ??=
          await windowManager.isAlwaysOnTop();
      if (_permissionRequestPreviousAlwaysOnTop == false) {
        await windowManager.setAlwaysOnTop(true);
      }
    } catch (e) {
      debugPrint('Failed to set permission request always-on-top: $e');
    }
  }

  Future<void> _restorePermissionRequestWindowTop() async {
    if (!isDesktop) {
      _permissionRequestPreviousAlwaysOnTop = null;
      return;
    }
    final previous = _permissionRequestPreviousAlwaysOnTop;
    _permissionRequestPreviousAlwaysOnTop = null;
    if (previous != false) {
      return;
    }
    try {
      await windowManager.setAlwaysOnTop(false);
    } catch (e) {
      debugPrint('Failed to restore permission request always-on-top: $e');
    }
  }

  showClientDialog(Client client, String title, String contentTitle,
      String content, VoidCallback onCancel, VoidCallback onSubmit) {
    parent.target?.dialogManager.show((setState, close, context) {
      cancel() {
        onCancel();
        close();
      }

      submit() {
        onSubmit();
        close();
      }

      return CustomAlertDialog(
        mobilePresentation: useMobileModalDesign,
        title:
            Row(mainAxisAlignment: MainAxisAlignment.spaceBetween, children: [
          Text(translate(title)),
          IconButton(onPressed: close, icon: const Icon(Icons.close))
        ]),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          mainAxisAlignment: MainAxisAlignment.center,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(translate(contentTitle)),
            ClientInfo(client),
            Text(
              translate(content),
              style: Theme.of(globalKey.currentContext!).textTheme.bodyMedium,
            ),
          ],
        ),
        actions: [
          dialogButton("Dismiss", onPressed: cancel, isOutline: true),
          if (approveMode != 'password')
            dialogButton("Accept", onPressed: submit),
        ],
        onSubmit: submit,
        onCancel: cancel,
      );
    }, tag: getLoginDialogTag(client.id));
  }

  scrollToBottom() {
    if (isDesktop) return;
    Future.delayed(Duration(milliseconds: 200), () {
      controller.animateTo(controller.position.maxScrollExtent,
          duration: Duration(milliseconds: 200),
          curve: Curves.fastLinearToSlowEaseIn);
    });
  }

  void sendLoginResponse(Client client, bool res) async {
    if (res) {
      bind.cmLoginRes(connId: client.id, res: res);
      if (!client.isFileTransfer && !client.isTerminal) {
        parent.target?.invokeMethod("start_capture");
      }
      parent.target?.invokeMethod("cancel_notification", client.id);
      client.authorized = true;
      notifyListeners();
    } else {
      bind.cmLoginRes(connId: client.id, res: res);
      parent.target?.invokeMethod("cancel_notification", client.id);
      final index = _clients.indexOf(client);
      tabController.remove(index);
      _clients.remove(client);
      _prunePermissionRequests();
      if (isAndroid) androidUpdatekeepScreenOn();
    }
  }

  void onClientRemoveEvent(ClientRemovedSessionEvent event) {
    try {
      final id = event.id;
      final close = event.close;
      if (_clients.any((c) => c.id == id)) {
        final index = _clients.indexWhere((client) => client.id == id);
        if (index >= 0) {
          if (close) {
            _clients.removeAt(index);
            tabController.remove(index);
          } else {
            _clients[index].disconnected = true;
          }
        }
        parent.target?.dialogManager.dismissByTag(getLoginDialogTag(id));
        parent.target?.invokeMethod("cancel_notification", id);
      }
      _prunePermissionRequests();
      if (desktopType == DesktopType.cm && _clients.isEmpty) {
        hideCmWindow();
      }
      if (isAndroid) androidUpdatekeepScreenOn();
      notifyListeners();
    } catch (e) {
      debugPrint("onClientRemove failed,error:$e");
    }
  }

  Future<void> closeAll({bool byOperator = true}) async {
    await Future.wait(_clients.map((client) => byOperator
        ? bind.cmCloseConnection(connId: client.id)
        : bind.cmCloseConnectionWindow(connId: client.id)));
    _clients.clear();
    tabController.state.value.tabs.clear();
    _prunePermissionRequests();
    if (isAndroid) androidUpdatekeepScreenOn();
  }

  void jumpTo(int id) {
    final index = _clients.indexWhere((client) => client.id == id);
    tabController.jumpTo(index);
  }

  void setShowElevation(bool show) {
    if (_showElevation != show) {
      _showElevation = show;
      notifyListeners();
    }
  }

  void updateVoiceCallStateEvent(SessionClientValue value) {
    try {
      final client = Client.fromSessionValue(value);
      final index = _clients.indexWhere((element) => element.id == client.id);
      if (index != -1) {
        _clients[index].inVoiceCall = client.inVoiceCall;
        _clients[index].incomingVoiceCall = client.incomingVoiceCall;
        if (client.incomingVoiceCall) {
          if (isAndroid) {
            showVoiceCallDialog(client);
          } else {
            // Has incoming phone call, let's set the window on top.
            Future.delayed(Duration.zero, () {
              windowOnTop(null);
            });
          }
        }
        notifyListeners();
      }
    } catch (e) {
      debugPrint("updateVoiceCallState failed: $e");
    }
  }

  void androidUpdatekeepScreenOn() async {
    if (!isAndroid) return;
    var floatingWindowDisabled =
        bind.mainGetLocalOption(key: kOptionDisableFloatingWindow) == "Y" ||
            !await AndroidPermissionManager.check(kSystemAlertWindow);
    final keepScreenOn = floatingWindowDisabled
        ? KeepScreenOn.never
        : optionToKeepScreenOn(
            bind.mainGetLocalOption(key: kOptionKeepScreenOn));
    final on = ((keepScreenOn == KeepScreenOn.serviceOn) && _isStart) ||
        (keepScreenOn == KeepScreenOn.duringControlled &&
            _clients.map((e) => !e.disconnected).isNotEmpty);
    if (on) {
      WakelockManager.enable(_wakelockKey, isServer: true);
    } else {
      WakelockManager.disable(_wakelockKey);
    }
  }

  @override
  void dispose() {
    _statusPollTimer?.cancel();
    for (final timer in _permissionRequestTimers.values) {
      timer.cancel();
    }
    _permissionRequestTimers.clear();
    super.dispose();
  }
}

class PermissionRequestOverlay extends StatefulWidget {
  const PermissionRequestOverlay({
    Key? key,
    required this.client,
    required this.title,
    required this.risk,
    required this.onDecline,
    required this.onAllow,
    this.enterAccelerator = false,
    this.armDelay = const Duration(milliseconds: 1000),
  }) : super(key: key);

  final Client client;
  final String title;
  final String risk;
  final VoidCallback onDecline;
  final VoidCallback onAllow;

  /// When true, Enter allows once the guard period has passed and the user has
  /// not moved focus with Tab. Off by default: Enter then only activates the
  /// focused button, which starts on Decline.
  final bool enterAccelerator;

  /// Allow cannot be used before this has elapsed since the prompt appeared,
  /// so a click or key press that was already on its way cannot answer it.
  final Duration armDelay;

  @override
  State<PermissionRequestOverlay> createState() =>
      _PermissionRequestOverlayState();
}

class _PermissionRequestOverlayState extends State<PermissionRequestOverlay> {
  final FocusScopeNode _scopeNode = FocusScopeNode();
  bool _tabTapped = false;
  bool _armed = false;
  Timer? _armTimer;

  @override
  void initState() {
    super.initState();
    _armTimer = Timer(widget.armDelay, () {
      if (mounted) {
        setState(() => _armed = true);
      }
    });
  }

  @override
  void dispose() {
    _armTimer?.cancel();
    _scopeNode.dispose();
    super.dispose();
  }

  KeyEventResult _handleKey(FocusNode node, RawKeyEvent key) {
    if (key.logicalKey == LogicalKeyboardKey.escape) {
      if (key is RawKeyDownEvent) {
        widget.onDecline();
      }
      return KeyEventResult.handled;
    }
    if (key.logicalKey == LogicalKeyboardKey.enter ||
        key.logicalKey == LogicalKeyboardKey.numpadEnter) {
      if (!widget.enterAccelerator || _tabTapped) {
        // The focused button handles it; focus starts on Decline.
        return KeyEventResult.ignored;
      }
      if (key is RawKeyDownEvent && _armed) {
        widget.onAllow();
      }
      return KeyEventResult.handled;
    }
    if (key.logicalKey == LogicalKeyboardKey.tab) {
      if (key is RawKeyDownEvent) {
        _scopeNode.nextFocus();
        _tabTapped = true;
      }
      return KeyEventResult.handled;
    }
    return KeyEventResult.ignored;
  }

  @override
  Widget build(BuildContext context) {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted && !_scopeNode.hasFocus) {
        _scopeNode.requestFocus();
      }
    });

    final theme = Theme.of(context);
    return FocusScope(
      node: _scopeNode,
      autofocus: true,
      onKey: _handleKey,
      child: Material(
        key: const ValueKey('permission-request-overlay'),
        color: theme.colorScheme.surface,
        child: SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(20, 18, 20, 18),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    const Icon(Icons.warning_amber_sharp,
                        color: Colors.redAccent, size: 28),
                    const SizedBox(width: 10),
                    Expanded(
                      child: Text(
                        widget.title,
                        style: theme.textTheme.titleMedium
                            ?.copyWith(fontWeight: FontWeight.w600),
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 18),
                Expanded(
                  child: SingleChildScrollView(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        ClientInfo(widget.client),
                        const Divider(height: 24),
                        Text(
                          widget.risk,
                          style: theme.textTheme.bodyMedium
                              ?.copyWith(height: 1.35),
                        ),
                      ],
                    ),
                  ),
                ),
                const SizedBox(height: 16),
                SizedBox(
                  height: 40,
                  child: Row(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      Expanded(
                        child: dialogButton('Decline',
                            onPressed: widget.onDecline,
                            isOutline: true,
                            autofocus: true),
                      ),
                      const SizedBox(width: 12),
                      Expanded(
                        child: dialogButton('Allow',
                            onPressed: _armed ? widget.onAllow : null),
                      ),
                    ],
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

enum ClientType {
  remote,
  file,
  camera,
  portForward,
  terminal,
}

class Client {
  int id = 0; // client connections inner count id
  bool authorized = false;
  bool isFileTransfer = false;
  bool isViewCamera = false;
  bool isTerminal = false;
  String portForward = "";
  String name = "";
  String avatar = "";
  String peerId = ""; // peer user's id,show at app
  bool keyboard = false;
  bool clipboard = false;
  bool audio = false;
  bool file = false;
  bool restart = false;
  bool recording = false;
  bool blockInput = false;
  bool disconnected = false;
  bool fromSwitch = false;
  bool inVoiceCall = false;
  bool incomingVoiceCall = false;

  RxInt unreadChatMessageCount = 0.obs;

  Client(this.id, this.authorized, this.isFileTransfer, this.isViewCamera,
      this.name, this.peerId, this.keyboard, this.clipboard, this.audio);

  Client.fromSessionValue(SessionClientValue value) {
    id = value.id;
    authorized = value.authorized;
    isFileTransfer = value.isFileTransfer;
    isViewCamera = value.isViewCamera;
    isTerminal = value.isTerminal;
    portForward = value.portForward;
    name = value.name;
    avatar = value.avatar;
    peerId = value.peerId;
    keyboard = value.keyboard;
    clipboard = value.clipboard;
    audio = value.audio;
    file = value.file;
    restart = value.restart;
    recording = value.recording;
    blockInput = value.blockInput;
    disconnected = value.disconnected;
    fromSwitch = value.fromSwitch;
    inVoiceCall = value.inVoiceCall;
    incomingVoiceCall = value.incomingVoiceCall;
  }

  void updateFrom(Client other) {
    authorized = other.authorized;
    isFileTransfer = other.isFileTransfer;
    isViewCamera = other.isViewCamera;
    isTerminal = other.isTerminal;
    portForward = other.portForward;
    name = other.name;
    avatar = other.avatar;
    peerId = other.peerId;
    keyboard = other.keyboard;
    clipboard = other.clipboard;
    audio = other.audio;
    file = other.file;
    restart = other.restart;
    recording = other.recording;
    blockInput = other.blockInput;
    disconnected = other.disconnected;
    fromSwitch = other.fromSwitch;
    inVoiceCall = other.inVoiceCall;
    incomingVoiceCall = other.incomingVoiceCall;
  }

  bool setPermission(String name, bool enabled) {
    switch (name) {
      case 'keyboard':
        if (keyboard == enabled) return false;
        keyboard = enabled;
        return true;
      case 'clipboard':
        if (clipboard == enabled) return false;
        clipboard = enabled;
        return true;
      case 'audio':
        if (audio == enabled) return false;
        audio = enabled;
        return true;
      case 'file':
        if (file == enabled) return false;
        file = enabled;
        return true;
      case 'restart':
        if (restart == enabled) return false;
        restart = enabled;
        return true;
      case 'recording':
        if (recording == enabled) return false;
        recording = enabled;
        return true;
      case 'block_input':
        if (blockInput == enabled) return false;
        blockInput = enabled;
        return true;
      default:
        return false;
    }
  }

  Client.fromJson(Map<String, dynamic> json) {
    id = json['id'];
    authorized = json['authorized'];
    isFileTransfer = json['is_file_transfer'];
    // TODO: no entry then default.
    isViewCamera = json['is_view_camera'];
    isTerminal = json['is_terminal'] ?? false;
    portForward = json['port_forward'];
    name = json['name'];
    avatar = json['avatar'] ?? '';
    peerId = json['peer_id'];
    keyboard = json['keyboard'];
    clipboard = json['clipboard'];
    audio = json['audio'];
    file = json['file'];
    restart = json['restart'];
    recording = json['recording'];
    blockInput = json['block_input'];
    disconnected = json['disconnected'];
    fromSwitch = json['from_switch'];
    inVoiceCall = json['in_voice_call'];
    incomingVoiceCall = json['incoming_voice_call'];
  }

  Map<String, dynamic> toJson() {
    final Map<String, dynamic> data = <String, dynamic>{};
    data['id'] = id;
    data['authorized'] = authorized;
    data['is_file_transfer'] = isFileTransfer;
    data['is_view_camera'] = isViewCamera;
    data['is_terminal'] = isTerminal;
    data['port_forward'] = portForward;
    data['name'] = name;
    data['avatar'] = avatar;
    data['peer_id'] = peerId;
    data['keyboard'] = keyboard;
    data['clipboard'] = clipboard;
    data['audio'] = audio;
    data['file'] = file;
    data['restart'] = restart;
    data['recording'] = recording;
    data['block_input'] = blockInput;
    data['disconnected'] = disconnected;
    data['from_switch'] = fromSwitch;
    data['in_voice_call'] = inVoiceCall;
    data['incoming_voice_call'] = incomingVoiceCall;
    return data;
  }

  ClientType type_() {
    if (isFileTransfer) {
      return ClientType.file;
    } else if (isViewCamera) {
      return ClientType.camera;
    } else if (isTerminal) {
      return ClientType.terminal;
    } else if (portForward.isNotEmpty) {
      return ClientType.portForward;
    } else {
      return ClientType.remote;
    }
  }
}

String getLoginDialogTag(int id) {
  return kLoginDialogTag + id.toString();
}

showInputWarnAlert(FFI ffi) {
  ffi.dialogManager.show((setState, close, context) {
    submit() {
      AndroidPermissionManager.startAction(kActionAccessibilitySettings);
      close();
    }

    return CustomAlertDialog(
      title: Text(translate("How to get Android input permission?")),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Text(translate("android_input_permission_tip1")),
          const SizedBox(height: 10),
          Text(translate("android_input_permission_tip2")),
        ],
      ),
      actions: [
        dialogButton("Cancel", onPressed: close, isOutline: true),
        dialogButton("Open System Setting", onPressed: submit),
      ],
      onSubmit: submit,
      onCancel: close,
    );
  });
}

Future<void> showClientsMayNotBeChangedAlert(FFI? ffi) async {
  await ffi?.dialogManager.show((setState, close, context) {
    return CustomAlertDialog(
      title: Text(translate("Permissions")),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Text(translate("android_permission_may_not_change_tip")),
        ],
      ),
      actions: [
        dialogButton("OK", onPressed: close),
      ],
      onSubmit: close,
      onCancel: close,
    );
  });
}
