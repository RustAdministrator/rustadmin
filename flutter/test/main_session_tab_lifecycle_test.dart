import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/widgets/tabbar_widget.dart';
import 'package:flutter_hbb/generated_bridge.dart' show Rustadmin;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

class _Bindings implements Rustadmin {
  @override
  dynamic noSuchMethod(Invocation invocation) {
    switch (invocation.memberName) {
      case #translate:
        return invocation.namedArguments[#name] as String;
      case #mainGetUserDefaultOption:
      case #mainGetLocalOption:
      case #getLocalFlutterOption:
      case #mainGetAppNameSync:
        return '';
      case #isIncomingOnly:
      case #isOutgoingOnly:
      case #mainCurrentIsWayland:
      case #isDisableSettings:
        return false;
      default:
        return super.noSuchMethod(invocation);
    }
  }
}

// RemotePage acquires peer state in its constructor and releases it on
// disposal. A second mount of the same page would reuse a closed session.
class _Session extends StatefulWidget {
  _Session(this.id, this.events) {
    initSharedStates(id);
  }

  final String id;
  final List<String> events;

  @override
  State<_Session> createState() => _SessionState();
}

class _SessionState extends State<_Session> with AutomaticKeepAliveClientMixin {
  @override
  bool get wantKeepAlive => true;

  @override
  void initState() {
    super.initState();
    PeerBoolOption.find(widget.id, kOptionZoomCursor);
    widget.events.add('open ${widget.id}');
  }

  @override
  Widget build(BuildContext context) {
    super.build(context);
    return Text('session ${widget.id}');
  }

  @override
  void dispose() {
    widget.events.add('close ${widget.id}');
    removeSharedStates(widget.id);
    super.dispose();
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  const windowManager = MethodChannel('window_manager');
  final messenger =
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
  late DesktopTabController controller;
  late List<String> events;

  void add(String key, Widget page, {bool activate = true}) {
    controller.add(
      TabInfo(
        key: key,
        label: key,
        page: page,
        selectedIcon: Icons.home,
        unselectedIcon: Icons.home,
      ),
      activate: activate,
    );
  }

  setUp(() {
    isTest = true;
    Get.testMode = true;
    platformFFI.initForTest(_Bindings());
    messenger.setMockMethodCallHandler(
      windowManager,
      (call) async => call.method == 'isMaximized' ? false : null,
    );
    stateGlobal.showTabBar.value = true;
    controller = DesktopTabController(tabType: DesktopTabType.main);
    events = [];
    add('home', const SizedBox.expand());
  });

  tearDown(() {
    messenger.setMockMethodCallHandler(windowManager, null);
    Get.reset();
  });

  Future<void> showTabs(WidgetTester tester) async {
    await tester.pumpWidget(
      MaterialApp(
        theme: MyTheme.lightTheme,
        home: Scaffold(body: DesktopTab(controller: controller)),
      ),
    );
    await tester.pump(const Duration(milliseconds: 600));
    await tester.pump();
  }

  Future<void> finish(WidgetTester tester) async {
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 1));
  }

  testWidgets('a session survives the delayed jump and tab switches', (
    tester,
  ) async {
    await showTabs(tester);
    add('remote', _Session('peer', events));
    // Exercise frames on both sides of the controller's 100 ms delay.
    for (final ms in [10, 10, 79, 2, 16]) {
      await tester.pump(Duration(milliseconds: ms));
    }
    expect(events, ['open peer']);
    expect(find.text('session peer'), findsOneWidget);
    controller.jumpToByKey('home');
    await tester.pump();
    expect(find.text('session peer'), findsNothing);
    controller.jumpToByKey('remote');
    await tester.pump();
    expect(events, ['open peer']);
    controller.remove(1);
    await tester.pump();
    expect(events, ['open peer', 'close peer']);
    await finish(tester);
  });

  testWidgets('window metrics changes keep active and new sessions alive', (
    tester,
  ) async {
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    tester.view.devicePixelRatio = 1;
    await showTabs(tester);
    add('first', _Session('first', events));
    await tester.pump();
    for (final width in [5760.0, 1920.0, 5760.0]) {
      tester.view.physicalSize = Size(width, 1080);
      await tester.pump(const Duration(milliseconds: 40));
    }
    add('second', _Session('second', events));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 16));
    await tester.pump(const Duration(milliseconds: 100));
    expect(events, ['open first', 'open second']);
    expect(find.text('session second'), findsOneWidget);
    controller.remove(0);
    await tester.pump();
    expect(events, ['open first', 'open second']);
    expect(find.text('session second'), findsOneWidget);
    await finish(tester);
  });

  testWidgets('replacing a tab preserves a background session at a new index', (
    tester,
  ) async {
    await showTabs(tester);
    add('transfer', _Session('old', events));
    add('remote', _Session('background', events), activate: false);
    await tester.pump();
    expect(find.text('session old'), findsOneWidget);
    expect(find.text('session background'), findsNothing);
    controller.remove(1);
    add('transfer', _Session('new', events));
    await tester.pump();
    expect(find.text('session new'), findsOneWidget);
    expect(events.where((e) => e == 'close old'), hasLength(1));
    controller.jumpToByKey('remote');
    await tester.pump();
    expect(find.text('session background'), findsOneWidget);
    expect(events.where((e) => e.endsWith('background')), ['open background']);
    await finish(tester);
    expect(events.where((e) => e == 'close background'), hasLength(1));
    expect(events.where((e) => e == 'close new'), hasLength(1));
  });
}
