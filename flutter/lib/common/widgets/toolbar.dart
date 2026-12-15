import 'dart:async';
import 'dart:convert';
import 'package:flutter_hbb/common/codec_preferences.dart';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/remote_display_settings.dart';
import 'package:flutter_hbb/common/resource_modes.dart';
import 'package:flutter_hbb/common/session_peer_settings.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart';
import 'package:flutter_hbb/common/widgets/login.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/utils/multi_window_manager.dart';
import 'package:get/get.dart';

bool isEditOsPassword = false;

class TTextMenu {
  final Widget child;
  final VoidCallback? onPressed;
  Widget? trailingIcon;
  bool divider;
  TTextMenu(
      {required this.child,
      required this.onPressed,
      this.trailingIcon,
      this.divider = false});

  Widget getChild({bool wrapLabel = false}) {
    if (trailingIcon != null) {
      return Row(
        mainAxisAlignment: MainAxisAlignment.spaceBetween,
        children: [
          wrapLabel ? Flexible(child: child) : child,
          trailingIcon!,
        ],
      );
    } else {
      return child;
    }
  }
}

class TRadioMenu<T> {
  final Widget child;
  final T value;
  final T groupValue;
  final ValueChanged<T?>? onChanged;
  final bool enabled;

  TRadioMenu(
      {required this.child,
      required this.value,
      required this.groupValue,
      required this.onChanged,
      this.enabled = true});
}

/// Retains the current choices while the viewer fetches updated capabilities.
class SessionDecoderMenuBuilder extends StatelessWidget {
  const SessionDecoderMenuBuilder({
    super.key,
    required this.id,
    required this.ffi,
    required this.builder,
  });

  final String id;
  final FFI ffi;
  final Widget Function(BuildContext, List<TRadioMenu<String>>) builder;

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<int>(
      valueListenable: ffi.ffiModel.codecCapabilitiesGeneration,
      builder: (context, _, __) => FutureBuilder<List<TRadioMenu<String>>>(
        future: toolbarCodec(context, id, ffi),
        builder: (context, snapshot) =>
            builder(context, snapshot.data ?? const []),
      ),
    );
  }
}

class DecoderRadioList extends StatefulWidget {
  const DecoderRadioList({
    super.key,
    required this.radios,
    this.controlAffinity = ListTileControlAffinity.platform,
    this.contentPadding = EdgeInsets.zero,
    this.rowBuilder,
  });

  final List<TRadioMenu<String>> radios;
  final ListTileControlAffinity controlAffinity;
  final EdgeInsetsGeometry? contentPadding;
  final Widget Function(TRadioMenu<String>, bool, VoidCallback?)? rowBuilder;

  @override
  State<DecoderRadioList> createState() =>
      _DecoderRadioListState();
}

class _DecoderRadioListState extends State<DecoderRadioList> {
  String? _selected;

  @override
  void didUpdateWidget(covariant DecoderRadioList oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.radios != oldWidget.radios) {
      _selected = null;
    }
  }

  @override
  Widget build(BuildContext context) {
    if (widget.radios.isEmpty) return const SizedBox.shrink();
    final selected = _selected ?? widget.radios.first.groupValue;
    void select(TRadioMenu<String> item) {
      item.onChanged?.call(item.value);
      if (item.enabled && item.onChanged != null) {
        setState(() => _selected = item.value);
      }
    }

    final rowBuilder = widget.rowBuilder;
    return RadioGroup<String>(
      groupValue: selected,
      onChanged: (value) {
        if (value == null) return;
        select(widget.radios.firstWhere((item) => item.value == value));
      },
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          for (final item in widget.radios)
            rowBuilder == null
                ? RadioListTile<String>(
                    controlAffinity: widget.controlAffinity,
                    contentPadding: widget.contentPadding,
                    visualDensity: VisualDensity.compact,
                    value: item.value,
                    enabled: item.onChanged != null,
                    title: item.child,
                  )
                : rowBuilder(
                    item,
                    item.value == selected,
                    item.onChanged == null ? null : () => select(item),
                  ),
        ],
      ),
    );
  }
}

class TToggleMenu {
  final Widget child;
  final bool value;
  final ValueChanged<bool?>? onChanged;
  TToggleMenu(
      {required this.child, required this.value, required this.onChanged});
}

handleOsPasswordEditIcon(
    SessionID sessionId, OverlayDialogManager dialogManager) {
  isEditOsPassword = true;
  showSetOSPassword(
      sessionId, false, dialogManager, null, () => isEditOsPassword = false);
}

handleOsPasswordAction(
    SessionID sessionId, OverlayDialogManager dialogManager) async {
  if (isEditOsPassword) {
    isEditOsPassword = false;
    return;
  }
  final password = await SessionPeerSettingsRepository.forSession(
    sessionId,
  ).read(SessionPeerSettingsRegistry.osPassword);
  if (password.isEmpty) {
    showSetOSPassword(sessionId, true, dialogManager, password,
        () => isEditOsPassword = false);
  } else {
    bind.sessionInputOsPassword(sessionId: sessionId, value: password);
  }
}

List<TTextMenu> toolbarControls(BuildContext context, String id, FFI ffi,
    {VoidCallback? closeMenu}) {
  final ffiModel = ffi.ffiModel;
  final pi = ffiModel.pi;
  final perms = ffiModel.permissions;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
  final isDefaultConn = ffi.connType == ConnType.defaultConn;

  List<TTextMenu> v = [];
  // elevation
  if (isDefaultConn &&
      perms['keyboard'] != false &&
      ffi.elevationModel.showRequestMenu) {
    v.add(
      TTextMenu(
          child: Text(translate('Request Elevation')),
          onPressed: () =>
              showRequestElevationDialog(sessionId, ffi.dialogManager)),
    );
  }
  // osAccount / osPassword
  if (isDefaultConn && perms['keyboard'] != false) {
    v.add(
      TTextMenu(
        child: Text(translate(pi.isHeadless ? 'OS Account' : 'OS Password')),
        trailingIcon: Transform.scale(
          scale: (isDesktop || isWebDesktop) ? 0.8 : 1,
          child: IconButton(
            onPressed: () {
              if (closeMenu != null) {
                closeMenu();
              } else if (isMobile && Navigator.canPop(context)) {
                Navigator.pop(context);
              }
              if (pi.isHeadless) {
                showSetOSAccount(sessionId, ffi.dialogManager);
              } else {
                handleOsPasswordEditIcon(sessionId, ffi.dialogManager);
              }
            },
            icon: Icon(Icons.edit, color: isMobile ? MyTheme.accent : null),
          ),
        ),
        onPressed: () => pi.isHeadless
            ? showSetOSAccount(sessionId, ffi.dialogManager)
            : handleOsPasswordAction(sessionId, ffi.dialogManager),
      ),
    );
  }
  // show sign-in
  if (isDefaultConn &&
      pi.platform == kPeerPlatformWindows &&
      perms['keyboard'] != false &&
      !ffiModel.viewOnly) {
    v.add(TTextMenu(
        child: Text(translate('Show sign-in')),
        onPressed: () => bind.sessionShowSignIn(sessionId: sessionId)));
  }
  // paste
  if (isDefaultConn &&
      pi.platform != kPeerPlatformAndroid &&
      perms['keyboard'] != false) {
    v.add(TTextMenu(
        child: Text(translate('Send clipboard keystrokes')),
        onPressed: () async {
          ClipboardData? data = await Clipboard.getData(Clipboard.kTextPlain);
          if (data != null && data.text != null) {
            ffi.inputModel.inputString(data.text ?? '');
          }
        }));
  }
  // mobile cursor and canvas actions
  if (isDefaultConn && isMobile) {
    v.add(TTextMenu(
        child: Text(translate('Locate cursor')),
        onPressed: () => ffi.canvasModel.requestMobileCursorFocus()));
    v.add(TTextMenu(
        child: Text(translate('Reset canvas')),
        onPressed: () => ffi.canvasModel.reset()));
  }

  // https://github.com/rustdesk/rustdesk/pull/9731
  // Does not work for connection established by "accept".
  connectWithToken(
      {bool isFileTransfer = false,
      bool isViewCamera = false,
      bool isTcpTunneling = false,
      bool isTerminal = false}) {
    final connToken = bind.sessionGetConnToken(sessionId: ffi.sessionId);
    connect(context, id,
        isFileTransfer: isFileTransfer,
        isViewCamera: isViewCamera,
        isTerminal: isTerminal,
        isTcpTunneling: isTcpTunneling,
        connToken: connToken);
  }

  requestPermission(String name) {
    bind.sessionRequestPermission(sessionId: sessionId, name: name);
    showToast(translate('Permission request sent'));
  }

  requestOrConnect(String requestName, VoidCallback connect) {
    final permissionRequestMode = perms['clipboard'] == false ||
        perms['audio'] == false ||
        perms['file'] == false ||
        perms['restart'] == false ||
        perms['recording'] == false;
    if (!permissionRequestMode || perms[requestName] == true) {
      connect();
    } else {
      requestPermission(requestName);
    }
  }

  addPermissionRequest(String name, String label) {
    if (perms[name] == false) {
      v.add(TTextMenu(
          child: Text('${translate('Request')} ${translate(label)}'),
          onPressed: () => requestPermission(name)));
    }
  }

  if (isDefaultConn && isDesktop) {
    addPermissionRequest('clipboard', 'clipboard');
    addPermissionRequest('audio', 'audio');
    addPermissionRequest('file', 'file copy and paste');
    addPermissionRequest('restart', 'remote restart');
    addPermissionRequest('recording', 'session recording');
    if (isWindows) {
      addPermissionRequest('block_input', 'blocking local input');
    }
    v.add(
      TTextMenu(
          child: Text(translate(perms['file_transfer'] == true
              ? 'Transfer file'
              : 'Request file transfer')),
          onPressed: () => requestOrConnect(
              'file_transfer', () => connectWithToken(isFileTransfer: true))),
    );
    v.add(
      TTextMenu(
          child: Text(translate(perms['view_camera'] == true
              ? 'View camera'
              : 'Request camera access')),
          onPressed: () => requestOrConnect(
              'view_camera', () => connectWithToken(isViewCamera: true))),
    );
    v.add(
      TTextMenu(
          child: Text(perms['terminal'] == true
              ? '${translate('Terminal')} (beta)'
              : translate('Request terminal')),
          onPressed: () => requestOrConnect(
              'terminal', () => connectWithToken(isTerminal: true))),
    );
    v.add(
      TTextMenu(
          child: Text(translate(perms['port_forward'] == true
              ? 'TCP tunneling'
              : 'Request TCP tunneling')),
          onPressed: () => requestOrConnect(
              'port_forward', () => connectWithToken(isTcpTunneling: true))),
    );
  }
  // note
  if (isDefaultConn && !bind.isDisableAccount()) {
    v.add(
      TTextMenu(
          child: Text(translate('Note')),
          onPressed: () async {
            bool isLogin =
                bind.mainGetLocalOption(key: 'access_token').isNotEmpty;
            if (!isLogin) {
              final res = await loginDialog();
              if (res != true) return;
              // Desktop: send message to main window to refresh login status
              // Web: login is required before connection, so no need to refresh
              // Mobile: same isolate, no need to send message
              if (isDesktop) {
                rustDeskWinManager.call(
                    WindowType.Main, kWindowRefreshCurrentUser, "");
              }
            }
            showAuditDialog(ffi);
          }),
    );
  }
  // divider
  if (isDefaultConn && (isDesktop || isWebDesktop)) {
    v.add(TTextMenu(child: Offstage(), onPressed: () {}, divider: true));
  }
  // ctrlAltDel
  if (isDefaultConn &&
      !ffiModel.viewOnly &&
      ffiModel.keyboard &&
      (pi.platform == kPeerPlatformLinux || pi.sasEnabled)) {
    v.add(
      TTextMenu(
          child: Text('${translate("Insert Ctrl + Alt + Del")}'),
          onPressed: () => bind.sessionCtrlAltDel(sessionId: sessionId)),
    );
  }
  // restart
  if (isDefaultConn &&
      perms['restart'] != false &&
      (pi.platform == kPeerPlatformLinux ||
          pi.platform == kPeerPlatformWindows ||
          pi.platform == kPeerPlatformMacOS)) {
    v.add(
      TTextMenu(
          child: Text(translate('Restart remote device')),
          onPressed: () =>
              showRestartRemoteDevice(pi, id, sessionId, ffi.dialogManager)),
    );
  }
  // insertLock
  if (isDefaultConn && !ffiModel.viewOnly && ffi.ffiModel.keyboard) {
    v.add(
      TTextMenu(
          child: Text(translate('Insert Lock')),
          onPressed: () => bind.sessionLockScreen(sessionId: sessionId)),
    );
  }
  // blockUserInput
  if (isDefaultConn &&
      ffi.ffiModel.keyboard &&
      ffi.ffiModel.permissions['block_input'] != false &&
      pi.platform == kPeerPlatformWindows) // privacy-mode != true ??
  {
    v.add(TTextMenu(
        child: Obx(() => Text(translate(
            '${BlockInputState.find(id).value ? 'Unb' : 'B'}lock user input'))),
        onPressed: () async {
          RxBool blockInput = BlockInputState.find(id);
          await liveSettings.setBlockInput(!blockInput.value);
          blockInput.value = !blockInput.value;
        }));
  }
  // switchSides
  if (isDefaultConn &&
      isDesktop &&
      ffiModel.keyboard &&
      pi.platform != kPeerPlatformAndroid &&
      versionCmp(pi.version, '1.2.0') >= 0 &&
      bind.peerGetSessionsCount(id: id, connType: ffi.connType.index) == 1) {
    v.add(TTextMenu(
        child: Text(translate('Switch Sides')),
        onPressed: () =>
            showConfirmSwitchSidesDialog(sessionId, id, ffi.dialogManager)));
  }
  // refresh
  if (pi.version.isNotEmpty) {
    v.add(TTextMenu(
      child: Text(translate('Refresh')),
      onPressed: () => sessionRefreshVideo(sessionId, pi),
    ));
  }
  if (isDefaultConn && !(isDesktop || isWebDesktop)) {
    v.add(
      TTextMenu(
        child: Text(translate('Resource mode')),
        onPressed: () => unawaited(showSessionResourceModeDialog(context, ffi)),
      ),
    );
  }
  // record
  if (!(isDesktop || isWeb) &&
      (ffi.recordingModel.start || (perms["recording"] != false))) {
    v.add(TTextMenu(
        child: Row(
          children: [
            Text(translate(ffi.recordingModel.start
                ? 'Stop session recording'
                : 'Start session recording')),
            Padding(
              padding: EdgeInsets.only(left: 12),
              child: Icon(
                  ffi.recordingModel.start
                      ? Icons.pause_circle_filled
                      : Icons.videocam_outlined,
                  color: MyTheme.accent),
            )
          ],
        ),
        onPressed: () => ffi.recordingModel.toggle()));
  }

  // to-do:
  // 1. Web desktop
  // 2. Mobile, copy the image to the clipboard
  if (isDesktop) {
    final isScreenshotSupported = bind.sessionGetCommonSync(
        sessionId: sessionId, key: 'is_screenshot_supported', param: '');
    if ('true' == isScreenshotSupported) {
      v.add(TTextMenu(
        child: Text(ffi.ffiModel.timerScreenshot != null
            ? '${translate('Taking screenshot')} ...'
            : translate('Take screenshot')),
        onPressed: ffi.ffiModel.timerScreenshot != null
            ? null
            : () {
                if (pi.currentDisplay == kAllDisplayValue) {
                  msgBox(
                      sessionId,
                      'custom-nook-nocancel-hasclose-info',
                      'Take screenshot',
                      'screenshot-merged-screen-not-supported-tip',
                      '',
                      ffi.dialogManager);
                } else {
                  bind.sessionTakeScreenshot(
                      sessionId: sessionId, display: pi.currentDisplay);
                  ffi.ffiModel.timerScreenshot =
                      Timer(Duration(seconds: 30), () {
                    ffi.ffiModel.timerScreenshot = null;
                  });
                }
              },
      ));
    }
  }
  // fingerprint
  if (!(isDesktop || isWebDesktop)) {
    v.add(TTextMenu(
      child: Text(translate('Copy Fingerprint')),
      onPressed: () => onCopyFingerprint(FingerprintState.find(id).value),
    ));
  }
  return v;
}

Future<void> showSessionResourceModeDialog(
  BuildContext context,
  FFI ffi,
) async {
  final settings = SessionResourceModeRepository.forSession(ffi.sessionId);
  var viewerMode = settings.read(remote: false);
  final hostSupported = ffi.connType == ConnType.defaultConn && supportsRemoteResourceMode(
    ffi.ffiModel.pi.platformAdditions,
  );
  var hostMode = hostSupported ? settings.read(remote: true) : null;

  if (!context.mounted) return;
  await showDialog<void>(
    context: context,
    builder: (dialogContext) => StatefulBuilder(
      builder: (context, setState) {
        void selectMode({required bool remote, required String value}) {
          setState(() {
            if (remote) {
              hostMode = value;
            } else {
              viewerMode = value;
            }
          });
          unawaited(
            settings.write(mode: value, remote: remote).catchError((error) {
              debugPrint('Failed to set resource mode: $error');
            }),
          );
        }

        return CustomAlertDialog(
          title: Text(translate('Resource mode')),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(translate(kResourceModeExplanation)),
              const SizedBox(height: 12),
              ResourceModeRadioGroup(
                groupKey: 'session-viewer-resource-mode',
                title: translate('Local viewer resource mode'),
                description: kResourceModeViewerDescription,
                value: viewerMode,
                onChanged: (value) => selectMode(remote: false, value: value),
                localize: translate,
              ),
              if (hostMode != null) ...[
                const Divider(),
                ResourceModeRadioGroup(
                  groupKey: 'session-host-resource-mode',
                  title: translate('Remote host resource mode'),
                  description: kResourceModeHostDescription,
                  value: hostMode!,
                  onChanged: (value) => selectMode(remote: true, value: value),
                  localize: translate,
                ),
              ],
            ],
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.of(dialogContext).pop(),
              child: Text(translate('Close')),
            ),
          ],
          onCancel: () => Navigator.of(dialogContext).pop(),
        );
      },
    ),
  );
}

Future<List<TRadioMenu<String>>> toolbarViewStyle(
    BuildContext context, String id, FFI ffi) async {
  final groupValue =
      await bind.sessionGetViewStyle(sessionId: ffi.sessionId) ?? '';
  void onChanged(String? value) async {
    if (value == null) return;
    bind
        .sessionSetViewStyle(sessionId: ffi.sessionId, value: value)
        .then((_) => ffi.canvasModel.updateViewStyle());
  }

  return [
    TRadioMenu<String>(
        child: Text(translate('Scale original')),
        value: kRemoteViewStyleOriginal,
        groupValue: groupValue,
        onChanged: onChanged),
    TRadioMenu<String>(
        child: Text(translate('Scale adaptive')),
        value: kRemoteViewStyleAdaptive,
        groupValue: groupValue,
        onChanged: onChanged),
    TRadioMenu<String>(
        child: Text(translate('Scale custom')),
        value: kRemoteViewStyleCustom,
        groupValue: groupValue,
        onChanged: onChanged)
  ];
}

Future<List<TRadioMenu<String>>> toolbarImageQuality(
    BuildContext context, String id, FFI ffi,
    {bool openCustomDialog = true}) async {
  final groupValue =
      await bind.sessionGetImageQuality(sessionId: ffi.sessionId) ?? '';
  onChanged(String? value) async {
    if (value == null) return;
    if (value != kRemoteImageQualityCustom) {
      final videoProfile = await SessionPeerSettingsRepository.forSession(
        ffi.sessionId,
      ).read(SessionPeerSettingsRegistry.videoProfile);
      // The Movie and Text profiles belong to the custom quality.
      if (videoProfile != kVideoProfileStandard) {
        await bind.sessionSetVideoProfile(
            sessionId: ffi.sessionId, value: kVideoProfileStandard);
      }
    }
    await bind.sessionSetImageQuality(sessionId: ffi.sessionId, value: value);
  }

  return [
    TRadioMenu<String>(
        child: Text(translate('Good image quality')),
        value: kRemoteImageQualityBest,
        groupValue: groupValue,
        onChanged: onChanged),
    TRadioMenu<String>(
        child: Text(translate('Balanced')),
        value: kRemoteImageQualityBalanced,
        groupValue: groupValue,
        onChanged: onChanged),
    TRadioMenu<String>(
        child: Text(translate('Optimize reaction time')),
        value: kRemoteImageQualityLow,
        groupValue: groupValue,
        onChanged: onChanged),
    TRadioMenu<String>(
      child: Text(translate('Custom')),
      value: kRemoteImageQualityCustom,
      groupValue: groupValue,
      onChanged: (value) async {
        await onChanged(value);
        if (openCustomDialog) {
          await customImageQualityDialog(ffi.sessionId, id, ffi);
        }
      },
    ),
  ];
}

Future<List<TRadioMenu<String>>> toolbarCodec(
    BuildContext context, String id, FFI ffi) async {
  final sessionId = ffi.sessionId;
  final alternativeCodecs =
      await bind.sessionAlternativeCodecs(sessionId: sessionId);
  final settings = SessionPeerSettingsRepository.forSession(sessionId);
  final groupValue = normalizeDecoderPreference(
      await settings.read(SessionPeerSettingsRegistry.codecPreference));
  Map<String, dynamic> capabilities = {};
  try {
    capabilities = jsonDecode(alternativeCodecs);
  } catch (e) {
    debugPrint("Show decoder preference err=$e");
  }

  onChanged(String? value) async {
    if (value == null) return;
    await settings.write(SessionPeerSettingsRegistry.codecPreference, value);
    bind.sessionChangePreferCodec(sessionId: sessionId);
  }

  Widget codecLabel(String label, bool enabled) {
    return Text(
      label,
      style: TextStyle(color: enabled ? null : Theme.of(context).disabledColor),
    );
  }

  TRadioMenu<String> radio(String label, String value, bool enabled) {
    return TRadioMenu<String>(
        child: Tooltip(
          message: translate('decoder_preference_tip'),
          child: codecLabel(label, enabled),
        ),
        value: value,
        groupValue: groupValue,
        enabled: enabled,
        onChanged: enabled
            ? onChanged
            : (_) => showCodecUnavailableDialog(ffi.dialogManager, label));
  }

  return [
    for (final choice in visibleDecoderCodecChoices(capabilities, selected: groupValue))
      radio(translate(choice.label), choice.value, choice.enabled(capabilities)),
  ];
}

Future<List<TRadioMenu<String>>> toolbarCaptureBackend(FFI ffi) async {
  if (ffi.ffiModel.pi.platform != kPeerPlatformWindows ||
      !ffi.ffiModel.pi.supportCaptureBackend ||
      ffi.connType != ConnType.defaultConn) {
    return [];
  }
  final sessionId = ffi.sessionId;
  final settings = SessionPeerSettingsRepository.forSession(sessionId);
  final groupValue =
      await settings.read(SessionPeerSettingsRegistry.captureBackend);

  onChanged(String? value) async {
    if (value == null) return;
    await settings.write(SessionPeerSettingsRegistry.captureBackend, value);
    await bind.sessionSetCaptureBackend(sessionId: sessionId, value: value);
  }

  TRadioMenu<String> radio(String label, String value) {
    return TRadioMenu<String>(
        child: Text(label),
        value: value,
        groupValue: groupValue,
        onChanged: onChanged);
  }

  var autoLabel = translate('Auto');
  if (groupValue == 'auto' &&
      ffi.qualityMonitorModel.data.captureBackend != null) {
    autoLabel = '$autoLabel (${ffi.qualityMonitorModel.data.captureBackend})';
  }
  return [
    radio(autoLabel, 'auto'),
    radio('DXGI', 'dxgi'),
    radio('WGC', 'wgc'),
    radio('WinMag', 'winmag'),
    radio('GDI', 'gdi'),
  ];
}

Future<List<TToggleMenu>> toolbarCursor(
    BuildContext context, String id, FFI ffi) async {
  List<TToggleMenu> v = [];
  final ffiModel = ffi.ffiModel;
  final pi = ffiModel.pi;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);

  // show remote cursor
  if (pi.platform != kPeerPlatformAndroid &&
      !ffi.canvasModel.cursorEmbedded &&
      !pi.isWayland) {
    final state = ShowRemoteCursorState.find(id);
    final lockState = ShowRemoteCursorLockState.find(id);
    final enabled = !ffiModel.viewOnly;
    const option = LiveSessionSettingsRegistry.showRemoteCursor;
    if (pi.currentDisplay == kAllDisplayValue ||
        bind.sessionIsMultiUiSession(sessionId: sessionId)) {
      lockState.value = false;
    }
    v.add(TToggleMenu(
        child: Text(translate('Show remote cursor')),
        value: state.value,
        onChanged: enabled && !lockState.value
            ? (value) async {
                if (value == null) return;
                state.value = await liveSettings.toggleAndRead(
                  option,
                  fallback: value,
                );
              }
            : null));
  }
  // follow remote cursor
  if (pi.platform != kPeerPlatformAndroid &&
      !ffi.canvasModel.cursorEmbedded &&
      !pi.isWayland &&
      versionCmp(pi.version, "1.2.4") >= 0 &&
      pi.displays.length > 1 &&
      pi.currentDisplay != kAllDisplayValue &&
      !bind.sessionIsMultiUiSession(sessionId: sessionId)) {
    const option = LiveSessionSettingsRegistry.followRemoteCursor;
    final value = liveSettings.readSync(option);
    const showCursorOption = LiveSessionSettingsRegistry.showRemoteCursor;
    final showCursorState = ShowRemoteCursorState.find(id);
    final showCursorLockState = ShowRemoteCursorLockState.find(id);
    final showCursorEnabled = liveSettings.readSync(showCursorOption);
    showCursorLockState.value = value;
    if (value && !showCursorEnabled) {
      showCursorState.value =
          await liveSettings.toggleAndRead(showCursorOption);
    }
    v.add(TToggleMenu(
        child: Text(translate('Follow remote cursor')),
        value: value,
        onChanged: (value) async {
          if (value == null) return;
          final followRemoteCursor = await liveSettings.toggleAndRead(
            option,
            fallback: value,
          );
          showCursorLockState.value = followRemoteCursor;
          if (!showCursorEnabled) {
            showCursorState.value =
                await liveSettings.toggleAndRead(showCursorOption);
          }
        }));
  }
  // follow remote window focus
  if (pi.platform != kPeerPlatformAndroid &&
      !ffi.canvasModel.cursorEmbedded &&
      !pi.isWayland &&
      versionCmp(pi.version, "1.2.4") >= 0 &&
      pi.displays.length > 1 &&
      pi.currentDisplay != kAllDisplayValue &&
      !bind.sessionIsMultiUiSession(sessionId: sessionId)) {
    const option = LiveSessionSettingsRegistry.followRemoteWindow;
    final value = liveSettings.readSync(option);
    v.add(TToggleMenu(
        child: Text(translate('Follow remote window focus')),
        value: value,
        onChanged: (value) async {
          if (value == null) return;
          await liveSettings.toggle(option);
        }));
  }
  // zoom cursor
  final viewStyle = await bind.sessionGetViewStyle(sessionId: sessionId) ?? '';
  if (!isMobile &&
      pi.platform != kPeerPlatformAndroid &&
      viewStyle != kRemoteViewStyleOriginal) {
    const option = LiveSessionSettingsRegistry.zoomCursor;
    final peerState = PeerBoolOption.find(id, option.key);
    v.add(TToggleMenu(
      child: Text(translate('Zoom cursor')),
      value: peerState.value,
      onChanged: (value) async {
        if (value == null) return;
        peerState.value = await liveSettings.toggleAndRead(
          option,
          fallback: value,
        );
      },
    ));
  }
  return v;
}

Future<List<TToggleMenu>> toolbarDisplayToggle(
    BuildContext context, String id, FFI ffi) async {
  List<TToggleMenu> v = [];
  final ffiModel = ffi.ffiModel;
  final pi = ffiModel.pi;
  final perms = ffiModel.permissions;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
  final isDefaultConn = ffi.connType == ConnType.defaultConn;

  // mute
  if (isDefaultConn && perms['audio'] != false) {
    const option = LiveSessionSettingsRegistry.disableAudio;
    final value = liveSettings.readSync(option);
    v.add(TToggleMenu(
        value: value,
        onChanged: (value) async {
          if (value == null) return;
          await liveSettings.toggle(option);
        },
        child: Text(translate('Mute'))));
  }
  // file copy and paste
  // If the version is less than 1.2.4, file copy and paste is supported on Windows only.
  final isSupportIfPeer_1_2_3 = versionCmp(pi.version, '1.2.4') < 0 &&
      isWindows &&
      pi.platform == kPeerPlatformWindows;
  // If the version is 1.2.4 or later, file copy and paste is supported when kPlatformAdditionsHasFileClipboard is set.
  final isSupportIfPeer_1_2_4 = versionCmp(pi.version, '1.2.4') >= 0 &&
      bind.mainHasFileClipboard() &&
      pi.platformAdditions.containsKey(kPlatformAdditionsHasFileClipboard);
  if (isDefaultConn &&
      ffiModel.keyboard &&
      perms['file'] != false &&
      (isSupportIfPeer_1_2_3 || isSupportIfPeer_1_2_4)) {
    final enabled = !ffiModel.viewOnly;
    const option = LiveSessionSettingsRegistry.enableFileCopyPaste;
    final value = liveSettings.readSync(option);
    v.add(TToggleMenu(
        value: value,
        onChanged: enabled
            ? (value) async {
                if (value == null) return;
                await liveSettings.toggle(option);
              }
            : null,
        child: Text(translate('Enable file copy and paste'))));
  }
  // Clipboard direction is exposed as a radio submenu in the desktop toolbar.
  // lock after session end
  if (isDefaultConn && ffiModel.keyboard && !ffiModel.isPeerAndroid) {
    final enabled = !ffiModel.viewOnly;
    const option = LiveSessionSettingsRegistry.lockAfterSessionEnd;
    final value = liveSettings.readSync(option);
    v.add(TToggleMenu(
        value: value,
        onChanged: enabled
            ? (value) async {
                if (value == null) return;
                await liveSettings.toggle(option);
              }
            : null,
        child: Text(translate('Lock after session end'))));
  }

  if (pi.isSupportMultiDisplay &&
      PrivacyModeState.find(id).isEmpty &&
      pi.displaysCount.value > 1 &&
      remoteDisplaySettings.read(
        RemoteDisplaySettingsRegistry.showMonitorsToolbar,
      )) {
    final value =
        bind.sessionGetDisplaysAsIndividualWindows(sessionId: ffi.sessionId) ==
            'Y';
    v.add(TToggleMenu(
        value: value,
        onChanged: (value) {
          if (value == null) return;
          bind.sessionSetDisplaysAsIndividualWindows(
              sessionId: sessionId, value: value ? 'Y' : 'N');
        },
        child: Text(translate('Show displays as individual windows'))));
  }

  final isMultiScreens = !isWeb && (await getScreenRectList()).length > 1;
  if (pi.isSupportMultiDisplay && isMultiScreens) {
    final value = bind.sessionGetUseAllMyDisplaysForTheRemoteSession(
            sessionId: ffi.sessionId) ==
        'Y';
    v.add(TToggleMenu(
        value: value,
        onChanged: (value) {
          if (value == null) return;
          bind.sessionSetUseAllMyDisplaysForTheRemoteSession(
              sessionId: sessionId, value: value ? 'Y' : 'N');
        },
        child: Text(translate('Use all my displays for the remote session'))));
  }

  // 444
  final codec_format = ffi.qualityMonitorModel.data.codecFormat;
  if (versionCmp(pi.version, "1.2.4") >= 0 &&
      (codec_format == "AV1" || codec_format == "VP9")) {
    const option = LiveSessionSettingsRegistry.trueColor444;
    final value = liveSettings.readSync(option);
    v.add(TToggleMenu(
        value: value,
        onChanged: (value) async {
          if (value == null) return;
          await liveSettings.toggle(option);
          bind.sessionChangePreferCodec(sessionId: sessionId);
        },
        child: Text(translate('True color (4:4:4)'))));
  }

  // view mode (mobile only, desktop is in keyboard menu)
  if (isDefaultConn && isMobile && versionCmp(pi.version, '1.2.0') >= 0) {
    v.add(TToggleMenu(
        value: ffiModel.viewOnly,
        onChanged: (value) async {
          if (value == null) return;
          await liveSettings.toggle(LiveSessionSettingsRegistry.viewOnly);
          ffiModel.setViewOnly(id, value);
        },
        child: Text(translate('View Mode'))));
  }
  return v;
}

Future<List<TRadioMenu<String>>> toolbarQualityMonitorPosition(FFI ffi) async {
  const disabled = 'disabled';
  final sessionId = ffi.sessionId;
  final settings = SessionPeerSettingsRepository.forSession(sessionId);
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
  final showQualityMonitor = liveSettings.readSync(
    LiveSessionSettingsRegistry.showQualityMonitor,
  );
  final position =
      await settings.read(SessionPeerSettingsRegistry.qualityMonitorPosition);
  final groupValue = showQualityMonitor ? position : disabled;

  Future<void> onChanged(String? value) async {
    if (value == null || value == groupValue) return;
    if (value == disabled) {
      if (showQualityMonitor) {
        await liveSettings.toggle(
          LiveSessionSettingsRegistry.showQualityMonitor,
        );
      }
    } else {
      await settings.write(
        SessionPeerSettingsRegistry.qualityMonitorPosition,
        value,
      );
      await ffi.qualityMonitorModel.clearFloatingPosition(sessionId);
      if (!showQualityMonitor) {
        await liveSettings.toggle(
          LiveSessionSettingsRegistry.showQualityMonitor,
        );
      }
    }
    ffi.qualityMonitorModel.checkShowQualityMonitor(sessionId);
  }

  TRadioMenu<String> item(String value, String label) {
    return TRadioMenu<String>(
      value: value,
      groupValue: groupValue,
      onChanged: onChanged,
      child: Text(translate(label)),
    );
  }

  return [
    item(disabled, 'Disabled'),
    item(kQualityMonitorPositionTopRight,
        qualityMonitorPositionLabel(kQualityMonitorPositionTopRight)),
    item(kQualityMonitorPositionTopLeft,
        qualityMonitorPositionLabel(kQualityMonitorPositionTopLeft)),
    item(kQualityMonitorPositionBottomRight,
        qualityMonitorPositionLabel(kQualityMonitorPositionBottomRight)),
    item(kQualityMonitorPositionBottomLeft,
        qualityMonitorPositionLabel(kQualityMonitorPositionBottomLeft)),
    if (isDesktop)
      item(kQualityMonitorPositionDetached,
          qualityMonitorPositionLabel(kQualityMonitorPositionDetached)),
  ];
}

Future<List<TRadioMenu<String>>> toolbarQualityMonitorDetails(FFI ffi) async {
  final sessionId = ffi.sessionId;
  final settings = SessionPeerSettingsRepository.forSession(sessionId);
  final details =
      await settings.read(SessionPeerSettingsRegistry.qualityMonitorDetails);

  Future<void> onChanged(String? value) async {
    if (value == null || value == details) return;
    await settings.write(SessionPeerSettingsRegistry.qualityMonitorDetails, value);
    ffi.qualityMonitorModel.checkShowQualityMonitor(sessionId);
  }

  TRadioMenu<String> item(String value, String label) {
    return TRadioMenu<String>(
      value: value,
      groupValue: details,
      onChanged: onChanged,
      child: Text(translate(label)),
    );
  }

  return [
    item(kQualityMonitorDetailsBasic,
        qualityMonitorDetailsLabel(kQualityMonitorDetailsBasic)),
    item(kQualityMonitorDetailsExtended,
        qualityMonitorDetailsLabel(kQualityMonitorDetailsExtended)),
  ];
}

Future<List<TRadioMenu<String>>> toolbarClipboardDirection(FFI ffi) async {
  final ffiModel = ffi.ffiModel;
  final perms = ffiModel.permissions;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
  final isDefaultConn = ffi.connType == ConnType.defaultConn;
  if (!isDefaultConn || !ffiModel.keyboard || perms['clipboard'] == false) {
    return [];
  }

  final disabled = ffiModel.viewOnly ||
      liveSettings.readSync(LiveSessionSettingsRegistry.disableClipboard);
  final sessionPolicy = await SessionPeerSettingsRepository.forSession(
    sessionId,
  ).read(SessionPeerSettingsRegistry.clipboardDirection);
  final currentPolicy = disabled
      ? kClipboardDirectionOff
      : normalizeClipboardDirectionPolicy(sessionPolicy.isEmpty
          ? remoteAppLocalSettings.read(
              RemoteAppLocalSettingsRegistry.clipboardDirection,
            )
          : sessionPolicy);
  final enabled = !ffiModel.viewOnly;
  return clipboardDirectionMenuKeys()
      .map((key) => TRadioMenu<String>(
            value: key,
            groupValue: currentPolicy,
            onChanged: enabled
                ? (value) async {
                    if (value == null) return;
                    await liveSettings.setClipboardDirection(value);
                  }
                : null,
            child: Text(translate(clipboardDirectionPolicyLabel(key))),
          ))
      .toList();
}

var togglePrivacyModeTime = DateTime.now().subtract(const Duration(hours: 1));

List<TToggleMenu> toolbarPrivacyMode(
    RxString privacyModeState, BuildContext context, String id, FFI ffi) {
  final ffiModel = ffi.ffiModel;
  final pi = ffiModel.pi;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);

  getDefaultMenu(Future<void> Function() toggleFunc) {
    final enabled = !ffi.ffiModel.viewOnly;
    return TToggleMenu(
        value: privacyModeState.isNotEmpty,
        onChanged: enabled
            ? (value) {
                if (value == null) return;
                if (ffiModel.pi.currentDisplay != 0 &&
                    ffiModel.pi.currentDisplay != kAllDisplayValue) {
                  msgBox(
                      sessionId,
                      'custom-nook-nocancel-hasclose',
                      'info',
                      'Please switch to Display 1 first',
                      '',
                      ffi.dialogManager);
                  return;
                }
                unawaited(toggleFunc());
              }
            : null,
        child: Text(translate('Privacy mode')));
  }

  final privacyModeImpls =
      pi.platformAdditions[kPlatformAdditionsSupportedPrivacyModeImpl]
          as List<dynamic>?;
  if (privacyModeImpls == null) {
    return [
      getDefaultMenu(() async {
        await liveSettings.toggle(LiveSessionSettingsRegistry.privacyMode);
        togglePrivacyModeTime = DateTime.now();
      })
    ];
  }
  if (privacyModeImpls.isEmpty) {
    return [];
  }

  if (privacyModeImpls.length == 1) {
    final implKey = (privacyModeImpls[0] as List<dynamic>)[0] as String;
    return [
      getDefaultMenu(() async {
        bind.sessionTogglePrivacyMode(
            sessionId: sessionId,
            implKey: implKey,
            on: privacyModeState.isEmpty);
        togglePrivacyModeTime = DateTime.now();
      })
    ];
  } else {
    return privacyModeImpls.map((e) {
      final implKey = (e as List<dynamic>)[0] as String;
      final implName = (e)[1] as String;
      return TToggleMenu(
          child: Text(translate(implName)),
          value: privacyModeState.value == implKey,
          onChanged: (value) {
            if (value == null) return;
            togglePrivacyModeTime = DateTime.now();
            bind.sessionTogglePrivacyMode(
                sessionId: sessionId, implKey: implKey, on: value);
          });
    }).toList();
  }
}

List<TToggleMenu> toolbarKeyboardToggles(FFI ffi) {
  final ffiModel = ffi.ffiModel;
  final sessionId = ffi.sessionId;
  final liveSettings = LiveSessionSettingsRepository.forSession(sessionId);
  final isDefaultConn = ffi.connType == ConnType.defaultConn;
  List<TToggleMenu> v = [];

  // Relative mouse mode (gaming mode).
  // Only show when server supports MOUSE_TYPE_MOVE_RELATIVE (version >= 1.4.5)
  // Note: This feature is only available in Flutter client. Sciter client does not support this.
  // Web client is not supported yet due to Pointer Lock API integration complexity with Flutter's input system.
  // Wayland is not supported due to cursor warping limitations.
  // Mobile: This option is now in GestureHelp widget, shown only when joystick is visible.
  final isWayland = isDesktop && isLinux && bind.mainCurrentIsWayland();
  if (isDesktop &&
      isDefaultConn &&
      !isWeb &&
      !isWayland &&
      ffiModel.keyboard &&
      !ffiModel.viewOnly &&
      ffi.inputModel.isRelativeMouseModeSupported) {
    v.add(TToggleMenu(
        value: ffi.inputModel.relativeMouseMode.value,
        onChanged: (value) {
          if (value == null) return;
          final previousValue = ffi.inputModel.relativeMouseMode.value;
          final success = ffi.inputModel.setRelativeMouseMode(value);
          if (!success) {
            // Revert the observable toggle to reflect the actual state
            ffi.inputModel.relativeMouseMode.value = previousValue;
          }
        },
        child: Text(translate('Relative mouse mode'))));
  }

  // reverse mouse wheel
  if (ffiModel.keyboard) {
    final optionValue =
        bind.sessionGetReverseMouseWheelSync(sessionId: sessionId) ?? '';
    final reverseMouseWheel = optionValue.isEmpty
        ? remoteDisplaySettings.read(
            RemoteDisplaySettingsRegistry.reverseMouseWheel,
          )
        : optionValue == 'Y';
    onChanged(bool? value) async {
      if (value == null) return;
      await bind.sessionSetReverseMouseWheel(
          sessionId: sessionId, value: value ? 'Y' : 'N');
    }

    final enabled = !ffi.ffiModel.viewOnly;
    v.add(TToggleMenu(
        value: reverseMouseWheel,
        onChanged: enabled ? onChanged : null,
        child: Text(translate('Reverse mouse wheel'))));
  }

  // swap left right mouse
  if (ffiModel.keyboard) {
    const option = LiveSessionSettingsRegistry.swapMouseButtons;
    final value = liveSettings.readSync(option);
    onChanged(bool? value) async {
      if (value == null) return;
      await liveSettings.toggle(option);
    }

    final enabled = !ffi.ffiModel.viewOnly;
    v.add(TToggleMenu(
        value: value,
        onChanged: enabled ? onChanged : null,
        child: Text(translate('swap-left-right-mouse'))));
  }
  return v;
}

bool showVirtualDisplayMenu(FFI ffi) {
  if (ffi.ffiModel.pi.platform != kPeerPlatformWindows) {
    return false;
  }
  if (!ffi.ffiModel.pi.isInstalled) {
    return false;
  }
  if (ffi.ffiModel.pi.isRustDeskIdd || ffi.ffiModel.pi.isAmyuniIdd) {
    return true;
  }
  return false;
}

List<Widget> getVirtualDisplayMenuChildren(
    FFI ffi, String id, VoidCallback? clickCallBack) {
  if (!showVirtualDisplayMenu(ffi)) {
    return [];
  }
  final pi = ffi.ffiModel.pi;
  final privacyModeState = PrivacyModeState.find(id);
  if (pi.isRustDeskIdd) {
    final virtualDisplays = ffi.ffiModel.pi.RustDeskVirtualDisplays;
    final children = <Widget>[];
    for (var i = 0; i < kMaxVirtualDisplayCount; i++) {
      children.add(Obx(() => CkbMenuButton(
            value: virtualDisplays.contains(i + 1),
            onChanged: privacyModeState.isNotEmpty
                ? null
                : (bool? value) async {
                    if (value != null) {
                      bind.sessionToggleVirtualDisplay(
                          sessionId: ffi.sessionId, index: i + 1, on: value);
                      clickCallBack?.call();
                    }
                  },
            child: Text('${translate('Virtual display')} ${i + 1}'),
            ffi: ffi,
          )));
    }
    children.add(Divider());
    children.add(Obx(() => MenuButton(
          onPressed: privacyModeState.isNotEmpty
              ? null
              : () {
                  bind.sessionToggleVirtualDisplay(
                      sessionId: ffi.sessionId,
                      index: kAllVirtualDisplay,
                      on: false);
                  clickCallBack?.call();
                },
          ffi: ffi,
          child: Text(translate('Plug out all')),
        )));
    return children;
  }
  if (pi.isAmyuniIdd) {
    final count = ffi.ffiModel.pi.amyuniVirtualDisplayCount;
    final children = <Widget>[
      Obx(() => Row(
            children: [
              TextButton(
                onPressed: privacyModeState.isNotEmpty || count == 0
                    ? null
                    : () {
                        bind.sessionToggleVirtualDisplay(
                            sessionId: ffi.sessionId, index: 0, on: false);
                        clickCallBack?.call();
                      },
                child: Icon(Icons.remove),
              ),
              Text(count.toString()),
              TextButton(
                onPressed: privacyModeState.isNotEmpty || count == 4
                    ? null
                    : () {
                        bind.sessionToggleVirtualDisplay(
                            sessionId: ffi.sessionId, index: 0, on: true);
                        clickCallBack?.call();
                      },
                child: Icon(Icons.add),
              ),
            ],
          )),
      Divider(),
      Obx(() => MenuButton(
            onPressed: privacyModeState.isNotEmpty || count == 0
                ? null
                : () {
                    bind.sessionToggleVirtualDisplay(
                        sessionId: ffi.sessionId,
                        index: kAllVirtualDisplay,
                        on: false);
                    clickCallBack?.call();
                  },
            ffi: ffi,
            child: Text(translate('Plug out all')),
          )),
    ];
    return children;
  }
  return [];
}
