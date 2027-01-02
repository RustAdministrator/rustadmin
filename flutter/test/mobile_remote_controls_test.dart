import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/cupertino.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/quality_monitor_settings.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/common/widgets/edge_thickness_control.dart';
import 'package:flutter_hbb/mobile/mobile_modifier_state.dart';
import 'package:flutter_hbb/mobile/widgets/remote_session_controls.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_hbb/models/monitor_labels.dart';
import 'package:flutter_test/flutter_test.dart';

bool readMobileToggleValue(WidgetTester tester, Finder finder) {
  final widget = tester.widget<Widget>(finder);
  if (widget is SwitchListTile) return widget.value;
  if (widget is CheckboxListTile) return widget.value ?? false;
  if (widget is MobileMenuSwitchRow) return widget.value;
  if (widget is MobileMenuRow) {
    final cupertino = find.descendant(
      of: finder,
      matching: find.byType(CupertinoSwitch),
    );
    if (cupertino.evaluate().isNotEmpty) {
      return tester.widget<CupertinoSwitch>(cupertino).value;
    }
    final material = find.descendant(
      of: finder,
      matching: find.byType(Switch),
    );
    if (material.evaluate().isNotEmpty) {
      return tester.widget<Switch>(material).value;
    }
  }
  throw StateError('Expected a mobile toggle widget');
}

Finder firstMobileToggleFinder(WidgetTester tester) {
  final switches = find.byType(SwitchListTile);
  if (switches.evaluate().isNotEmpty) return switches;
  final checkboxes = find.byType(CheckboxListTile);
  if (checkboxes.evaluate().isNotEmpty) return checkboxes;
  final cupertino = find.byType(CupertinoSwitch);
  if (cupertino.evaluate().isNotEmpty) {
    return find.ancestor(
      of: cupertino.first,
      matching: find.byType(MobileMenuRow),
    );
  }
  final material = find.byType(Switch);
  if (material.evaluate().isNotEmpty) {
    return find.ancestor(
      of: material.first,
      matching: find.byType(MobileMenuRow),
    );
  }
  throw StateError('Expected a mobile toggle widget');
}

void main() {
  testWidgets('keyboard input choices only project the owner-applied value', (tester) async {
    var applied = kKeyboardInputModeAuto;
    String? requested;
    bool? physicalRequested;
    late StateSetter publish;
    await tester.pumpWidget(MaterialApp(home: Scaffold(
      body: StatefulBuilder(builder: (context, setState) {
        publish = setState;
        return MobileRemoteKeyboardSettingsContent(
          mode: 'legacy',
          modes: const [],
          inputMode: applied,
          inputModes: [
            for (final mode in [kKeyboardInputModeAuto, kKeyboardInputModeText])
              MobileRemoteRadioItem(
                value: mode,
                child: Text(mode),
                onChanged: (value) => requested = value,
              ),
          ],
          toggles: [MobileRemoteToggleItem(
            id: 'physical-key-input',
            value: applied != kKeyboardInputModeText,
            child: const Text('Physical keys'),
            commitSelection: false,
            onChanged: (value) => physicalRequested = value,
          )],
        );
      }),
    )));
    await tester.tap(find.text(kKeyboardInputModeText));
    await tester.pump();
    expect(requested, kKeyboardInputModeText);
    expect(tester.widget<RadioGroup<String>>(find.byType(RadioGroup<String>)).groupValue,
        kKeyboardInputModeAuto);
    await tester.tap(find.text('Physical keys'));
    await tester.pump();
    expect(physicalRequested, isFalse);
    expect(readMobileToggleValue(tester, firstMobileToggleFinder(tester)), isTrue);
    publish(() => applied = kKeyboardInputModeText);
    await tester.pump();
    expect(tester.widget<RadioGroup<String>>(find.byType(RadioGroup<String>)).groupValue,
        kKeyboardInputModeText);
    expect(readMobileToggleValue(tester, firstMobileToggleFinder(tester)), isFalse);
  });

  test('VM physical input defaults on and preserves explicit opt out', () {
    expect(mobileVmPhysicalInputEnabled(''), isTrue);
    expect(mobileVmPhysicalInputEnabled('Y'), isTrue);
    expect(mobileVmPhysicalInputEnabled('N'), isFalse);
    expect(mobileVmPhysicalInputOption(true), 'Y');
    expect(mobileVmPhysicalInputOption(false), 'N');
    expect(mobileKeyboardInputV2Mode('', ''), kKeyboardInputModeAuto);
    expect(mobileKeyboardInputV2Mode('', 'N'), kKeyboardInputModeText);
    expect(
      mobileKeyboardInputV2Mode(kKeyboardInputModePhysical, 'N'),
      kKeyboardInputModePhysical,
    );
  });

  test('committed text diff keeps grapheme edits atomic', () {
    final append = mobileCommittedTextEdit('seed', 'seed\u{1f642}');
    expect(append.text, '\u{1f642}');
    expect(append.deleteBeforeGraphemes, 0);

    final replace = mobileCommittedTextEdit(
      'seedab',
      'seed\u{43c}\u{438}\u{440}',
    );
    expect(replace.text, '\u{43c}\u{438}\u{440}');
    expect(replace.deleteBeforeGraphemes, 2);

    final paste = mobileCommittedTextEdit(
      'hidden-seed',
      'pasted',
      replacedByClipboard: true,
    );
    expect(paste.text, 'pasted');
    expect(paste.deleteBeforeGraphemes, 0);
  });

  Future<void> pumpToolbar(
    WidgetTester tester, {
    ThemeData? theme,
    Size surfaceSize = const Size(320, 600),
    Offset? cursorPosition,
    List<MobileRemoteToolbarMonitor> monitors = const [],
    MobileRemoteToolbarTransparencySettings transparencySettings =
        MobileRemoteToolbarTransparencySettings.defaults,
    MobileRemoteToolbarPlacementSettings placementSettings =
        MobileRemoteToolbarPlacementSettings.defaults,
    ValueChanged<MobileRemoteToolbarPlacementSettings>? onPlacementChanged,
    bool qualityMonitorVisible = false,
    VoidCallback? onQualityMonitor,
    int sharedViewerCount = 0,
    VoidCallback? onSharedViewers,
  }) => tester.pumpWidget(
    MaterialApp(
      theme: theme,
      darkTheme: theme,
      themeMode: theme?.brightness == Brightness.dark
          ? ThemeMode.dark
          : ThemeMode.light,
      home: Scaffold(
        body: SizedBox(
          width: surfaceSize.width,
          height: surfaceSize.height,
          child: MobileRemoteToolbar(
            onDisconnect: () {},
            onOptions: () {},
            onMore: () {},
            onKeyboard: () {},
            onGestureHelp: () {},
            showInputControls: true,
            peerIsAndroid: false,
            touchMode: true,
            waitForFirstImage: false,
            qualityMonitorVisible: qualityMonitorVisible,
            onQualityMonitor: onQualityMonitor ?? () {},
            sharedViewerCount: sharedViewerCount,
            onSharedViewers: onSharedViewers,
            monitors: monitors,
            cursorPosition: cursorPosition,
            transparencySettings: transparencySettings,
            placementSettings: placementSettings,
            onPlacementChanged: onPlacementChanged,
          ),
        ),
      ),
    ),
  );

  testWidgets('mobile toolbar shows the shared viewer count and opens it', (
    tester,
  ) async {
    var opened = false;
    final control = find.byTooltip('Connected viewers');
    void open() => opened = true;

    await pumpToolbar(tester, sharedViewerCount: 1, onSharedViewers: open);
    await tester.pumpAndSettle();
    expect(control, findsNothing);

    await pumpToolbar(tester, sharedViewerCount: 3, onSharedViewers: open);
    await tester.pumpAndSettle();
    expect(find.descendant(of: control, matching: find.text('3')), findsOneWidget);
    expect(tester.widget<Icon>(find.byIcon(Icons.people_alt_outlined)).size, 24);
    await tester.tap(control);
    expect(opened, isTrue);

    await pumpToolbar(tester, sharedViewerCount: 1, onSharedViewers: open);
    await tester.pumpAndSettle();
    expect(control, findsNothing);
  }, variant: TargetPlatformVariant({TargetPlatform.android, TargetPlatform.iOS}));

  testWidgets(
    'native popup menus use the managed sheet and preserve the page',
    (tester) async {
      final manager = OverlayDialogManager()
        ..setOverlayState(OverlayKeyState());
      addTearDown(manager.dismissAll);
      var selected = false;

      await tester.pumpWidget(
        MaterialApp(
          navigatorKey: globalKey,
          home: Scaffold(
            body: Builder(
              builder: (context) => TextButton(
                onPressed: () => unawaited(
                  showMobileRemotePopupMenu(
                    context,
                    [
                      const MobileRemoteMenuItem(
                        child: Text('Disabled'),
                        onPressed: null,
                      ),
                      MobileRemoteMenuItem(
                        child: const Text('Enabled'),
                        onPressed: () => selected = true,
                      ),
                    ],
                    title: const Text('Toolbar menu'),
                    dialogManager: manager,
                  ),
                ),
                child: const Text('Open menu'),
              ),
            ),
          ),
        ),
      );
      await tester.tap(find.text('Open menu'));
      await tester.pumpAndSettle();
      expect(find.byKey(const Key('mobile-menu-sheet')), findsOneWidget);
      expect(find.text('Toolbar menu'), findsOneWidget);
      await tester.tap(find.text('Disabled'));
      await tester.pump();
      expect(manager.hasOpenDialogs, isTrue);
      await tester.tap(find.text('Enabled'));
      await tester.pumpAndSettle();
      expect(selected, isTrue);
      expect(manager.hasOpenDialogs, isFalse);
      expect(find.text('Open menu'), findsOneWidget);
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );

  testWidgets('toolbar uses theme surface and icon-colored outline', (
    tester,
  ) async {
    await pumpToolbar(tester, theme: ThemeData.dark());
    await tester.pumpAndSettle();
    var material = tester.widget<Material>(
      find.byKey(const Key('mobile-remote-floating-toolbar')),
    );
    expect(material.color, Colors.black);
    expect((material.shape as StadiumBorder).side.color, Colors.white);

    await pumpToolbar(tester, theme: ThemeData.light());
    await tester.pumpAndSettle();
    material = tester.widget<Material>(
      find.byKey(const Key('mobile-remote-floating-toolbar')),
    );
    expect(material.color, Colors.white);
    expect((material.shape as StadiumBorder).side.color, Colors.black87);
  });

  testWidgets('toolbar transparency follows cursor overlap immediately', (
    tester,
  ) async {
    await pumpToolbar(
      tester,
      cursorPosition: const Offset(160, 580),
      transparencySettings: const MobileRemoteToolbarTransparencySettings(
        overlapOpacityPercent: 60,
      ),
    );
    await tester.pump();
    var opacity = tester.widget<AnimatedOpacity>(
      find.byKey(const Key('mobile-remote-toolbar-opacity')),
    );
    expect(opacity.opacity, 0.6);
    expect(opacity.duration, Duration.zero);

    await pumpToolbar(
      tester,
      cursorPosition: const Offset(10, 10),
      transparencySettings: const MobileRemoteToolbarTransparencySettings(
        overlapOpacityPercent: 60,
      ),
    );
    await tester.pump();
    opacity = tester.widget<AnimatedOpacity>(
      find.byKey(const Key('mobile-remote-toolbar-opacity')),
    );
    expect(opacity.opacity, 1.0);
    expect(opacity.duration, Duration.zero);
  });

  test('toolbar overlap area extends by half its thickness', () {
    expect(
      mobileRemoteToolbarOverlapRect(
        toolbarRect: const Rect.fromLTWH(100, 500, 120, 48),
        toolbarThickness: 48,
      ),
      const Rect.fromLTRB(76, 476, 244, 572),
    );
  });

  test('mobile toolbar and inertia settings normalize stored values', () {
    expect(
      MobileRemoteToolbarTransparencySettings.fromStored(
        overlapOpacityPercent: '200',
      ),
      const MobileRemoteToolbarTransparencySettings(overlapOpacityPercent: 100),
    );
    expect(
      MobileCursorInertiaSettings.fromStored('-1'),
      const MobileCursorInertiaSettings(durationMs: 100),
    );
    expect(
      MobileCursorInertiaSettings.fromStored('5000'),
      const MobileCursorInertiaSettings(durationMs: 1000),
    );
    expect(normalizeMobileRemoteScrollStyle('unknown'), kRemoteScrollStyleAuto);
    expect(
      normalizeMobileRemoteScrollStyle(kRemoteScrollStyleEdgeAcceleration),
      kRemoteScrollStyleEdgeAcceleration,
    );
    expect(
      MobileRemoteToolbarPlacementSettings.fromStored('vertical,0.25,0.75'),
      const MobileRemoteToolbarPlacementSettings(
        axis: MobileRemoteToolbarAxis.vertical,
        horizontalPosition: 0.25,
        verticalPosition: 0.75,
      ),
    );
    expect(
      MobileRemoteToolbarPlacementSettings.fromStored(
        'horizontal,-1,2',
      ).storedValue,
      'horizontal,0.000000,1.000000',
    );
  });

  testWidgets('cursor inertia control uses the 100-1000 ms slider range', (
    tester,
  ) async {
    var changed = 0;
    var committed = 0;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileCursorInertiaControl(
            durationMs: 150,
            onChanged: (value) => changed = value,
            onChangeEnd: (value) => committed = value,
          ),
        ),
      ),
    );

    final slider = tester.widget<Slider>(
      find.byKey(const Key('mobile-cursor-inertia-slider')),
    );
    expect(slider.min, 100);
    expect(slider.max, 1000);
    expect(slider.divisions, 18);
    expect(find.text('150 ms'), findsOneWidget);

    await tester.drag(
      find.byKey(const Key('mobile-cursor-inertia-slider')),
      const Offset(200, 0),
    );
    await tester.pump();
    expect(changed, inInclusiveRange(100, 1000));
    expect(committed, changed);
  });

  testWidgets('floating toolbar drags, changes axis, and collapses', (
    tester,
  ) async {
    var placement = MobileRemoteToolbarPlacementSettings.defaults;
    await pumpToolbar(tester, onPlacementChanged: (value) => placement = value);
    await tester.pump();

    // Eight buttons previously fitted this 320px surface at 40px each. The
    // 16px gap around a 24px icon becomes 8px, without shrinking the icon.
    final horizontalGap =
        tester.getCenter(find.byTooltip('Display and session options')).dx -
        tester.getCenter(find.byTooltip('Collapse toolbar')).dx -
        24;
    expect(horizontalGap, 8);
    expect(
      tester.widget<IconButton>(find.widgetWithIcon(IconButton, Icons.tv)).iconSize,
      24,
    );

    expect(
      tester.getCenter(find.byTooltip('Collapse toolbar')).dx,
      lessThan(tester.getCenter(find.byTooltip('Disconnect')).dx),
    );

    final toolbar = find.byKey(const Key('mobile-remote-floating-toolbar'));
    expect(tester.getSize(toolbar).height, 32 * 1.5 * 0.9);
    expect(tester.getSize(find.byTooltip('Keyboard')), const Size(32, 43.2));
    final before = tester.getTopLeft(toolbar);
    await tester.drag(toolbar, const Offset(-60, -80));
    await tester.pumpAndSettle();
    final after = tester.getTopLeft(toolbar);
    expect(after.dy, lessThan(before.dy));
    expect(placement.verticalPosition, lessThan(1));

    await tester.tap(find.byTooltip('Vertical toolbar'));
    await tester.pumpAndSettle();
    expect(placement.axis, MobileRemoteToolbarAxis.vertical);
    expect(find.text('V'), findsOneWidget);
    final verticalIconGap =
        tester.getCenter(find.byTooltip('Display and session options')).dy -
        tester.getCenter(find.byTooltip('Collapse toolbar')).dy -
        24;
    expect(verticalIconGap, 6);
    expect(tester.getSize(toolbar).width, 30 * 1.5 * 0.9);
    expect(tester.getSize(find.byTooltip('Keyboard')), const Size(40.5, 30));
    await tester.tap(find.byTooltip('Collapse toolbar'));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Show toolbar'), findsOneWidget);
    expect(tester.getSize(toolbar), const Size(40.5, 36));

    await tester.tap(find.byTooltip('Show toolbar'));
    await tester.pumpAndSettle();
    final opacity = tester.widget<AnimatedOpacity>(
      find.byKey(const Key('mobile-remote-toolbar-opacity')),
    );
    expect(opacity.opacity, 1.0);
    expect(opacity.duration, Duration.zero);

    await tester.tap(find.byTooltip('Display and session options'));
    await tester.pump();
  });

  testWidgets('toolbar halves roomy gaps without enlarging narrow layouts', (
    tester,
  ) async {
    for (final size in [const Size(800, 600), const Size(160, 600)]) {
      await pumpToolbar(tester, surfaceSize: size);
      await tester.pump();
      final stride =
          tester.getCenter(find.byTooltip('Display and session options')).dx -
          tester.getCenter(find.byTooltip('Collapse toolbar')).dx;
      // Roomy: 48 -> 36 (24px icon gap -> 12). Narrow: retain 160/8,
      // since there was no positive icon gap to halve in the first place.
      expect(stride, size.width == 800 ? 36 : 20);
      expect(tester.takeException(), isNull);
    }
  });

  testWidgets('collapse arrow follows toolbar orientation and nearest edge', (
    tester,
  ) async {
    await pumpToolbar(tester);
    await tester.pumpAndSettle();

    final toolbar = find.byKey(const Key('mobile-remote-floating-toolbar'));
    expect(find.byIcon(Icons.keyboard_arrow_down), findsOneWidget);

    await tester.drag(toolbar, const Offset(0, -500));
    await tester.pumpAndSettle();
    expect(find.byIcon(Icons.keyboard_arrow_up), findsOneWidget);
    await tester.tap(find.byTooltip('Collapse toolbar'));
    await tester.pumpAndSettle();
    expect(find.byIcon(Icons.keyboard_arrow_down), findsOneWidget);

    await tester.tap(find.byTooltip('Show toolbar'));
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Vertical toolbar'));
    await tester.pumpAndSettle();
    await tester.drag(toolbar, const Offset(-200, 0));
    await tester.pumpAndSettle();
    expect(find.byIcon(Icons.keyboard_arrow_left), findsOneWidget);
    await tester.tap(find.byTooltip('Collapse toolbar'));
    await tester.pumpAndSettle();
    expect(find.byIcon(Icons.keyboard_arrow_right), findsOneWidget);
  });

  testWidgets('toolbar monitor labels do not change capture targets', (tester) async {
    var selected = -1;
    const origins = [Offset(1920, 0), Offset(-1920, 0), Offset.zero];
    final labels = monitorLabelsForDisplays(origins);
    await pumpToolbar(
      tester,
      monitors: [
        for (final i in monitorOrderForDisplays(origins))
          MobileRemoteToolbarMonitor(
            value: i,
            label: labels[i],
            tooltip: '#${labels[i]} monitor',
            selected: i == 2,
            onPressed: () => selected = i,
          ),
      ],
    );
    await tester.pumpAndSettle();

    expect(
      find.byKey(const ValueKey('mobile-remote-monitor-0')),
      findsOneWidget,
    );
    await tester.tap(find.byTooltip('#2 monitor'));
    expect(selected, 2);
    await tester.tap(find.byTooltip('#1 monitor'));
    expect(selected, 1);
    await tester.tap(find.byTooltip('#3 monitor'));
    expect(selected, 0);
    expect(tester.getCenter(find.byTooltip('#1 monitor')).dx,
        lessThan(tester.getCenter(find.byTooltip('#2 monitor')).dx));
    expect(tester.getCenter(find.byTooltip('#2 monitor')).dx,
        lessThan(tester.getCenter(find.byTooltip('#3 monitor')).dx));
  });

  for (final axis in MobileRemoteToolbarAxis.values) {
    testWidgets('toolbar doubles only the end padding in $axis', (tester) async {
      await pumpToolbar(tester, placementSettings: MobileRemoteToolbarPlacementSettings(
        axis: axis, horizontalPosition: 0.5, verticalPosition: 0.5,
      ));
      final toolbar = tester.getRect(find.byKey(const Key('mobile-remote-floating-toolbar')));
      final first = tester.getRect(find.byTooltip('Collapse toolbar'));
      final last = tester.getRect(find.byTooltip('Disconnect'));
      final horizontal = axis == MobileRemoteToolbarAxis.horizontal;
      final extent = horizontal ? first.width : first.height;
      final originalEdge = (extent - 24) / 2;
      expect(horizontal ? first.left - toolbar.left : first.top - toolbar.top, originalEdge);
      expect(horizontal ? toolbar.right - last.right : toolbar.bottom - last.bottom, originalEdge);
      final firstIcon = tester.getRect(find.descendant(
        of: find.byTooltip('Collapse toolbar'), matching: find.byType(Icon),
      ));
      expect(horizontal ? firstIcon.left - toolbar.left : firstIcon.top - toolbar.top,
          originalEdge * 2);
      expect(tester.takeException(), isNull);
    });

    testWidgets('all-monitor hash button follows numbered monitors in $axis',
        (tester) async {
      var selected = 0;
      await pumpToolbar(
        tester,
        placementSettings: MobileRemoteToolbarPlacementSettings(
          axis: axis,
          horizontalPosition: 0.5,
          verticalPosition: 0.5,
        ),
        monitors: [
          for (var index = 0; index < 3; index++)
            MobileRemoteToolbarMonitor(
              value: index,
              label: '${index + 1}',
              tooltip: '#${index + 1} monitor',
              selected: false,
              onPressed: () => selected = index,
            ),
          MobileRemoteToolbarMonitor(
            value: kAllDisplayValue,
            label: 'All',
            tooltip: 'All monitors',
            selected: true,
            allDisplays: true,
            onPressed: () => selected = kAllDisplayValue,
          ),
        ],
      );
      await tester.pumpAndSettle();
      final all = find.byTooltip('All monitors');
      final lastMonitor = find.byTooltip('#3 monitor');
      final keyboard = find.byTooltip('Keyboard');
      expect(find.descendant(of: all, matching: find.text('#')), findsOneWidget);
      expect(find.byIcon(Icons.grid_view), findsNothing);
      expect(find.byTooltip('Chat'), findsNothing);
      expect(
        tester.widget<IconButton>(find.byKey(
          ValueKey('mobile-remote-monitor-$kAllDisplayValue'),
        )).color,
        mobileRemoteAccentColor,
      );
      final allRect = tester.getRect(all);
      final lastMonitorRect = tester.getRect(lastMonitor);
      final keyboardRect = tester.getRect(keyboard);
      if (axis == MobileRemoteToolbarAxis.horizontal) {
        expect(lastMonitorRect.right, allRect.left);
        expect(allRect.right, keyboardRect.left);
      } else {
        expect(lastMonitorRect.bottom, allRect.top);
        expect(allRect.bottom, keyboardRect.top);
      }
      await tester.tap(all);
      await tester.pump();
      expect(selected, kAllDisplayValue);
      expect(tester.takeException(), isNull);
    });
  }

  testWidgets('toolbar exposes a reactive QM toggle', (tester) async {
    var toggleCount = 0;
    await pumpToolbar(tester, onQualityMonitor: () => toggleCount++);
    await tester.pumpAndSettle();

    final button = find.byKey(const Key('mobile-remote-quality-monitor'));
    expect(button, findsOneWidget);
    expect(find.text('QM'), findsOneWidget);
    await tester.tap(button);
    expect(toggleCount, 1);

    await pumpToolbar(
      tester,
      qualityMonitorVisible: true,
      onQualityMonitor: () => toggleCount++,
    );
    await tester.pumpAndSettle();
    final label = tester.widget<Text>(find.text('QM'));
    expect(label.style?.color, mobileRemoteAccentColor);
    final activeButton = tester.widget<IconButton>(button);
    expect(activeButton.style?.backgroundColor, isNull);
    final toolbar = tester.widget<Material>(
      find.byKey(const Key('mobile-remote-floating-toolbar')),
    );
    expect(toolbar.color, Colors.white);

    await tester.tap(find.byTooltip('Vertical toolbar'));
    await tester.pumpAndSettle();
    expect(button, findsOneWidget);
    await tester.tap(find.byTooltip('Collapse toolbar'));
    await tester.pumpAndSettle();
    expect(button, findsNothing);
  });

  testWidgets('active QM stays opaque when the cursor overlaps its button', (
    tester,
  ) async {
    const transparency = MobileRemoteToolbarTransparencySettings(
      overlapOpacityPercent: 30,
    );
    await pumpToolbar(
      tester,
      qualityMonitorVisible: true,
      transparencySettings: transparency,
    );
    await tester.pumpAndSettle();
    final button = find.byKey(const Key('mobile-remote-quality-monitor'));
    // Include the added cross-axis padding, not just the old square button.
    final buttonPoint = tester.getBottomRight(button) - const Offset(2, 2);

    await pumpToolbar(
      tester,
      cursorPosition: buttonPoint,
      qualityMonitorVisible: true,
      transparencySettings: transparency,
    );
    await tester.pump();
    var opacity = tester.widget<AnimatedOpacity>(
      find.byKey(const Key('mobile-remote-toolbar-opacity')),
    );
    expect(opacity.opacity, 1.0);

    await pumpToolbar(
      tester,
      cursorPosition: buttonPoint,
      transparencySettings: transparency,
    );
    await tester.pump();
    opacity = tester.widget<AnimatedOpacity>(
      find.byKey(const Key('mobile-remote-toolbar-opacity')),
    );
    expect(opacity.opacity, 0.3);
  });

  testWidgets('quick keys stay in one square scrollable row', (tester) async {
    var remotePanUpdates = 0;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Center(
            child: SizedBox(
              width: 180,
              child: GestureDetector(
                onPanUpdate: (_) => remotePanUpdates += 1,
                child: MobileRemoteKeyHelpTools(
                  ctrlActive: false,
                  altActive: false,
                  shiftActive: false,
                  commandActive: false,
                  functionKeysActive: true,
                  moreKeysActive: false,
                  isMac: false,
                  showWindowsLinuxKeys: true,
                  quickKeyOrder: mobileRemoteDefaultQuickKeyOrder,
                  onCtrl: () {},
                  onAlt: () {},
                  onShift: () {},
                  onCommand: () {},
                  onFunctionKeys: () {},
                  onMoreKeys: () {},
                  onKeyPressed: (_) {},
                  onShortcutPressed: (_) {},
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    final strip = find.byKey(const Key('mobile-remote-key-help-scroll'));
    final scrollable = find.descendant(
      of: strip,
      matching: find.byType(Scrollable),
    );
    final state = tester.state<ScrollableState>(scrollable);
    expect(state.position.maxScrollExtent, greaterThan(0));

    final gesture = await tester.startGesture(tester.getCenter(strip));
    await gesture.moveBy(const Offset(-20, 0));
    await tester.pump();
    await gesture.moveBy(const Offset(-100, 0));
    await tester.pump();
    expect(state.position.pixels, greaterThan(0));
    await gesture.up();
    expect(remotePanUpdates, 0);

    state.position.jumpTo(0);
    final mouse = await tester.startGesture(
      tester.getCenter(strip),
      kind: PointerDeviceKind.mouse,
      buttons: kPrimaryMouseButton,
    );
    await mouse.moveBy(const Offset(-20, 0));
    await mouse.moveBy(const Offset(-100, 0));
    await tester.pump();
    expect(state.position.pixels, greaterThan(0));
    await mouse.up();

    final firstButton = tester.getSize(
      find.byKey(const Key('mobile-remote-quick-ctrl')),
    );
    expect(firstButton, const Size.square(39.6));
    expect(find.byIcon(Icons.push_pin), findsNothing);
  });

  testWidgets('quick-key overlay consumes touch and physical mouse sequences', (
    tester,
  ) async {
    var remotePointerDowns = 0;
    var ctrlTaps = 0;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Stack(
            children: [
              Positioned.fill(
                child: Listener(
                  onPointerDown: (_) => remotePointerDowns += 1,
                  child: const ColoredBox(color: Colors.black),
                ),
              ),
              Align(
                alignment: Alignment.bottomCenter,
                child: MobileRemoteKeyHelpTools(
                  ctrlActive: false,
                  altActive: false,
                  shiftActive: false,
                  commandActive: false,
                  functionKeysActive: false,
                  moreKeysActive: false,
                  isMac: false,
                  showWindowsLinuxKeys: true,
                  quickKeyOrder: mobileRemoteDefaultQuickKeyOrder,
                  onCtrl: () => ctrlTaps += 1,
                  onAlt: () {},
                  onShift: () {},
                  onCommand: () {},
                  onFunctionKeys: () {},
                  onMoreKeys: () {},
                  onKeyPressed: (_) {},
                  onShortcutPressed: (_) {},
                ),
              ),
            ],
          ),
        ),
      ),
    );

    await tester.tapAt(const Offset(100, 100));
    expect(remotePointerDowns, 1);

    final ctrl = find.byKey(const Key('mobile-remote-quick-ctrl'));
    await tester.tap(ctrl);
    await tester.pump(kDoubleTapTimeout + const Duration(milliseconds: 1));
    expect(ctrlTaps, 1);
    expect(remotePointerDowns, 1);

    final mouse = await tester.startGesture(
      tester.getCenter(ctrl),
      kind: PointerDeviceKind.mouse,
      buttons: kPrimaryMouseButton,
    );
    await mouse.up();
    await tester.pump(kDoubleTapTimeout + const Duration(milliseconds: 1));
    expect(ctrlTaps, 2);
    expect(remotePointerDowns, 1);
  });

  testWidgets('quick keys use theme-aware gray button surfaces', (
    tester,
  ) async {
    Future<Color?> buttonColor(ThemeData theme) async {
      await tester.pumpWidget(
        MaterialApp(
          theme: theme,
          darkTheme: theme,
          themeMode: theme.brightness == Brightness.dark
              ? ThemeMode.dark
              : ThemeMode.light,
          home: Scaffold(
            body: MobileRemoteKeyHelpTools(
              ctrlActive: false,
              altActive: false,
              shiftActive: false,
              commandActive: false,
              functionKeysActive: false,
              moreKeysActive: false,
              isMac: false,
              showWindowsLinuxKeys: true,
              quickKeyOrder: mobileRemoteDefaultQuickKeyOrder,
              onCtrl: () {},
              onAlt: () {},
              onShift: () {},
              onCommand: () {},
              onFunctionKeys: () {},
              onMoreKeys: () {},
              onKeyPressed: (_) {},
              onShortcutPressed: (_) {},
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      final button = tester.widget<Material>(
        find.descendant(
          of: find.byKey(const Key('mobile-remote-quick-ctrl')),
          matching: find.byType(Material),
        ),
      );
      return button.color;
    }

    expect(await buttonColor(ThemeData.dark()), const Color(0xFF424242));
    await tester.pumpWidget(const SizedBox.shrink());
    expect(await buttonColor(ThemeData.light()), const Color(0xFFE0E0E0));
  });

  testWidgets('modifier tap and double tap expose one-shot and locked colors', (
    tester,
  ) async {
    var ctrlMode = MobileModifierMode.off;

    await tester.pumpWidget(
      MaterialApp(
        home: StatefulBuilder(
          builder: (context, setState) => Scaffold(
            body: MobileRemoteKeyHelpTools(
              ctrlActive: ctrlMode.active,
              altActive: false,
              shiftActive: false,
              commandActive: false,
              ctrlLocked: ctrlMode == MobileModifierMode.locked,
              functionKeysActive: false,
              moreKeysActive: false,
              isMac: false,
              showWindowsLinuxKeys: true,
              quickKeyOrder: mobileRemoteDefaultQuickKeyOrder,
              onCtrl: () => setState(() {
                ctrlMode = ctrlMode == MobileModifierMode.off
                    ? MobileModifierMode.oneShot
                    : MobileModifierMode.off;
              }),
              onCtrlDoubleTap: () => setState(() {
                ctrlMode = MobileModifierMode.locked;
              }),
              onAlt: () {},
              onShift: () {},
              onCommand: () {},
              onFunctionKeys: () {},
              onMoreKeys: () {},
              onKeyPressed: (_) {},
              onShortcutPressed: (_) {},
            ),
          ),
        ),
      ),
    );

    Finder ctrlMaterial() => find.descendant(
      of: find.byKey(const Key('mobile-remote-quick-ctrl')),
      matching: find.byType(Material),
    );

    await tester.tap(find.byKey(const Key('mobile-remote-quick-ctrl')));
    await tester.pump(kDoubleTapTimeout + const Duration(milliseconds: 1));
    expect(ctrlMode, MobileModifierMode.oneShot);
    var material = tester.widget<Material>(ctrlMaterial());
    expect(
      material.color,
      mobileRemoteToolbarActiveBackgroundColor(tester.element(ctrlMaterial())),
    );

    await tester.tap(find.byKey(const Key('mobile-remote-quick-ctrl')));
    await tester.pump(kDoubleTapMinTime);
    await tester.tap(find.byKey(const Key('mobile-remote-quick-ctrl')));
    await tester.pump(kDoubleTapTimeout + const Duration(milliseconds: 1));
    expect(ctrlMode, MobileModifierMode.locked);
    material = tester.widget<Material>(ctrlMaterial());
    expect(material.color, mobileRemoteAccentColor);

    await tester.tap(find.byKey(const Key('mobile-remote-quick-ctrl')));
    await tester.pump(kDoubleTapTimeout + const Duration(milliseconds: 1));
    expect(ctrlMode, MobileModifierMode.off);
  });

  testWidgets('custom arrow buttons send the matching named control keys', (
    tester,
  ) async {
    final sentKeys = <String>[];
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteKeyHelpTools(
            ctrlActive: false,
            altActive: false,
            shiftActive: false,
            commandActive: false,
            functionKeysActive: false,
            moreKeysActive: true,
            isMac: false,
            showWindowsLinuxKeys: true,
            quickKeyOrder: mobileRemoteDefaultQuickKeyOrder,
            onCtrl: () {},
            onAlt: () {},
            onShift: () {},
            onCommand: () {},
            onFunctionKeys: () {},
            onMoreKeys: () {},
            onKeyPressed: sentKeys.add,
            onShortcutPressed: (_) {},
          ),
        ),
      ),
    );

    for (final entry in const <(IconData, String)>[
      (Icons.arrow_left, 'VK_LEFT'),
      (Icons.arrow_drop_up, 'VK_UP'),
      (Icons.arrow_drop_down, 'VK_DOWN'),
      (Icons.arrow_right, 'VK_RIGHT'),
    ]) {
      await tester.ensureVisible(find.byIcon(entry.$1));
      await tester.tap(find.byIcon(entry.$1));
      await tester.pump();
      expect(sentKeys.last, entry.$2);
    }
  });

  testWidgets('options use in-dialog submenus with an internal back button', (
    tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteOptionsContent(
            radioSections: [
              MobileRemoteRadioSection(
                id: 'scale',
                value: 'fit-height',
                heading: const Text('Scale'),
                items: [
                  MobileRemoteRadioItem(
                    value: 'fit-height',
                    child: const Text('Fit Height'),
                    onChanged: (_) {},
                  ),
                ],
              ),
            ],
          ),
        ),
      ),
    );

    await tester.tap(find.byKey(const Key('mobile-remote-options-open-scale')));
    await tester.pump();
    expect(find.text('Fit Height'), findsOneWidget);
    expect(find.byTooltip('Back to options'), findsOneWidget);

    await tester.tap(find.byTooltip('Back to options'));
    await tester.pump();
    expect(find.byKey(const Key('mobile-remote-options-root')), findsOneWidget);
  });

  testWidgets('options group related sections and expose toggles at root', (
    tester,
  ) async {
    bool? showCursor;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteOptionsContent(
            radioSections: [
              MobileRemoteRadioSection(
                id: 'quality-monitor',
                submenuId: 'quality-monitor',
                value: 'disabled',
                heading: const Text('Quality monitor'),
                items: [
                  MobileRemoteRadioItem(
                    value: 'disabled',
                    child: const Text('Disabled'),
                    onChanged: (_) {},
                  ),
                ],
              ),
              MobileRemoteRadioSection(
                id: 'quality-monitor-details',
                submenuId: 'quality-monitor',
                value: 'basic',
                heading: const Text('Quality monitor details'),
                items: [
                  MobileRemoteRadioItem(
                    value: 'basic',
                    child: const Text('Basic'),
                    onChanged: (_) {},
                  ),
                  MobileRemoteRadioItem(
                    value: 'extended',
                    child: const Text('Extended'),
                    onChanged: (_) {},
                  ),
                ],
              ),
            ],
            toggles: [
              MobileRemoteToggleItem(
                id: 'show-cursor',
                value: true,
                child: const Text('Show remote cursor'),
                onChanged: (value) => showCursor = value,
              ),
            ],
          ),
        ),
      ),
    );

    expect(find.text('Quality monitor'), findsOneWidget);
    expect(find.text('Quality monitor details'), findsNothing);
    expect(find.text('Session controls'), findsNothing);
    expect(find.text('Show remote cursor'), findsOneWidget);
    await tester.tap(find.text('Show remote cursor'));
    expect(showCursor, isFalse);

    await tester.tap(
      find.byKey(const Key('mobile-remote-options-open-quality-monitor')),
    );
    await tester.pump();
    expect(find.text('Disabled'), findsOneWidget);
    expect(find.text('Quality monitor details'), findsOneWidget);
    expect(find.text('Basic'), findsOneWidget);
    expect(find.text('Extended'), findsOneWidget);
  });

  testWidgets('overlay appearance submenu exposes independent sliders', (
    tester,
  ) async {
    MobileRemoteToolbarTransparencySettings? toolbarCommitted;
    QualityMonitorFadeSettings? monitorCommitted;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteOptionsContent(
            radioSections: [
              MobileRemoteRadioSection(
                id: 'overlay-appearance',
                value: '',
                items: const [],
                heading: const Text('Overlay appearance'),
                content: MobileOverlayAppearanceControls(
                  toolbarTitle: 'Toolbar',
                  toolbarOpacityLabel: 'Opacity under cursor',
                  qualityMonitorTitle: 'Quality monitor',
                  inactiveOpacityLabel: 'Inactive opacity',
                  fadeDelayLabel: 'Fade delay',
                  fadeDurationLabel: 'Fade duration',
                  toolbarSettings:
                      MobileRemoteToolbarTransparencySettings.defaults,
                  qualityMonitorSettings: QualityMonitorFadeSettings.defaults,
                  onToolbarChanged: (_) {},
                  onToolbarChangeEnd: (value) => toolbarCommitted = value,
                  onQualityMonitorChanged: (_) {},
                  onQualityMonitorChangeEnd: (value) =>
                      monitorCommitted = value,
                ),
              ),
            ],
          ),
        ),
      ),
    );

    await tester.tap(
      find.byKey(const Key('mobile-remote-options-open-overlay-appearance')),
    );
    await tester.pump();
    expect(
      find.byKey(const Key('mobile-toolbar-opacity-slider')),
      findsOneWidget,
    );
    expect(
      find.byKey(const Key('mobile-quality-monitor-opacity-slider')),
      findsOneWidget,
    );

    await tester.drag(
      find.byKey(const Key('mobile-toolbar-opacity-slider')),
      const Offset(80, 0),
    );
    await tester.pump();
    await tester.drag(
      find.byKey(const Key('mobile-quality-monitor-opacity-slider')),
      const Offset(-80, 0),
    );
    await tester.pump();

    expect(toolbarCommitted, isNotNull);
    expect(monitorCommitted, isNotNull);
    expect(
      toolbarCommitted!.overlapOpacityPercent,
      isNot(kDefaultMobileRemoteToolbarOverlapOpacityPercent),
    );
    expect(
      monitorCommitted!.opacityPercent,
      lessThan(kMaxQualityMonitorInactiveOpacityPercent),
    );
  });

  testWidgets('toolbar section exposes the keyboard hiding option', (
    tester,
  ) async {
    final changes = <bool>[];
    Widget controls({String? label, bool enabled = true}) => MaterialApp(
      home: Scaffold(
        body: SingleChildScrollView(
          child: MobileOverlayAppearanceControls(
            toolbarTitle: 'Toolbar',
            toolbarOpacityLabel: 'Opacity under cursor',
            qualityMonitorTitle: 'Quality monitor',
            inactiveOpacityLabel: 'Inactive opacity',
            fadeDelayLabel: 'Fade delay',
            fadeDurationLabel: 'Fade duration',
            toolbarSettings: MobileRemoteToolbarTransparencySettings.defaults,
            qualityMonitorSettings: QualityMonitorFadeSettings.defaults,
            onToolbarChanged: (_) {},
            onToolbarChangeEnd: (_) {},
            onQualityMonitorChanged: (_) {},
            onQualityMonitorChangeEnd: (_) {},
            hideToolbarWithKeyboardLabel: label,
            onHideToolbarWithKeyboardChanged: changes.add,
            hideToolbarWithKeyboardEnabled: enabled,
          ),
        ),
      ),
    );
    const toggle = Key('mobile-toolbar-hide-with-keyboard');

    await tester.pumpWidget(controls());
    expect(find.byKey(toggle), findsNothing);

    await tester.pumpWidget(
      controls(label: 'Hide toolbar when keyboard is shown'),
    );
    expect(readMobileToggleValue(tester, find.byKey(toggle)), isTrue);
    await tester.tap(find.text('Hide toolbar when keyboard is shown'));
    await tester.pump();
    expect(changes, [false]);
    expect(readMobileToggleValue(tester, find.byKey(toggle)), isFalse);

    await tester.pumpWidget(
      controls(label: 'Hide toolbar when keyboard is shown', enabled: false),
    );
    await tester.tap(find.text('Hide toolbar when keyboard is shown'));
    await tester.pump();
    expect(changes, [false]);
  });

  test('toolbar keyboard visibility follows the optional hiding rule', () {
    expect(
      mobileRemoteToolbarVisibleWithKeyboard(
        keyboardVisible: false,
        hideWithKeyboard: true,
      ),
      isTrue,
    );
    expect(
      mobileRemoteToolbarVisibleWithKeyboard(
        keyboardVisible: true,
        hideWithKeyboard: true,
      ),
      isFalse,
    );
    expect(
      mobileRemoteToolbarVisibleWithKeyboard(
        keyboardVisible: true,
        hideWithKeyboard: false,
      ),
      isTrue,
    );
  });

  test('toolbar keeps the key row and collapse button clear with keyboard', () {
    const collapseButton =
        kFloatingActionButtonMargin +
        kMobileRemoteKeyboardCollapseButtonLift +
        kMobileRemoteKeyboardCollapseButtonSize;
    expect(
      mobileRemoteToolbarKeyboardBottomReserve(
        keyboardVisible: false,
        keyHelpToolsHeight: 120,
        collapseButtonVisible: true,
      ),
      0,
    );
    expect(
      mobileRemoteToolbarKeyboardBottomReserve(
        keyboardVisible: true,
        keyHelpToolsHeight: 0,
        collapseButtonVisible: true,
      ),
      collapseButton,
    );
    expect(
      mobileRemoteToolbarKeyboardBottomReserve(
        keyboardVisible: true,
        keyHelpToolsHeight: 160,
        collapseButtonVisible: true,
      ),
      160,
    );
    expect(
      mobileRemoteToolbarKeyboardBottomReserve(
        keyboardVisible: true,
        keyHelpToolsHeight: 48,
        collapseButtonVisible: false,
      ),
      48,
    );
    for (final invalid in [double.nan, double.infinity, -10.0]) {
      expect(
        mobileRemoteToolbarKeyboardBottomReserve(
          keyboardVisible: true,
          keyHelpToolsHeight: invalid,
          collapseButtonVisible: false,
        ),
        0,
      );
    }
  });

  testWidgets('options remain scrollable after rotating to landscape', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(360, 800);
    addTearDown(tester.view.resetDevicePixelRatio);
    addTearDown(tester.view.resetPhysicalSize);

    final sections = [
      for (var i = 0; i < 12; i++)
        MobileRemoteRadioSection(
          id: 'section-$i',
          value: 'value-$i',
          heading: Text('Section $i'),
          items: [
            MobileRemoteRadioItem(
              value: 'value-$i',
              child: Text('Value $i'),
              onChanged: (_) {},
            ),
          ],
        ),
    ];

    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (context) => Scaffold(
            body: TextButton(
              key: const Key('open-options-dialog'),
              onPressed: () => showDialog<void>(
                context: context,
                builder: (dialogContext) => CustomAlertDialog(
                  scrollable: false,
                  contentBoxConstraints: BoxConstraints(
                    maxWidth: 500,
                    maxHeight: MediaQuery.sizeOf(dialogContext).height * 0.9,
                  ),
                  content: MobileRemoteOptionsContent(radioSections: sections),
                ),
              ),
              child: const Text('Open options'),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.byKey(const Key('open-options-dialog')));
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);

    tester.view.physicalSize = const Size(800, 360);
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);

    final scrollable = find.descendant(
      of: find.byKey(const Key('mobile-remote-options-scroll')),
      matching: find.byType(Scrollable),
    );
    expect(scrollable, findsOneWidget);
    final state = tester.state<ScrollableState>(scrollable);
    expect(state.position.maxScrollExtent, greaterThan(0));

    await tester.drag(
      find.byKey(const Key('mobile-remote-options-scroll')),
      const Offset(0, -240),
    );
    await tester.pump();
    expect(state.position.pixels, greaterThan(0));
  });

  testWidgets('options reset scroll and allow tall submenu content', (
    tester,
  ) async {
    final sections = [
      for (var i = 0; i < 8; i++)
        MobileRemoteRadioSection(
          id: 'section-$i',
          value: 'value-$i',
          heading: Text('Section $i'),
          items: [
            MobileRemoteRadioItem(
              value: 'value-$i',
              child: Text('Value $i'),
              onChanged: (_) {},
            ),
          ],
        ),
      MobileRemoteRadioSection(
        id: 'custom-quality',
        value: 'custom',
        heading: const Text('Custom quality'),
        selectionDetailsBuilder: (_) => Column(
          children: [
            for (var i = 0; i < 12; i++)
              SizedBox(height: 48, child: Text('Custom control $i')),
          ],
        ),
        items: [
          MobileRemoteRadioItem(
            value: 'custom',
            child: const Text('Custom'),
            onChanged: (_) {},
          ),
        ],
      ),
    ];

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: Center(
            child: SizedBox(
              width: 500,
              height: 260,
              child: MobileRemoteOptionsContent(radioSections: sections),
            ),
          ),
        ),
      ),
    );

    final scrollable = find.descendant(
      of: find.byKey(const Key('mobile-remote-options-scroll')),
      matching: find.byType(Scrollable),
    );
    final state = tester.state<ScrollableState>(scrollable);
    final openCustom = find.byKey(
      const Key('mobile-remote-options-open-custom-quality'),
    );
    await tester.ensureVisible(openCustom);
    expect(state.position.pixels, greaterThan(0));
    await tester.tap(openCustom);
    await tester.pump();

    expect(state.position.pixels, 0);
    expect(
      find.byKey(const Key('mobile-remote-options-submenu-custom-quality')),
      findsOneWidget,
    );
    expect(state.position.maxScrollExtent, greaterThan(0));

    await tester.drag(
      find.byKey(const Key('mobile-remote-options-scroll')),
      const Offset(0, -240),
    );
    await tester.pump();
    expect(state.position.pixels, greaterThan(0));

    state.position.jumpTo(0);
    await tester.pump();
    await tester.tap(find.byTooltip('Back to options'));
    await tester.pump();
    expect(state.position.pixels, 0);
    expect(find.byKey(const Key('mobile-remote-options-root')), findsOneWidget);
  });

  testWidgets('more actions expose session actions in the root menu', (
    tester,
  ) async {
    var reset = false;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteActionsContent(
            primarySections: [
              MobileRemoteActionSection(
                id: 'keyboard',
                title: const Text('Keyboard settings'),
                content: const Text('Keyboard content'),
              ),
            ],
            sections: [
              MobileRemoteActionSection(
                id: 'android',
                title: const Text('Android device actions'),
                actions: [
                  MobileRemoteActionItem(
                    child: const Text('Home'),
                    onPressed: () {},
                  ),
                ],
              ),
            ],
            actions: [
              MobileRemoteActionItem(
                child: const Text('Reset canvas'),
                onPressed: () => reset = true,
              ),
            ],
            navigationItems: [
              MobileRemoteNavigationItem(
                id: 'custom-buttons',
                child: const Text('Customize keyboard buttons'),
                onPressed: () {},
              ),
            ],
          ),
        ),
      ),
    );

    expect(find.text('Reset canvas'), findsOneWidget);
    expect(find.text('Session actions'), findsNothing);
    expect(
      find.byKey(const Key('mobile-remote-actions-open-session')),
      findsNothing,
    );
    final keyboardY = tester
        .getTopLeft(
          find.byKey(const Key('mobile-remote-actions-open-keyboard')),
        )
        .dy;
    final customizeY = tester
        .getTopLeft(
          find.byKey(const Key('mobile-remote-actions-open-custom-buttons')),
        )
        .dy;
    final androidY = tester
        .getTopLeft(find.byKey(const Key('mobile-remote-actions-open-android')))
        .dy;
    final resetY = tester.getTopLeft(find.text('Reset canvas')).dy;
    expect(keyboardY, lessThan(customizeY));
    expect(customizeY, lessThan(androidY));
    expect(androidY, lessThan(resetY));
    await tester.tap(find.text('Reset canvas'));
    expect(reset, isTrue);
    expect(find.byKey(const Key('mobile-remote-actions-root')), findsOneWidget);
  });

  testWidgets('keyboard submenu updates modes and keyboard toggles', (
    tester,
  ) async {
    String? selectedMode;
    String? selectedInputMode;
    bool? reverseWheel;
    bool? physicalKeyInput;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteActionsContent(
            sections: [
              MobileRemoteActionSection(
                id: 'keyboard',
                title: const Text('Keyboard settings'),
                content: MobileRemoteKeyboardSettingsContent(
                  mode: 'map',
                  modes: [
                    MobileRemoteRadioItem(
                      value: 'legacy',
                      child: const Text('Legacy mode'),
                      onChanged: (value) => selectedMode = value,
                    ),
                    MobileRemoteRadioItem(
                      value: 'map',
                      child: const Text('Map mode'),
                      onChanged: (value) => selectedMode = value,
                    ),
                  ],
                  inputMode: kKeyboardInputModeAuto,
                  inputModes: [
                    MobileRemoteRadioItem(
                      value: kKeyboardInputModeAuto,
                      child: const Text('Auto input'),
                      onChanged: (value) => selectedInputMode = value,
                    ),
                    MobileRemoteRadioItem(
                      value: kKeyboardInputModeText,
                      child: const Text('Text input'),
                      onChanged: (value) => selectedInputMode = value,
                    ),
                  ],
                  toggles: [
                    MobileRemoteToggleItem(
                      id: 'reverse-wheel',
                      value: false,
                      child: const Text('Reverse mouse wheel'),
                      onChanged: (value) => reverseWheel = value,
                    ),
                    MobileRemoteToggleItem(
                      id: 'physical-key-input',
                      value: false,
                      child: const Text(
                        'Physical key input (VM compatibility)',
                      ),
                      onChanged: (value) => physicalKeyInput = value,
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );

    await tester.tap(
      find.byKey(const Key('mobile-remote-actions-open-keyboard')),
    );
    await tester.pump();
    expect(
      find.byKey(const Key('mobile-remote-keyboard-settings')),
      findsOneWidget,
    );

    await tester.tap(find.text('Legacy mode'));
    await tester.pump();
    expect(selectedMode, 'legacy');

    await tester.tap(find.text('Text input'));
    await tester.pump();
    expect(selectedInputMode, kKeyboardInputModeText);

    await tester.tap(find.text('Reverse mouse wheel'));
    await tester.pump();
    expect(reverseWheel, isTrue);

    await tester.tap(find.text('Physical key input (VM compatibility)'));
    await tester.pump();
    expect(physicalKeyInput, isTrue);
  });

  testWidgets('iOS options use adaptive switches', (tester) async {
    bool? changed;

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteOptionsContent(
            toggles: [
              MobileRemoteToggleItem(
                id: 'monitor-toolbar',
                value: false,
                child: const Text('Show monitor toolbar'),
                onChanged: (value) => changed = value,
              ),
            ],
          ),
        ),
      ),
    );
    await tester.pump();

    expect(find.byType(CupertinoSwitch), findsOneWidget);
    expect(find.byType(CheckboxListTile), findsNothing);
    await tester.tap(find.text('Show monitor toolbar'));
    await tester.pump();
    expect(changed, isTrue);
    expect(
      tester.widget<CupertinoSwitch>(find.byType(CupertinoSwitch)).value,
      isTrue,
    );
  }, variant: const TargetPlatformVariant({TargetPlatform.iOS}));

  testWidgets('iOS keyboard settings use adaptive switches', (tester) async {
    bool? changed;

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileRemoteKeyboardSettingsContent(
            mode: kKeyLegacyMode,
            modes: const [],
            toggles: [
              MobileRemoteToggleItem(
                id: 'physical-key-input',
                value: false,
                child: const Text('Physical key input'),
                onChanged: (value) => changed = value,
              ),
            ],
          ),
        ),
      ),
    );
    await tester.pump();

    expect(find.byType(CupertinoSwitch), findsOneWidget);
    expect(find.byType(CheckboxListTile), findsNothing);
    await tester.tap(find.text('Physical key input'));
    await tester.pump();
    expect(changed, isTrue);
    expect(
      tester.widget<CupertinoSwitch>(find.byType(CupertinoSwitch)).value,
      isTrue,
    );
  }, variant: const TargetPlatformVariant({TargetPlatform.iOS}));

  testWidgets('shared edge-size control reports session slider changes', (
    tester,
  ) async {
    double? changedValue;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: EdgeThicknessControl(
            value: 100,
            onChanged: (value) => changedValue = value,
          ),
        ),
      ),
    );

    await tester.drag(
      find.byKey(const Key('edge-thickness-slider')),
      const Offset(80, 0),
    );
    await tester.pump();
    expect(changedValue, isNotNull);
    expect(changedValue!, greaterThan(100));
  });

  testWidgets('system Back leaves an options section before the page', (
    tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (context) => TextButton(
            onPressed: () => Navigator.push(
              context,
              MaterialPageRoute<void>(
                builder: (_) => Scaffold(
                  body: MobileRemoteOptionsContent(
                    showTitle: false,
                    radioSections: [
                      MobileRemoteRadioSection(
                        id: 'keyboard',
                        value: '',
                        items: const [],
                        heading: const Text('Keyboard'),
                        content: const Text('Keyboard options'),
                      ),
                    ],
                    toggles: [
                      MobileRemoteToggleItem(
                        id: 'texture',
                        value: true,
                        child: const Text('Use texture rendering'),
                        subtitle: const Text('Smoother pictures'),
                        onChanged: (_) {},
                      ),
                    ],
                  ),
                ),
              ),
            ),
            child: const Text('Display settings'),
          ),
        ),
      ),
    );
    await tester.tap(find.text('Display settings'));
    await tester.pumpAndSettle();
    final tip = tester.widget<MobileMenuSwitchRow>(
      find.byType(MobileMenuSwitchRow),
    );
    expect((tip.subtitle as Text).data, 'Smoother pictures');
    await tester.tap(find.text('Keyboard'));
    await tester.pumpAndSettle();
    expect(find.text('Keyboard options'), findsOneWidget);
    if (defaultTargetPlatform == TargetPlatform.iOS) {
      // The edge swipe must still leave the page.
      final route = ModalRoute.of(tester.element(find.text('Keyboard options')));
      expect(route!.popGestureEnabled, isTrue);
      return;
    }

    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(find.text('Keyboard options'), findsNothing);
    expect(find.text('Keyboard'), findsOneWidget);

    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(find.text('Display settings'), findsOneWidget);
    expect(find.text('Keyboard'), findsNothing);
  }, variant: const TargetPlatformVariant({
    TargetPlatform.android,
    TargetPlatform.iOS,
  }));
}
