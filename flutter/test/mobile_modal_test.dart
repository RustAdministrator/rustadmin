import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  const sheet = Key('mobile-menu-sheet');
  const close = Key('mobile-menu-sheet-close');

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
            children: [ListTile(title: Text('Reset canvas'))],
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

  testWidgets('large text and keyboard leave the sheet actions reachable', (
    tester,
  ) async {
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
                ListTile(title: Text('Session action ${index + 1}')),
              ListTile(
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
  });
}
