import 'dart:async';
import 'dart:convert';

import 'package:back_button_interceptor/back_button_interceptor.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/resource_modes.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/common/widgets/shared_viewers.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/remote_page.dart';
import 'package:flutter_hbb/desktop/widgets/remote_toolbar.dart';
import 'package:flutter_hbb/desktop/widgets/toolbar_reveal_transition.dart';
import 'package:flutter_hbb/generated_bridge.dart' hide Display;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:provider/provider.dart';

class _TestRustadminImpl implements Rustadmin {
  int initInputSourceCalls = 0;
  String toolbarDragX = '';
  String toolbarDragY = '';
  String toolbarOrientation = '';
  bool qualityMonitorVisible = false;
  bool showMonitorsToolbar = false;
  final switchedDisplays = <List<int>>[];
  final resourceModes = <bool, String>{
    false: kResourceModeNormal,
    true: kResourceModeNormal,
  };
  final resourceModeReads = <bool>[];
  final resourceModeWrites =
      <({SessionID sessionId, String mode, bool remote})>[];
  bool failResourceModeWrites = false;
  final codecPreferenceWrites = <String>[];
  int codecPreferenceChanges = 0;
  final sharedViewerCommands = <int>[];
  final sharedViewerBulkCommands = <SessionID>[];
  String alternativeCodecs = '{}';
  Completer<String>? alternativeCodecsResponse;

  @override
  dynamic noSuchMethod(Invocation invocation) {
    final name = invocation.memberName;
    if (name == #translate) {
      return invocation.namedArguments[#name] as String;
    }
    if (name == #mainGetUserDefaultOption &&
        invocation.namedArguments[#key] == 'show_monitors_toolbar') {
      return showMonitorsToolbar ? 'Y' : '';
    }
    if (name == #sessionSwitchDisplay) {
      switchedDisplays.add(
          List<int>.from(invocation.namedArguments[#value] as List<int>));
      return Future<void>.value();
    }
    if (name == #sessionSetSize || name == #sessionSendMouse) {
      return Future<void>.value();
    }
    if (name == #sessionGetResourceMode) {
      final remote = invocation.namedArguments[#remote] as bool;
      resourceModeReads.add(remote);
      return resourceModes[remote]!;
    }
    if (name == #sessionSetResourceMode) {
      final remote = invocation.namedArguments[#remote] as bool;
      final mode = invocation.namedArguments[#mode] as String;
      resourceModeWrites.add((
        sessionId: invocation.namedArguments[#sessionId] as SessionID,
        mode: mode,
        remote: remote,
      ));
      if (failResourceModeWrites) {
        return Future<void>.error(StateError('Resource mode write failed'));
      }
      resourceModes[remote] = mode;
      return Future<void>.value();
    }
    if (name == #getLocalFlutterOption ||
        name == #mainGetLocalOption ||
        name == #mainGetOptionSync ||
        name == #mainGetUserDefaultOption ||
        name == #mainSupportedInputSource ||
        name == #mainGetMainDisplay ||
        name == #sessionGetCommonSync ||
        name == #mainGetDisplays) {
      return '';
    }
    if (name == #mainGetInputSource) {
      return 'Input source 1';
    }
    if (name == #mainInitInputSource) {
      initInputSourceCalls += 1;
      return null;
    }
    if (name == #sessionGetOption) {
      final option = invocation.namedArguments[#arg];
      if (option == 'remote-menubar-drag-x') {
        return Future<String?>.value(toolbarDragX);
      }
      if (option == 'remote-menubar-orientation') {
        return Future<String?>.value(toolbarOrientation);
      }
      if (option == 'remote-menubar-drag-y') {
        return Future<String?>.value(toolbarDragY);
      }
      return Future<String?>.value('');
    }
    if (name == #sessionGetViewStyle ||
        name == #sessionGetScrollStyle ||
        name == #sessionGetImageQuality ||
        name == #sessionGetKeyboardMode) {
      return Future<String?>.value('');
    }
    if (name == #sessionGetPeerOption) {
      return Future<String>.value('');
    }
    if (name == #sessionPeerOption) {
      codecPreferenceWrites.add(invocation.namedArguments[#value] as String);
      return Future<void>.value();
    }
    if (name == #sessionChangePreferCodec) {
      codecPreferenceChanges += 1;
      return Future<void>.value();
    }
    if (name == #sessionIsKeyboardModeSupported) {
      return invocation.namedArguments[#mode] == kKeyLegacyMode;
    }
    if (name == #sessionAlternativeCodecs) {
      final response = alternativeCodecsResponse;
      return response?.future ?? Future<String>.value(alternativeCodecs);
    }
    if (name == #sessionGetToggleOption) {
      final option = invocation.namedArguments[#arg];
      return Future<bool?>.value(
          option == 'show-quality-monitor' && qualityMonitorVisible);
    }
    if (name == #sessionDisconnectSharedViewer) {
      sharedViewerCommands.add(invocation.namedArguments[#viewerId] as int);
      return Future<void>.value();
    }
    if (name == #sessionDisconnectOtherViewers) {
      sharedViewerBulkCommands
          .add(invocation.namedArguments[#sessionId] as SessionID);
      return Future<void>.value();
    }
    if (name == #sessionToggleOption) {
      final value = invocation.namedArguments[#value] as String?;
      if (value == 'show-quality-monitor') {
        qualityMonitorVisible = !qualityMonitorVisible;
      }
      return Future<void>.value();
    }
    if (name == #mainSetLocalOption || name == #setLocalFlutterOption) {
      return Future<void>.value();
    }
    if (name == #isDisableAb ||
        name == #isDisableAccount ||
        name == #isDisableGroupPanel ||
        name == #mainCurrentIsWayland ||
        name == #mainHasFileClipboard ||
        name == #sessionIsMultiUiSession ||
        name == #sessionGetToggleOptionSync) {
      return false;
    }
    if (name == #versionToNumber || name == #peerGetSessionsCount) {
      return 0;
    }
    return null;
  }
}

Widget _resourceToolbar(
  FFI ffi, {
  required bool vertical,
  bool pinned = false,
  ValueChanged<bool>? onMenuFocusChanged,
}) {
  final state = ToolbarState()
    ..initialized.value = true
    ..vertical.value = vertical;
  if (pinned) unawaited(state.setPin(true));
  return MaterialApp(
    navigatorKey: globalKey,
    theme: MyTheme.lightTheme,
    home: Scaffold(
      body: MultiProvider(
        providers: [
          ChangeNotifierProvider.value(value: ffi.ffiModel),
          ChangeNotifierProvider.value(value: ffi.imageModel),
          ChangeNotifierProvider.value(value: ffi.cursorModel),
          ChangeNotifierProvider.value(value: ffi.canvasModel),
          ChangeNotifierProvider.value(value: ffi.recordingModel),
        ],
        child: RemoteToolbar(
          id: ffi.id,
          ffi: ffi,
          state: state,
          onEnterOrLeaveImageSetter: (_, __) {},
          onEnterOrLeaveImageCleaner: (_) {},
          onImagePointerStateSetter: (_, __) {},
          onImagePointerStateCleaner: (_) {},
          onWindowPointerStateSetter: (_, __) {},
          onWindowPointerStateCleaner: (_) {},
          onMenuFocusChanged: onMenuFocusChanged ?? (_) {},
          onCloseConnection: () {},
          setRemoteState: (_) {},
        ),
      ),
    ),
  );
}

void main() {
  late _TestRustadminImpl testImpl;

  setUpAll(() {
    isTest = true;
    testImpl = _TestRustadminImpl();
    platformFFI.initForTest(testImpl);
  });

  setUp(() {
    testImpl.resourceModes[false] = kResourceModeNormal;
    testImpl.resourceModes[true] = kResourceModeNormal;
    testImpl.resourceModeReads.clear();
    testImpl.resourceModeWrites.clear();
    testImpl.failResourceModeWrites = false;
    testImpl.codecPreferenceWrites.clear();
    testImpl.codecPreferenceChanges = 0;
    testImpl.sharedViewerCommands.clear();
    testImpl.sharedViewerBulkCommands.clear();
    testImpl.alternativeCodecs = '{}';
    testImpl.alternativeCodecsResponse = null;
  });

  test('shared remote page initializes the native input source', () {
    final callsBefore = testImpl.initInputSourceCalls;

    initializeDesktopRemoteInputSource();

    expect(testImpl.initInputSourceCalls, callsBefore + 1);
    expect(stateGlobal.getInputSource(), 'Input source 1');
  });

  test('pointer-down recovery only rearms a missed non-Windows enter', () {
    expect(
      shouldRearmDesktopRemoteInputOnPointerDown(
        isWindowsPlatform: false,
        cursorOverImage: false,
      ),
      isTrue,
    );
    expect(
      shouldRearmDesktopRemoteInputOnPointerDown(
        isWindowsPlatform: false,
        cursorOverImage: true,
      ),
      isFalse,
    );
    expect(
      shouldRearmDesktopRemoteInputOnPointerDown(
        isWindowsPlatform: true,
        cursorOverImage: false,
      ),
      isFalse,
    );
  });

  for (final vertical in [false, true]) {
    testWidgets(
      'toolbar button artwork and backgrounds are centered (vertical: $vertical)',
      (tester) async {
        const peerId = 'toolbar-button-layout-peer';
        initSharedStates(peerId);
        addTearDown(() => removeSharedStates(peerId));
        testImpl.toolbarOrientation = vertical ? 'vertical' : '';
        addTearDown(() => testImpl.toolbarOrientation = '');
        final ffi = FFI(null)..id = peerId;
        addTearDown(ffi.inputModel.disposeRelativeMouseMode);

        await tester.pumpWidget(
          _resourceToolbar(ffi, vertical: vertical, pinned: true),
        );
        await tester.pumpAndSettle();

        double crossAxis(Offset center) => vertical ? center.dx : center.dy;
        final centerLine =
            crossAxis(tester.getCenter(find.byIcon(Icons.drag_indicator)));
        for (final (artwork, color) in [
          (find.byIcon(Icons.bug_report_outlined), MyTheme.button),
          (find.byIcon(Icons.expand_less), Colors.grey[800]),
        ]) {
          expect(
            crossAxis(tester.getCenter(artwork)),
            closeTo(centerLine, 0.01),
          );
          final surface = find.ancestor(
            of: artwork,
            matching: find.byWidgetPredicate(
              (widget) => widget is Material && widget.color == color,
            ),
          );
          expect(surface, findsOneWidget);
          expect(tester.getSize(surface), const Size.square(32));
          expect(tester.getCenter(artwork), tester.getCenter(surface));
        }

        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pumpAndSettle();
      },
      variant: TargetPlatformVariant.desktop(),
    );

    testWidgets(
      'resource submenus retain selections and independent writes (vertical: $vertical)',
      (tester) async {
        await tester.binding.setSurfaceSize(const Size(1600, 1000));
        addTearDown(() => tester.binding.setSurfaceSize(null));
        const peerId = 'toolbar-resource-mode-peer';
        initSharedStates(peerId);
        addTearDown(() => removeSharedStates(peerId));
        testImpl.toolbarOrientation = vertical ? 'vertical' : '';
        addTearDown(() => testImpl.toolbarOrientation = '');
        testImpl.resourceModes[false] = kResourceModeLowPower;
        testImpl.resourceModes[true] = kResourceModeMinimizeGpu;
        final ffi = FFI(null)..id = peerId;
        addTearDown(ffi.inputModel.disposeRelativeMouseMode);
        ffi.ffiModel.pi
          ..platform = kPeerPlatformWindows
          ..platformAdditions = {
            kSupportResourceModePlatformAddition: true,
            kPlatformAdditionsSupportCaptureBackend: true,
          };
        final menuFocusChanges = <bool>[];
        await tester.pumpWidget(_resourceToolbar(
          ffi,
          vertical: vertical,
          onMenuFocusChanged: menuFocusChanges.add,
        ));
        await tester.pumpAndSettle();
        await tester.tap(find.byTooltip('Control Actions'));
        await tester.pumpAndSettle();
        expect(find.text('Resource mode'), findsNothing);
        expect(find.byType(AlertDialog), findsNothing);

        Future<void> openDisplay() async {
          await tester.tap(find.byTooltip('Display Settings'));
          await tester.pumpAndSettle();
        }

        Future<void> openMode(String label) async {
          await openDisplay();
          await tester.tap(find.text('Resource mode'));
          await tester.pumpAndSettle();
          expect(find.text('Local viewer'), findsOneWidget);
          expect(find.text('Remote host'), findsOneWidget);
          await tester.tap(find.text(label));
          await tester.pumpAndSettle();
        }

        void expectSelected(String selected) {
          final radios = tester
              .widgetList<RadioMenuButton<String>>(
                find.byType(RadioMenuButton<String>),
              )
              .where((radio) => resourceModeValues.contains(radio.value))
              .toList();
          expect(
            radios.map((radio) => radio.value),
            resourceModeChoices.map((choice) => choice.value),
          );
          expect(radios.map((radio) => radio.groupValue), everyElement(selected));
          expect(
            radios.where((radio) => radio.value == radio.groupValue).single.value,
            selected,
          );
          expect(radios.every((radio) => radio.closeOnActivate), isTrue);
          expect(find.byType(AlertDialog), findsNothing);
        }

        await openDisplay();
        final labels = tester
            .widgetList<SubmenuButton>(find.byType(SubmenuButton))
            .map((menu) => menu.child)
            .whereType<Text>()
            .map((label) => label.data)
            .toList();
        final decoderIndex = labels.indexOf('Decoder');
        expect(decoderIndex, greaterThanOrEqualTo(0));
        expect(
          labels.sublist(decoderIndex, decoderIndex + 3),
          ['Decoder', 'Resource mode', 'Capture'],
        );
        await tester.tap(find.text('Resource mode'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Local viewer'));
        await tester.pumpAndSettle();
        expectSelected(kResourceModeLowPower);
        expect(menuFocusChanges, [true]);

        for (final choice in resourceModeChoices) {
          await tester.tap(find.text(choice.label));
          await tester.pumpAndSettle();
          expect(testImpl.resourceModes[false], choice.value);
          expect(testImpl.resourceModes[true], kResourceModeMinimizeGpu);
          expect(testImpl.resourceModeWrites.last, (
            sessionId: ffi.sessionId,
            mode: choice.value,
            remote: false,
          ));
          expect(find.text('Local viewer'), findsNothing);
          expect(menuFocusChanges.last, isFalse);
          await openMode('Local viewer');
          expectSelected(choice.value);
        }
        expect(testImpl.resourceModeWrites.length, 3);
        expect(
          testImpl.resourceModeWrites.every((write) => !write.remote),
          isTrue,
        );
        await tester.tapAt(const Offset(1590, 990));
        await tester.pumpAndSettle();

        await openMode('Remote host');
        expectSelected(kResourceModeMinimizeGpu);
        for (final choice in resourceModeChoices) {
          await tester.tap(find.text(choice.label));
          await tester.pumpAndSettle();
          expect(testImpl.resourceModes[true], choice.value);
          expect(testImpl.resourceModes[false], kResourceModeMinimizeGpu);
          expect(testImpl.resourceModeWrites.last, (
            sessionId: ffi.sessionId,
            mode: choice.value,
            remote: true,
          ));
          await openMode('Remote host');
          expectSelected(choice.value);
        }
        expect(testImpl.resourceModeWrites.length, 6);
        expect(
          testImpl.resourceModeWrites.skip(3).every((write) => write.remote),
          isTrue,
        );
        await tester.tapAt(const Offset(1590, 990));
        await tester.pumpAndSettle();
        testImpl.failResourceModeWrites = true;
        await openMode('Local viewer');
        await tester.tap(find.text('Normal'));
        await tester.pumpAndSettle();
        expect(testImpl.resourceModes[false], kResourceModeMinimizeGpu);
        expect(testImpl.resourceModes[true], kResourceModeMinimizeGpu);
        await openMode('Local viewer');
        expectSelected(kResourceModeMinimizeGpu);
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pumpAndSettle();
      },
    );
  }

  for (final capability in [null, false]) {
    testWidgets(
      'resource mode omits remote host without support ($capability)',
      (tester) async {
        const peerId = 'toolbar-legacy-resource-peer';
        initSharedStates(peerId);
        addTearDown(() => removeSharedStates(peerId));
        final ffi = FFI(null)..id = peerId;
        addTearDown(ffi.inputModel.disposeRelativeMouseMode);
        if (capability != null) {
          ffi.ffiModel.pi.platformAdditions[
              kSupportResourceModePlatformAddition] = capability;
        }
        await tester.pumpWidget(_resourceToolbar(ffi, vertical: false));
        await tester.pumpAndSettle();
        await tester.tap(find.byTooltip('Display Settings'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Resource mode'));
        await tester.pumpAndSettle();
        expect(find.text('Remote host'), findsNothing);
        expect(find.text('Local viewer'), findsOneWidget);
        await tester.tap(find.text('Local viewer'));
        await tester.pumpAndSettle();
        expect(find.text('Normal'), findsOneWidget);
        expect(find.text('Low power'), findsOneWidget);
        expect(find.text('Minimize GPU'), findsOneWidget);
        expect(testImpl.resourceModeReads, isNotEmpty);
        expect(testImpl.resourceModeReads, everyElement(false));
        expect(testImpl.resourceModeWrites, isEmpty);
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pumpAndSettle();
      },
    );
  }

  for (final connType in [ConnType.viewCamera, ConnType.fileTransfer]) {
    testWidgets('resource mode is absent for $connType', (tester) async {
      const peerId = 'toolbar-nondesktop-resource-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      final ffi = FFI(null)
        ..id = peerId
        ..connType = connType;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      ffi.ffiModel.pi.platformAdditions[
          kSupportResourceModePlatformAddition] = true;
      await tester.pumpWidget(_resourceToolbar(ffi, vertical: false));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Display Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Resource mode'), findsNothing);
      expect(testImpl.resourceModeReads, isEmpty);
      expect(testImpl.resourceModeWrites, isEmpty);
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    });
  }

  testWidgets(
    'shared viewer menu marks self and dispatches the selected viewer',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      await listener({
        'name': 'shared_viewers',
        'data': jsonEncode({
          'self_id': 12,
          'can_disconnect': true,
          'viewers': [
            {'id': 12, 'name': 'Home PC'},
            {'id': 17, 'name': 'MacBook'},
            {'id': 21, 'name': 'MacBook'},
          ],
        }),
      });
      await tester.pumpAndSettle();

      expect(find.byTooltip('Connected viewers'), findsOneWidget);
      final people = find.byIcon(Icons.people_alt_outlined);
      final debug = find.byIcon(Icons.bug_report_outlined);
      expect(tester.getSize(people), const Size.square(24));
      expect(tester.getSize(debug), const Size.square(24));
      expect(tester.getSize(find.byTooltip('Connected viewers')), const Size.square(32));
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      expect(find.text('Connected viewers (3)'), findsOneWidget);
      expect(find.text('This connection'), findsOneWidget);
      expect(find.text('MacBook (#17)'), findsOneWidget);
      expect(find.text('MacBook (#21)'), findsOneWidget);

      await tester.tap(find.text('MacBook (#17)'));
      await tester.pumpAndSettle();
      expect(find.text('Disconnect'), findsOneWidget);
      await tester.tap(find.text('Disconnect'));
      await tester.pumpAndSettle();
      expect(find.text('Disconnect MacBook (#17)?'), findsOneWidget);
      expect(find.text('Your connection will stay open.'), findsOneWidget);
      expect(find.text('Cancel'), findsOneWidget);
      await tester.tap(find.widgetWithText(ElevatedButton, 'Disconnect'));
      await tester.pumpAndSettle();
      expect(testImpl.sharedViewerCommands, [17]);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets(
    'shared viewer menu rechecks authorization and liveness before disconnect',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-stale-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      Future<void> applySnapshot({
        required bool canDisconnect,
        required List<Map<String, Object>> viewers,
      }) async {
        await listener({
          'name': 'shared_viewers',
          'data': jsonEncode({
            'self_id': 12,
            'can_disconnect': canDisconnect,
            'viewers': viewers,
          }),
        });
        await tester.pumpAndSettle();
      }

      await applySnapshot(
        canDisconnect: true,
        viewers: [
          {'id': 12, 'name': 'Home PC'},
          {'id': 17, 'name': 'MacBook'},
        ],
      );
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('MacBook'));
      await tester.pumpAndSettle();

      // An open menu must not retain disconnect authority after a live update.
      await applySnapshot(
        canDisconnect: false,
        viewers: [
          {'id': 12, 'name': 'Home PC'},
          {'id': 17, 'name': 'MacBook'},
        ],
      );
      final action = find.text('Disconnect');
      if (action.evaluate().isNotEmpty) {
        await tester.tap(action);
        await tester.pumpAndSettle();
      }
      expect(testImpl.sharedViewerCommands, isEmpty);

      await applySnapshot(canDisconnect: false, viewers: []);
      expect(find.byTooltip('Connected viewers'), findsNothing);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets('mobile viewer list updates and uses the same disconnect gate', (
    tester,
  ) async {
    const peerId = 'mobile-shared-viewers-peer';
    final ffi = FFI(null)..id = peerId;
    addTearDown(ffi.inputModel.disposeRelativeMouseMode);
    var reachedRemoteCanvas = false;
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: Scaffold(
        body: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: () => reachedRemoteCanvas = true,
          child: Align(
            alignment: Alignment.topLeft,
            child: TextButton(
              onPressed: () => unawaited(showSharedViewersDialog(ffi)),
              child: const Text('Connected viewers'),
            ),
          ),
        ),
      ),
    ));

    final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
    Future<void> setRoster(bool canDisconnect, {bool showOther = true}) async {
      await listener({
        'name': 'shared_viewers',
        'data': jsonEncode({
          'self_id': 12,
          'can_disconnect': canDisconnect,
          'viewers': [
            {'id': 12, 'name': 'Phone'},
            if (showOther) {'id': 17, 'name': 'Laptop'},
          ],
        }),
      });
      await tester.pumpAndSettle();
    }

    await setRoster(false);
    await tester.tap(find.text('Connected viewers'));
    await tester.pumpAndSettle();
    final sheet = find.byKey(const Key('mobile-menu-sheet'));
    expect(sheet, findsOneWidget);
    await tester.tapAt(const Offset(400, 60));
    expect(reachedRemoteCanvas, isFalse);
    expect(find.text('Connected viewers (2)'), findsOneWidget);
    expect(find.text('This connection'), findsOneWidget);
    expect(find.text('Laptop'), findsOneWidget);
    expect(find.byTooltip('Disconnect Laptop?'), findsNothing);

    await setRoster(true);
    await tester.tap(find.byTooltip('Disconnect Laptop?'));
    await tester.pumpAndSettle();
    expect(sheet, findsNothing);
    expect(find.text('Disconnect Laptop?'), findsOneWidget);
    expect(testImpl.sharedViewerCommands, isEmpty);

    await setRoster(false);
    await tester.tap(find.text('Disconnect'));
    expect(testImpl.sharedViewerCommands, isEmpty);
    await BackButtonInterceptor.popRoute();
    await tester.pumpAndSettle();
    expect(sheet, findsOneWidget);
    expect(find.byTooltip('Disconnect Laptop?'), findsNothing);

    await setRoster(true);
    await tester.tap(find.byTooltip('Disconnect Laptop?'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Disconnect'));
    await tester.pumpAndSettle();
    expect(testImpl.sharedViewerCommands, [17]);

    await setRoster(true, showOther: false);
    expect(find.text('Connected viewers (1)'), findsOneWidget);
    expect(find.text('Laptop'), findsNothing);
    await tester.tap(find.byKey(const Key('mobile-menu-sheet-close')));
    await tester.pumpAndSettle();
    expect(sheet, findsNothing);

    await setRoster(true);
    await tester.tap(find.text('Connected viewers'));
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Disconnect Laptop?'));
    await tester.pumpAndSettle();
    ffi.dialogManager.dismissAll();
    await tester.pumpAndSettle();
    expect(sheet, findsNothing);
    expect(ffi.dialogManager.hasOpenDialogs, isFalse);
    expect(tester.takeException(), isNull);
  }, variant: TargetPlatformVariant({TargetPlatform.android, TargetPlatform.iOS}));

  testWidgets(
    'shared viewer menu confirms bulk disconnect and refreshes its roster',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-bulk-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      addTearDown(ffi.dialogManager.dismissAll);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      Future<void> applySnapshot(List<Map<String, Object>> viewers) async {
        await listener({
          'name': 'shared_viewers',
          'data': jsonEncode({
            'self_id': 12,
            'can_disconnect': true,
            'supports_disconnect_others': true,
            'viewers': viewers,
          }),
        });
        await tester.pumpAndSettle();
      }

      await applySnapshot([
        {'id': 12, 'name': 'Home PC'},
        {'id': 17, 'name': 'MacBook'},
      ]);
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Disconnect Other'));
      await tester.pumpAndSettle();
      expect(find.text('Disconnect all other viewers?'), findsOneWidget);
      expect(find.text('Viewers to disconnect (1)'), findsOneWidget);
      expect(find.text('Your connection will stay open.'), findsOneWidget);
      await tester.tap(find.widgetWithText(OutlinedButton, 'Cancel'));
      await tester.pumpAndSettle();
      expect(testImpl.sharedViewerBulkCommands, isEmpty);
      expect(testImpl.sharedViewerCommands, isEmpty);

      // An unrelated viewer can join while the confirmation is open. The
      // command must still apply to the current session, not the old menu.
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Disconnect Other'));
      await tester.pumpAndSettle();
      await applySnapshot([
        {'id': 12, 'name': 'Home PC'},
        {'id': 17, 'name': 'MacBook'},
        {'id': 21, 'name': 'Office PC'},
      ]);
      expect(find.text('Disconnect all other viewers?'), findsOneWidget);
      expect(find.text('Viewers to disconnect (2)'), findsOneWidget);
      await tester.tap(find.widgetWithText(ElevatedButton, 'Disconnect'));
      await tester.pumpAndSettle();
      expect(testImpl.sharedViewerBulkCommands, [ffi.sessionId]);
      expect(testImpl.sharedViewerCommands, isEmpty);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets(
    'shared viewer confirmation disables after the selected viewer leaves',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-target-left-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      addTearDown(ffi.dialogManager.dismissAll);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      Future<void> applySnapshot(List<Map<String, Object>> viewers) async {
        await listener({
          'name': 'shared_viewers',
          'data': jsonEncode({
            'self_id': 12,
            'can_disconnect': true,
            'viewers': viewers,
          }),
        });
        await tester.pumpAndSettle();
      }

      await applySnapshot([
        {'id': 12, 'name': 'Home PC'},
        {'id': 17, 'name': 'MacBook'},
      ]);
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('MacBook'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Disconnect'));
      await tester.pumpAndSettle();
      expect(find.text('Disconnect MacBook?'), findsOneWidget);

      await applySnapshot([
        {'id': 12, 'name': 'Home PC'},
      ]);
      final confirmButton = find.widgetWithText(ElevatedButton, 'Disconnect');
      expect(tester.widget<ElevatedButton>(confirmButton).onPressed, isNull);
      await tester.tap(confirmButton);
      await tester.pumpAndSettle();
      expect(testImpl.sharedViewerCommands, isEmpty);
      expect(testImpl.sharedViewerBulkCommands, isEmpty);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets(
    'shared viewer menu falls back to targeted disconnects on old hosts',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-legacy-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      addTearDown(ffi.dialogManager.dismissAll);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      await listener({
        'name': 'shared_viewers',
        'data': jsonEncode({
          'self_id': 12,
          'can_disconnect': true,
          'supports_disconnect_others': false,
          'viewers': [
            {'id': 12, 'name': 'Home PC'},
            {'id': 17, 'name': 'MacBook'},
            {'id': 21, 'name': 'Office PC'},
          ],
        }),
      });
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Disconnect Other'));
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(ElevatedButton, 'Disconnect'));
      await tester.pumpAndSettle();

      expect(testImpl.sharedViewerBulkCommands, isEmpty);
      expect(testImpl.sharedViewerCommands, containsAll(<int>[17, 21]));
      expect(testImpl.sharedViewerCommands, hasLength(2));

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets(
    'shared viewer menu hides for one viewer, and non-admin cannot disconnect',
    (tester) async {
      const peerId = 'toolbar-shared-viewers-visibility-peer';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.toolbarDragY = '0.5';
      addTearDown(() => testImpl.toolbarDragY = '');
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);
      await tester.pumpWidget(
        _resourceToolbar(ffi, vertical: false, pinned: true),
      );
      await tester.pumpAndSettle();

      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      await listener({
        'name': 'shared_viewers',
        'data': jsonEncode({
          'self_id': 12,
          'can_disconnect': false,
          'viewers': [
            {'id': 12, 'name': 'Home PC'},
          ],
        }),
      });
      await tester.pumpAndSettle();
      expect(find.byTooltip('Connected viewers'), findsNothing);

      await listener({
        'name': 'shared_viewers',
        'data': jsonEncode({
          'self_id': 12,
          'can_disconnect': false,
          'viewers': [
            {'id': 12, 'name': 'Home PC'},
            {'id': 17, 'name': 'MacBook'},
          ],
        }),
      });
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Connected viewers'));
      await tester.pumpAndSettle();
      expect(find.text('MacBook'), findsOneWidget);
      expect(find.text('Disconnect Other'), findsNothing);
      expect(testImpl.sharedViewerCommands, isEmpty);

      // A reconnect/disconnect cleanup must remove the shared control too.
      ffi.ffiModel.clear();
      await tester.pumpAndSettle();
      expect(find.byTooltip('Connected viewers'), findsNothing);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  testWidgets(
    'open decoder menu refreshes host capabilities without reopening',
    (tester) async {
      const peerId = 'toolbar-codec-capabilities-peer';
      const unavailableCodecs =
          '{"vp8":true,"vp9":true,"av1":true,"av1Hw":true,"av1Sw":true,'
          '"h264Sw":false,"h264Hw":false,"requestH264Hq":false,'
          '"h265Sw":false,"h265Hw":false,"requestH265Hq":false}';
      const availableCodecs =
          '{"vp8":true,"vp9":true,"av1":true,"av1Hw":true,"av1Sw":true,'
          '"h264Sw":false,"h264Hw":true,"requestH264Hq":true,'
          '"h265Sw":false,"h265Hw":true,"requestH265Hq":true}';
      initSharedStates(peerId);
      addTearDown(() => removeSharedStates(peerId));
      testImpl.alternativeCodecs = unavailableCodecs;
      final ffi = FFI(null)..id = peerId;
      addTearDown(ffi.inputModel.disposeRelativeMouseMode);

      await tester.pumpWidget(_resourceToolbar(ffi, vertical: false));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Display Settings'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Decoder'));
      await tester.pumpAndSettle();

      void expectDisabledCodec(String label) {
        final labelFinder = find.text(label);
        expect(labelFinder, findsOneWidget);
        final labelText = tester.widget<Text>(labelFinder);
        expect(
          labelText.style?.color,
          Theme.of(tester.element(labelFinder)).disabledColor,
        );
      }

      expectDisabledCodec('H264');
      expectDisabledCodec('H265');

      final response = Completer<String>();
      testImpl.alternativeCodecsResponse = response;
      final listener = ffi.ffiModel.startEventListener(ffi.sessionId, peerId);
      await listener({'name': 'update_codec_capabilities'});
      await tester.pump();

      // Keep the old choices visible while the capability request is pending.
      expectDisabledCodec('H264');
      expectDisabledCodec('H265');

      testImpl.alternativeCodecs = availableCodecs;
      response.complete(availableCodecs);
      testImpl.alternativeCodecsResponse = null;
      await tester.pumpAndSettle();

      expect(tester.widget<Text>(find.text('H264')).style?.color, isNull);
      expect(tester.widget<Text>(find.text('H265')).style?.color, isNull);
      await tester.tap(find.text('H264'));
      await tester.pumpAndSettle();
      expect(testImpl.codecPreferenceWrites, contains('h264'));
      expect(testImpl.codecPreferenceChanges, 1);
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant.desktop(),
  );

  for (final inline in [false, true]) {
    for (final vertical in [false, true]) {
      testWidgets(
        'desktop monitor labels retain capture targets (inline: $inline, vertical: $vertical)',
        (tester) async {
          const peerId = 'toolbar-monitor-test-peer';
          initSharedStates(peerId);
          addTearDown(() => removeSharedStates(peerId));
          testImpl.showMonitorsToolbar = inline;
          testImpl.toolbarOrientation = vertical ? 'vertical' : '';
          testImpl.switchedDisplays.clear();
          addTearDown(() {
            testImpl.showMonitorsToolbar = false;
            testImpl.toolbarOrientation = '';
          });
          final ffi = FFI(null)
            ..id = peerId
            ..connType = ConnType.viewCamera;
          addTearDown(ffi.inputModel.disposeRelativeMouseMode);
          final pi = ffi.ffiModel.pi;
          pi.platform = 'Windows';
          pi.displays.addAll([
            Display()..name = r'\\.\DISPLAY1'..x = 1920,
            Display()..name = r'\\.\DISPLAY2'..x = -1920,
            Display()..name = r'\\.\DISPLAY3',
          ]);
          pi.updatePrimaryDisplay(reportedPrimary: 2);
          pi.currentDisplay = pi.primaryDisplay;
          CurrentDisplayState.find(peerId).value = pi.currentDisplay;
          pi.displaysCount.value = pi.displays.length;
          await tester.pumpWidget(MaterialApp(
            theme: MyTheme.lightTheme,
            home: Scaffold(
              body: MultiProvider(
                providers: [
                  ChangeNotifierProvider.value(value: ffi.ffiModel),
                  ChangeNotifierProvider.value(value: ffi.imageModel),
                  ChangeNotifierProvider.value(value: ffi.cursorModel),
                  ChangeNotifierProvider.value(value: ffi.canvasModel),
                  ChangeNotifierProvider.value(value: ffi.recordingModel),
                ],
                child: RemoteToolbar(
                  id: peerId,
                  ffi: ffi,
                  state: ToolbarState()
                    ..initialized.value = true
                    ..vertical.value = vertical,
                  onEnterOrLeaveImageSetter: (_, __) {},
                  onEnterOrLeaveImageCleaner: (_) {},
                  onImagePointerStateSetter: (_, __) {},
                  onImagePointerStateCleaner: (_) {},
                  onWindowPointerStateSetter: (_, __) {},
                  onWindowPointerStateCleaner: (_) {},
                  onMenuFocusChanged: (_) {},
                  onCloseConnection: () {},
                  setRemoteState: (_) {},
                ),
              ),
            ),
          ));
          await tester.pumpAndSettle();
          if (!inline) {
            // The miniature layout uses the same labels as the picker.
            final map = find.byTooltip('Select Monitor');
            expect(
              tester.widgetList<Text>(find.descendant(of: map, matching: find.byType(Text)))
                  .map((text) => text.data),
              vertical ? ['1', '2', '3'] : ['3', '1', '2'],
            );
            await tester.tap(map);
            await tester.pumpAndSettle();
          }
          for (var i = 0; i < 3; i++) {
            expect(find.descendant(
              of: find.byKey(ValueKey('remote-monitor-$i')),
              matching: find.text(['3', '1', '2'][i]),
            ), findsOneWidget);
          }
          double position(int i) {
            final center = tester.getCenter(find.byKey(ValueKey('remote-monitor-$i')));
            return inline && vertical ? center.dy : center.dx;
          }
          expect(position(1), lessThan(position(2)));
          expect(position(2), lessThan(position(0)));
          expect(pi.currentDisplay, 2);
          await tester.tap(find.byKey(const ValueKey('remote-monitor-1')));
          await tester.pumpAndSettle();
          expect(testImpl.switchedDisplays, [[1]]);
          expect(pi.currentDisplay, 1);
          expect(CurrentDisplayState.find(peerId).value, 1);
          expect(pi.displays.map((d) => d.name),
              [r'\\.\DISPLAY1', r'\\.\DISPLAY2', r'\\.\DISPLAY3']);
          if (inline) {
            // Reordering at the same count must rebuild the button sequence.
            pi.displays[0] = Display()..name = r'\\.\DISPLAY1'..x = -3840;
            await tester.pumpAndSettle();
            expect(position(0), lessThan(position(1)));
            expect(position(1), lessThan(position(2)));
            expect(pi.currentDisplay, 1);
          }
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
        },
      );
    }
  }

  for (final vertical in [false, true]) {
    for (final waitForReveal in [false, true]) {
      testWidgets(
        'hidden toolbar receives first physical click (vertical: $vertical, wait: $waitForReveal)',
        (tester) async {
          const peerId = 'toolbar-physical-reveal-peer';
          initSharedStates(peerId);
          addTearDown(() => removeSharedStates(peerId));
          final state = ToolbarState()
            ..initialized.value = true
            ..vertical.value = vertical;
          final ffi = FFI(null)
            ..id = peerId
            ..connType = ConnType.viewCamera;
          addTearDown(ffi.inputModel.disposeRelativeMouseMode);
          ToolbarWindowPointerHandler? windowPointer;
          var remoteDowns = 0;
          final menuFocusChanges = <bool>[];
          await tester.pumpWidget(
            MaterialApp(
              theme: MyTheme.lightTheme,
              home: Scaffold(
                body: MultiProvider(
                  providers: [
                    ChangeNotifierProvider.value(value: ffi.ffiModel),
                    ChangeNotifierProvider.value(value: ffi.imageModel),
                    ChangeNotifierProvider.value(value: ffi.cursorModel),
                    ChangeNotifierProvider.value(value: ffi.canvasModel),
                    ChangeNotifierProvider.value(value: ffi.recordingModel),
                  ],
                  child: MouseRegion(
                    onEnter: (event) =>
                        windowPointer?.call(event.localPosition),
                    onHover: (event) =>
                        windowPointer?.call(event.localPosition),
                    onExit: (_) => windowPointer?.call(null),
                    child: Stack(
                      children: [
                        Positioned.fill(
                          child: Listener(
                            behavior: HitTestBehavior.opaque,
                            onPointerDown: (_) => remoteDowns++,
                          ),
                        ),
                        // Real sessions mount the toolbar inside a nested Overlay.
                        Overlay(
                          initialEntries: [
                            OverlayEntry(
                              builder: (context) => RemoteToolbar(
                                id: peerId,
                                ffi: ffi,
                                state: state,
                                onEnterOrLeaveImageSetter: (_, __) {},
                                onEnterOrLeaveImageCleaner: (_) {},
                                onImagePointerStateSetter: (_, __) {},
                                onImagePointerStateCleaner: (_) {},
                                onWindowPointerStateSetter: (_, handler) =>
                                    windowPointer = handler,
                                onWindowPointerStateCleaner: (_) =>
                                    windowPointer = null,
                                onMenuFocusChanged: menuFocusChanges.add,
                                onCloseConnection: () {},
                                setRemoteState: (_) {},
                              ),
                            ),
                          ],
                        ),
                      ],
                    ),
                  ),
                ),
              ),
            ),
          );
          await tester.pumpAndSettle();
          final target = find.byTooltip('Display Settings');
          final center = tester.getCenter(target);
          final mouse = await tester.createGesture(
            kind: PointerDeviceKind.mouse,
          );
          await mouse.addPointer(location: const Offset(780, 550));
          await mouse.moveTo(const Offset(779, 550));
          await tester.pump(const Duration(seconds: 6));
          await tester.pump(const Duration(milliseconds: 300));
          expect(target.hitTestable(), findsNothing);

          await mouse.moveTo(center);
          if (waitForReveal) {
            await tester.pumpAndSettle();
            await tester.pump(const Duration(seconds: 1));
            expect(target.hitTestable(), findsOneWidget);
          }
          await mouse.down(center);
          await tester.pump(const Duration(milliseconds: 16));
          await mouse.up();
          await tester.pumpAndSettle();
          expect(find.text('Scale original'), findsOneWidget);
          expect(
            remoteDowns,
            0,
            reason: 'a toolbar activation must not reach the remote desktop',
          );
          expect(menuFocusChanges.last, isTrue);
          await mouse.removePointer();
          await tester.pumpWidget(const SizedBox.shrink());
          await tester.pumpAndSettle();
        },
        variant: TargetPlatformVariant.desktop(),
      );
    }
  }

  testWidgets('an open toolbar menu blocks remote canvas focus stealing', (
    tester,
  ) async {
    const peerId = 'toolbar-focus-test-peer';
    initSharedStates(peerId);
    addTearDown(() => removeSharedStates(peerId));
    testImpl.toolbarDragX = '0.0';
    testImpl.toolbarOrientation = 'vertical';
    testImpl.qualityMonitorVisible = false;
    addTearDown(() {
      testImpl.toolbarDragX = '';
      testImpl.toolbarOrientation = '';
      testImpl.qualityMonitorVisible = false;
    });

    final rawKeyFocusNode = FocusNode(debugLabel: 'testRawKeyFocusNode');
    addTearDown(rawKeyFocusNode.dispose);

    final state = ToolbarState()..initialized.value = true;
    final ffi = FFI(null)
      ..id = peerId
      ..connType = ConnType.viewCamera;
    final menuFocusChanges = <bool>[];
    var closeCount = 0;
    var showToolbar = true;
    late StateSetter rebuildRemotePage;
    late ToolbarWindowPointerHandler windowPointer;

    await tester.pumpWidget(
      MaterialApp(
        theme: MyTheme.lightTheme,
        home: Scaffold(
          body: StatefulBuilder(
            builder: (context, setState) {
              rebuildRemotePage = setState;
              return Stack(
                children: [
                  Positioned.fill(
                    child: RawKeyFocusScope(
                      focusNode: rawKeyFocusNode,
                      inputModel: ffi.inputModel,
                      child: const SizedBox.expand(),
                    ),
                  ),
                  MultiProvider(
                    providers: [
                      ChangeNotifierProvider.value(value: ffi.ffiModel),
                      ChangeNotifierProvider.value(value: ffi.imageModel),
                      ChangeNotifierProvider.value(value: ffi.cursorModel),
                      ChangeNotifierProvider.value(value: ffi.canvasModel),
                      ChangeNotifierProvider.value(value: ffi.recordingModel),
                    ],
                    child: showToolbar
                        ? RemoteToolbar(
                            id: peerId,
                            ffi: ffi,
                            state: state,
                            onEnterOrLeaveImageSetter: (_, __) {},
                            onEnterOrLeaveImageCleaner: (_) {},
                            onImagePointerStateSetter: (_, __) {},
                            onImagePointerStateCleaner: (_) {},
                            onWindowPointerStateSetter: (_, handler) =>
                                windowPointer = handler,
                            onWindowPointerStateCleaner: (_) {},
                            onMenuFocusChanged: (menuOpen) {
                              menuFocusChanges.add(menuOpen);
                              rawKeyFocusNode.canRequestFocus = !menuOpen;
                            },
                            onCloseConnection: () => closeCount++,
                            setRemoteState: (_) {},
                          )
                        : const SizedBox.shrink(),
                  ),
                ],
              );
            },
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    rawKeyFocusNode.requestFocus();
    await tester.pump();
    expect(rawKeyFocusNode.hasFocus, isTrue);

    expect(find.text('QM'), findsOneWidget);
    final qmSurface = find.ancestor(
      of: find.text('QM'),
      matching: find.byWidgetPredicate(
        (widget) => widget is Material && widget.color == Colors.grey[800],
      ),
    );
    expect(
      tester.getSize(qmSurface),
      const Size.square(32),
      reason: 'QM must use the same stable square surface as toolbar icons',
    );
    expect(ffi.qualityMonitorModel.showListenable.value, isFalse);
    await tester.tap(find.text('QM'));
    await tester.pumpAndSettle();
    expect(ffi.qualityMonitorModel.showListenable.value, isTrue);
    await tester.tap(find.text('QM'));
    await tester.pumpAndSettle();
    expect(ffi.qualityMonitorModel.showListenable.value, isFalse);

    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true]);
    expect(rawKeyFocusNode.canRequestFocus, isFalse);
    expect(find.text('Scale original'), findsOneWidget);
    expect(find.text('Tabs in fullscreen'), findsOneWidget);

    final toolbarButtonRect = tester.getRect(
      find.byTooltip('Display Settings'),
    );
    final rootMenuItemRect = tester.getRect(find.text('Scale original'));
    expect(
      rootMenuItemRect.left,
      greaterThan(toolbarButtonRect.right),
      reason: 'a fresh left-side vertical toolbar must open menus to its right',
    );

    final imageQualityItem = find.text('Image Quality');
    final imageQualityRect = tester.getRect(imageQualityItem);
    await tester.tap(imageQualityItem, kind: PointerDeviceKind.mouse);
    await tester.pumpAndSettle();
    final submenuItemRect = tester.getRect(find.text('Good image quality'));
    expect(
      submenuItemRect.left,
      greaterThan(imageQualityRect.right),
      reason: 'vertical toolbar submenus must advance horizontally',
    );

    await tester.tap(
      find.byTooltip('Chat'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true]);
    expect(find.text('Scale original'), findsNothing);
    expect(find.text('Text chat'), findsOneWidget);

    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true]);
    expect(find.text('Scale original'), findsOneWidget);
    expect(find.text('Text chat'), findsNothing);

    rebuildRemotePage(() {});
    await tester.pump();

    expect(rawKeyFocusNode.canRequestFocus, isFalse);
    expect(find.text('Scale original'), findsOneWidget);

    rawKeyFocusNode.requestFocus();
    await tester.pump();

    expect(rawKeyFocusNode.hasFocus, isFalse);
    expect(find.text('Scale original'), findsOneWidget);

    await tester.tapAt(const Offset(10, 550), kind: PointerDeviceKind.mouse);
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true, false]);
    expect(rawKeyFocusNode.canRequestFocus, isTrue);
    expect(find.text('Scale original'), findsNothing);

    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();
    expect(find.text('Scale original'), findsOneWidget);

    // Flutter keeps MenuController.isOpen true until its asynchronous close
    // completion removes the overlay. Dispatch the next mouse activation in
    // that interval and verify that it reopens on the first activation.
    final groupController = tester
        .widget<RawMenuAnchorGroup>(find.byType(RawMenuAnchorGroup))
        .controller;
    groupController.close();
    expect(groupController.isOpen, isTrue);

    final menuButtonCenter = tester.getCenter(
      find.byTooltip('Display Settings'),
    );
    final pointer = TestPointer(91, PointerDeviceKind.mouse, 91);
    tester.binding.handlePointerEvent(
      pointer.addPointer(location: menuButtonCenter),
    );
    tester.binding.handlePointerEvent(pointer.down(menuButtonCenter));
    tester.binding.handlePointerEvent(pointer.up());
    tester.binding.handlePointerEvent(pointer.removePointer());
    await tester.pumpAndSettle();

    expect(find.text('Scale original'), findsOneWidget);

    await tester.tapAt(const Offset(10, 550), kind: PointerDeviceKind.mouse);
    await tester.pumpAndSettle();
    expect(menuFocusChanges, [true, false, true, false]);
    expect(find.text('Scale original'), findsNothing);

    await state.setPin(true);
    await tester.pump();
    await tester.pump(const Duration(seconds: 5));

    final dimmedMenuButton = find.byTooltip('Display Settings');
    AnimatedOpacity toolbarOpacity() => tester.widget<AnimatedOpacity>(
          find
              .ancestor(
                of: dimmedMenuButton,
                matching: find.byType(AnimatedOpacity),
              )
              .first,
        );
    expect(toolbarOpacity().opacity, lessThan(1.0));

    final gesture = await tester.startGesture(
      tester.getCenter(dimmedMenuButton),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pump();
    expect(toolbarOpacity().opacity, 1.0);
    expect(find.text('Scale original'), findsNothing);
    await gesture.up();
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true, false, true, false, true]);
    expect(find.text('Scale original'), findsOneWidget);

    await tester.tap(find.byTooltip('Close').hitTestable().first);
    await tester.pumpAndSettle();

    expect(menuFocusChanges, [true, false, true, false, true, false]);
    expect(find.text('Scale original'), findsNothing);
    expect(closeCount, 1);

    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();
    expect(find.text('Scale original'), findsOneWidget);

    // Rapid sibling intent must keep only the latest target without briefly
    // releasing the remote-input focus guard.
    await tester.tap(find.byTooltip('Chat'), kind: PointerDeviceKind.mouse);
    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();
    expect(find.text('Scale original'), findsOneWidget);
    expect(find.text('Text chat'), findsNothing);
    expect(menuFocusChanges.last, isTrue);

    // A non-menu toolbar action, including the detachable quality monitor,
    // must cancel all pending menu intent. Returning to the toolbar then opens
    // a menu on the first click.
    await tester.tap(find.text('QM'), kind: PointerDeviceKind.mouse);
    await tester.pumpAndSettle();
    expect(find.text('Scale original'), findsNothing);
    expect(ffi.qualityMonitorModel.showListenable.value, isTrue);
    expect(rawKeyFocusNode.canRequestFocus, isTrue);

    rawKeyFocusNode.unfocus();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await tester.pump();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await tester.pump();

    await tester.tap(
      find.byTooltip('Display Settings'),
      kind: PointerDeviceKind.mouse,
    );
    await tester.pumpAndSettle();
    expect(find.text('Scale original'), findsOneWidget);
    expect(rawKeyFocusNode.canRequestFocus, isFalse);

    // Exercise a click with a frame between down/up after repeated dim/reveal
    // cycles, for both toolbar orientations on every desktop platform variant.
    for (final vertical in [true, false]) {
      for (final pinned in [true, false]) {
        await tester.tapAt(const Offset(780, 550), kind: PointerDeviceKind.mouse);
        await tester.pumpAndSettle();
        state.vertical.value = vertical;
        await state.setPin(pinned);
        windowPointer(null);
        await tester.pump();
        final revealedButtonCenter = tester.getCenter(
          find.byTooltip('Display Settings'),
        );
        await tester.pump(const Duration(seconds: 6));
        // Let the hide transition finish; firing its timer alone leaves the
        // toolbar painted at its old position for the first animation frame.
        await tester.pump(const Duration(milliseconds: 300));
        if (pinned) {
          expect(toolbarOpacity().opacity, lessThan(1));
        } else {
          expect(find.byTooltip('Display Settings').hitTestable(), findsNothing);
          windowPointer(const Offset(8, 1));
          await tester.pump();
          // Click as soon as the first revealed frame is available. Waiting
          // for the slide animation would miss the hidden-toolbar regression.
        }
        final click = await tester.startGesture(
          revealedButtonCenter,
          kind: PointerDeviceKind.mouse,
        );
        await tester.pump(const Duration(milliseconds: 100));
        await click.up();
        await tester.pumpAndSettle();
        expect(
          find.text('Scale original'), findsOneWidget,
          reason: 'first click after dim/reveal: '
              'vertical=$vertical, pinned=$pinned',
        );
        expect(rawKeyFocusNode.canRequestFocus, isFalse);
        if (!pinned) {
          final toolbarRect = tester.getRect(find.ancestor(
            of: find.byTooltip('Display Settings'),
            matching: find.byType(ToolbarRevealTransition),
          ));
          final nearToolbar = vertical
              ? Offset(toolbarRect.right + state.revealZonePx / 2,
                  revealedButtonCenter.dy)
              : Offset(revealedButtonCenter.dx,
                  toolbarRect.bottom + state.revealZonePx / 2);
          expect(nearToolbar.dy, greaterThan(state.revealZonePx));
          await tester.tapAt(const Offset(780, 550),
              kind: PointerDeviceKind.mouse);
          await tester.pumpAndSettle();
          windowPointer(null);
          await tester.pump(const Duration(seconds: 6));
          await tester.pump(const Duration(milliseconds: 300));
          expect(find.byTooltip('Display Settings').hitTestable(), findsNothing);

          // The window hover callback must reveal near the resting toolbar,
          // not only at the top edge, without consuming an activation click.
          windowPointer(nearToolbar);
          await tester.pump();
          expect(find.byTooltip('Display Settings').hitTestable(), findsOneWidget);
          final nearClick = await tester.startGesture(
            revealedButtonCenter,
            kind: PointerDeviceKind.mouse,
          );
          await tester.pump();
          await nearClick.up();
          await tester.pumpAndSettle();
          expect(find.text('Scale original'), findsOneWidget);
          expect(rawKeyFocusNode.canRequestFocus, isFalse);
        }
      }
    }

    // Disposing the toolbar during an asynchronous group close must cancel the
    // coordinator generation and restore the remote-input focus gate.
    final disposingGroupController = tester
        .widget<RawMenuAnchorGroup>(find.byType(RawMenuAnchorGroup))
        .controller;
    disposingGroupController.close();
    expect(disposingGroupController.isOpen, isTrue);
    rebuildRemotePage(() => showToolbar = false);
    await tester.pumpAndSettle();

    expect(find.byTooltip('Display Settings'), findsNothing);
    expect(rawKeyFocusNode.canRequestFocus, isTrue);
    expect(tester.takeException(), isNull);
  }, variant: TargetPlatformVariant.desktop());
}
