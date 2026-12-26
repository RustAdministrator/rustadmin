import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/desktop_tab_page.dart';
import 'package:flutter_hbb/desktop/pages/file_manager_page.dart';
import 'package:flutter_hbb/desktop/session_tab.dart';
import 'package:flutter_hbb/desktop/widgets/tabbar_widget.dart';
import 'package:flutter_hbb/generated_bridge.dart'
    show EventToUI, EventToUI_Event, Rustadmin;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/utils/multi_window_manager.dart';
import 'package:flutter_test/flutter_test.dart' hide isWindows;
import 'package:get/get.dart';

class _Bindings implements Rustadmin {
  final sessions = <Invocation>[];
  final events = StreamController<EventToUI>();

  @override
  dynamic noSuchMethod(Invocation invocation) {
    switch (invocation.memberName) {
      case #sessionAddSync:
        sessions.add(invocation);
        return '';
      case #sessionStart:
        return events.stream;
      case #sessionClose:
        sessions.add(invocation);
        events.add(const EventToUI_Event('close'));
        return Future<void>.value();
      case #getNextTextureKey:
      case #getNextRenderTargetToken:
        return 1;
      case #sessionGetTrackpadSpeed:
        return Future<int?>.value(null);
      case #getDoubleClickTime:
        return 500;
      case #sessionGetPlatform:
        return Future<String>.value('Mac OS');
      case #sessionPeerOption:
      case #sessionSendMouse:
        return Future<void>.value();
      case #mainGetLocalOption:
      case #getLocalFlutterOption:
      case #mainGetUserDefaultOption:
      case #mainGetInputSource:
      case #mainSupportedInputSource:
      case #mainGetDisplays:
        return '';
      case #isDisableAb:
      case #isDisableGroupPanel:
      case #isDisableAccount:
      case #mainHasFileClipboard:
      case #mainHasGpuTextureRender:
      case #mainGetUseTextureRender:
      case #mainCurrentIsWayland:
      case #isIncomingOnly:
      case #isOutgoingOnly:
        return false;
      case #translate:
        return invocation.namedArguments[#name] as String;
      case #mainGetAppNameSync:
        return 'RustAdmin';
      case #mainGetPeerSync:
        return '{"info":{}}';
      case #mainGetPeerOptionSync:
        return '';
      default:
        return super.noSuchMethod(invocation);
    }
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  const windows = MethodChannel('mixin.one/flutter_multi_window');
  const events = MethodChannel('mixin.one/flutter_multi_window_channel');
  final messenger =
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
  final bindings = _Bindings();
  setUpAll(() {
    isTest = true;
    platformFFI.initForTest(bindings);
  });
  tearDownAll(() => unawaited(bindings.events.close()));
  tearDown(() {
    messenger.setMockMethodCallHandler(windows, null);
    messenger.setMockMethodCallHandler(events, null);
    rustDeskWinManager.clearWindowType(WindowType.PortForward);
    rustDeskWinManager.getActiveWindows().remove(42);
  });

  testWidgets(
    'one transfer per peer, with a distinct lifetime from remote desktop',
    (tester) async {
      final tabs = Get.put(
        DesktopTabController(
          tabType: DesktopTabType.main,
          onRemoved: (_, __) {},
        ),
      );
      addTearDown(() => Get.delete<DesktopTabController>());
      const remote = SessionTabKey.remoteDesktop(
        peerId: 'm4',
        sessionId: 'desktop',
      );
      tabs.add(
        TabInfo(
          key: remote.value,
          sessionKey: remote,
          label: 'm4',
          page: const SizedBox(),
        ),
      );
      void open(FileTransferLaunch launch) =>
          DesktopTabPage.openFileTransferTab(
            tabs,
            launch,
            onClose: tabs.closeBy,
          );
      const m4 = FileTransferLaunch(
        peerId: 'm4',
        password: 'test',
        isSharedPassword: true,
        forceRelay: true,
        connToken: 'token',
      );
      open(m4);
      final first = tabs.state.value.selectedTabInfo;
      expect(first.sessionKey!.kind, SessionTabKind.fileTransfer);
      final page = first.page as FileManagerPage;
      expect(page.sessionTabKey, first.sessionKey);
      expect(page.id, m4.peerId);
      expect(page.password, m4.password);
      expect(page.isSharedPassword, isTrue);
      expect(page.forceRelay, isTrue);
      expect(page.connToken, m4.connToken);
      open(const FileTransferLaunch(peerId: 'other'));
      open(m4);
      expect(tabs.length, 3);
      expect(tabs.state.value.selectedTabInfo, same(first));

      final dialogs = OverlayDialogManager()..sessionTabKey = first.key;
      tabs.jumpToByKey(remote.value);
      dialogs.closeSession();
      expect(tabs.state.value.selectedTabInfo.key, remote.value);
      expect(tabs.widget(first.key), isNull);
      open(m4);
      final replacement = tabs.state.value.selectedTabInfo;
      expect(replacement.key, isNot(first.key));
      dialogs.closeSession();
      expect(tabs.state.value.selectedTabInfo, same(replacement));
      replacement.onTabCloseButton!();
      expect(tabs.length, 2);
      expect(tabs.widget(remote.value), isNotNull);
      await tester.pump(const Duration(milliseconds: 150));
    },
  );

  testWidgets(
    'the hosted file manager starts and closes only its own native session',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = kDesktopDefaultMainWindowSize;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final tabs = Get.put(
        DesktopTabController(
          tabType: DesktopTabType.main,
          onRemoved: (_, __) {},
        ),
      );
      addTearDown(() => Get.delete<DesktopTabController>());
      DesktopTabPage.openFileTransferTab(
        tabs,
        const FileTransferLaunch(peerId: 'm4'),
        onClose: tabs.closeBy,
      );
      final tab = tabs.state.value.selectedTabInfo;
      await tester.pumpWidget(
        MaterialApp(theme: MyTheme.lightTheme, home: tab.page),
      );
      await tester.pump(const Duration(milliseconds: 150));
      expect(find.byType(FileManagerView), findsNWidgets(2));
      expect(find.text('Connecting...'), findsOneWidget);
      final add = bindings.sessions.single;
      expect(add.memberName, #sessionAddSync);
      expect(add.namedArguments[#isFileTransfer], isTrue);
      expect(
        add.namedArguments[#sessionId].toString(),
        tab.sessionKey!.sessionId,
      );
      await tester.tap(find.text('Cancel'));
      await tester.pump(const Duration(milliseconds: 150));
      expect(tabs.length, 0);
      await tester.pumpWidget(const SizedBox());
      await tester.pump();
      expect(bindings.sessions.last.memberName, #sessionClose);
      expect(
        bindings.sessions.last.namedArguments[#sessionId],
        add.namedArguments[#sessionId],
      );
    },
    skip: !isWindows,
  );

  testWidgets(
    'Windows startup and subsequent transfers never create a second engine',
    (tester) async {
      final requests = <FileTransferLaunch>[];
      final bridge = MainWindowSessionBridge(
        openRemoteSession: (_) async => false,
        openFileTransfer: (launch) async => requests.add(launch),
        activateTab: (_) async => false,
        activateRemoteSession: (_, {required focusOnOpen}) async => false,
        getCachedRemoteSession:
            ({required peerId, required sessionId, required close}) async =>
                null,
        getRemoteWindowCoords: () async => null,
        hasRemoteSessions: () => false,
        moveRemoteSessionFromDetachedWindow:
            ({
              required sourceWindowId,
              required peerId,
              required sessionId,
            }) async => false,
        closeRemoteSessions:
            ({required confirm, required detachedSessionsActive}) async => true,
      );
      messenger.setMockMethodCallHandler(
        windows,
        (call) async => fail('Unexpected native call: ${call.method}'),
      );
      final pending = rustDeskWinManager.newFileTransfer(
        'm4',
        password: 'test',
        isSharedPassword: true,
        forceRelay: true,
        connToken: 'token',
      );
      MainWindowSessionBridge.register(bridge);
      addTearDown(() => MainWindowSessionBridge.unregister(bridge));
      await tester.pump();
      expect((await pending).windowId, kMainWindowId);
      expect(requests.single.peerId, 'm4');
      expect(requests.single.password, 'test');
      expect(requests.single.isSharedPassword, isTrue);
      expect(requests.single.forceRelay, isTrue);
      expect(requests.single.connToken, 'token');
      expect(
        (await rustDeskWinManager.newFileTransfer('other')).windowId,
        kMainWindowId,
      );
      expect(requests.last.peerId, 'other');
    },
    skip: !isWindows,
  );

  testWidgets(
    'missing Windows main window cannot fall back to a detached transfer',
    (tester) async {
      messenger.setMockMethodCallHandler(
        windows,
        (call) async => fail('Unexpected native call: ${call.method}'),
      );
      final pending = rustDeskWinManager.newFileTransfer('m4');
      await tester.pump();
      expect((await pending).windowId, kInvalidWindowId);
    },
    skip: !isWindows,
  );

  testWidgets(
    'overlapping tab requests create one window and route the other request to it',
    (tester) async {
      final created = Completer<int>();
      final launches = <String>[];
      final forwarded = <MethodCall>[];
      messenger.setMockMethodCallHandler(windows, (call) async {
        if (call.method != 'createWindow') return null;
        launches.add(jsonDecode(call.arguments as String)['id'] as String);
        return created.future;
      });
      messenger.setMockMethodCallHandler(events, (call) async {
        forwarded.add(call);
        return null;
      });
      final first = rustDeskWinManager.newPortForward('first', false);
      final second = rustDeskWinManager.newPortForward('second', false);
      await tester.pump();
      expect(launches, ['first']);
      expect(forwarded, isEmpty);
      created.complete(42);
      await tester.pump();
      expect((await first).windowId, 42);
      expect((await second).windowId, 42);
      expect(launches, ['first']);
      expect(forwarded.single.method, kWindowEventNewPortForward);
      final args = forwarded.single.arguments as Map;
      expect(args['targetWindowId'], 42);
      expect(jsonDecode(args['arguments'] as String)['id'], 'second');
    },
  );

  testWidgets(
    'a failed native creation leaves the next queued request usable',
    (tester) async {
      var attempts = 0;
      messenger.setMockMethodCallHandler(windows, (call) async {
        if (call.method != 'createWindow') return null;
        if (++attempts == 1) {
          throw PlatformException(code: 'window_creation_failed');
        }
        return 42;
      });
      final failed = expectLater(
        rustDeskWinManager.newPortForward('first', false),
        throwsA(isA<PlatformException>()),
      );
      final retry = rustDeskWinManager.newPortForward('next', false);
      await tester.pump();
      await failed;
      expect((await retry).windowId, 42);
      expect(attempts, 2);
    },
  );
}
