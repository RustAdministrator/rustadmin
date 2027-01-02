import 'dart:ui' show Tristate;

import 'package:flutter/cupertino.dart' show CupertinoButton;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  const sheet = Key('mobile-menu-sheet');
  const close = Key('mobile-menu-sheet-close');

  testWidgets(
    'flat rows align with the title and use the sheet surface',
    (tester) async {
      const group = Key('rows');
      tester.view.physicalSize = const Size(390, 640);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      await tester.pumpWidget(
        MaterialApp(
          home: MobileMenuSheet(
            title: const Text('More actions'),
            onClose: () {},
            child: MobileMenuGroup(
              key: group,
              children: [
                MobileMenuRow(title: const Text('Reset canvas'), onTap: () {}),
                MobileMenuRow(title: const Text('Refresh'), onTap: () {}),
              ],
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      final title = tester.getTopLeft(find.text('More actions'));
      expect(tester.getTopLeft(find.text('Reset canvas')).dx, title.dx);
      expect(tester.getTopLeft(find.text('Refresh')).dx, title.dx);
      expect(title.dx, mobileMenuInset);
      expect(tester.widget<Material>(find.byKey(sheet)).elevation, 0);
      expect(
        find.descendant(of: find.byKey(group), matching: find.byType(Material)),
        findsNothing,
      );
      final ios = mobileMenuUsesCupertino(tester.element(find.byKey(sheet)));
      expect(
        find.byType(CupertinoButton),
        ios ? findsNWidgets(3) : findsNothing,
      );
      expect(find.byType(ListTile), ios ? findsNothing : findsNWidgets(2));
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );

  testWidgets('menu sheet fits short content and is bounded in a wide window', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(900, 500));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    var closed = false;
    await tester.pumpWidget(
      MaterialApp(
        home: MobileMenuSheet(
          title: const Text('More actions'),
          onClose: () => closed = true,
          child: const MobileMenuGroup(
            children: [MobileMenuRow(title: Text('Reset canvas'))],
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    final bounds = tester.getRect(find.byKey(sheet));
    expect(bounds.width, 560);
    expect(bounds.bottom, 500);
    expect(bounds.height, lessThan(200));
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    expect(closed, isTrue);
  });

  testWidgets(
    'large text and keyboard leave the sheet actions reachable',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(360, 440));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      const last = Key('last-action');
      var selected = false;
      await tester.pumpWidget(
        MaterialApp(
          builder: (context, child) => MobileSystemTextScaler(
            scaler: const TextScaler.linear(2),
            child: MediaQuery(
              data: MediaQuery.of(context).copyWith(
                viewInsets: const EdgeInsets.only(bottom: 150),
                textScaler: TextScaler.noScaling,
              ),
              child: child!,
            ),
          ),
          home: MobileMenuSheet(
            title: const Text('Display and session options'),
            onClose: () {},
            child: MobileMenuGroup(
              children: [
                for (var index = 0; index < 8; index++)
                  MobileMenuRow(title: Text('Session action ${index + 1}')),
                MobileMenuRow(
                  key: last,
                  title: const Text('Restore defaults'),
                  onTap: () => selected = true,
                ),
              ],
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(tester.getBottomLeft(find.byKey(sheet)).dy, 290);
      expect(find.byKey(close).hitTestable(), findsOneWidget);
      final title = tester.element(find.text('Session action 1'));
      expect(MediaQuery.textScalerOf(title).scale(16), 32);
      await tester.ensureVisible(find.byKey(last));
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(last));
      expect(selected, isTrue);
      expect(tester.takeException(), isNull);
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );

  testWidgets(
    'a switch row is one control that toggles from its label',
    (tester) async {
      final semantics = tester.ensureSemantics();
      final changes = <bool>[];
      Widget row({required bool enabled}) => MaterialApp(
        home: MobileMenuSurface(
          child: MobileMenuGroup(
            children: [
              MobileMenuSwitchRow(
                title: const Text('Mute'),
                subtitle: const Text('No sound from the remote device'),
                value: false,
                onChanged: enabled ? changes.add : null,
              ),
            ],
          ),
        ),
      );
      await tester.pumpWidget(row(enabled: true));

      await tester.tap(find.text('Mute'));
      expect(changes, [true]);
      final node = tester.getSemantics(find.text('Mute')).getSemanticsData();
      expect(node.label, contains('No sound from the remote device'));
      expect(node.flagsCollection.isToggled, Tristate.isFalse);
      expect(node.flagsCollection.isEnabled, Tristate.isTrue);

      await tester.pumpWidget(row(enabled: false));
      await tester.tap(find.text('Mute'));
      expect(changes, [true]);
      expect(
        tester
            .getSemantics(find.text('Mute'))
            .getSemanticsData()
            .flagsCollection
            .isEnabled,
        Tristate.isFalse,
      );
      semantics.dispose();
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );

  testWidgets(
    'a picture in front of a row keeps its shape',
    (tester) async {
      const picture = Key('picture');
      await tester.pumpWidget(
        const MaterialApp(
          home: MobileMenuSurface(
            child: Column(
              children: [
                MobileMenuRow(
                  leading: SizedBox.square(key: picture, dimension: 28),
                  title: Text('Account'),
                ),
              ],
            ),
          ),
        ),
      );
      expect(tester.getSize(find.byKey(picture)), const Size.square(28));
    },
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );

  testWidgets('slider tracks stand out from the menu surface', (tester) async {
    for (final brightness in Brightness.values) {
      await tester.pumpWidget(
        MaterialApp(
          theme: ThemeData(brightness: brightness, useMaterial3: false),
          home: MobileMenuSurface(
            child: Slider(value: 0.5, onChanged: (_) {}),
          ),
        ),
      );
      await tester.pumpAndSettle();
      final context = tester.element(find.byType(Slider));
      expect(
        SliderTheme.of(context).inactiveTrackColor,
        isNot(Theme.of(context).colorScheme.surface),
      );
    }
  });
}
