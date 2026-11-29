import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:toggle_switch/toggle_switch.dart';

void main() {
  for (final isVertical in [false, true]) {
    final orientation = isVertical ? 'vertical' : 'horizontal';
    testWidgets('$orientation toggle switch lays out and selects its options', (
      tester,
    ) async {
      int? selectedIndex;
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: Center(
              child: ToggleSwitch(
                initialLabelIndex: 0,
                totalSwitches: 2,
                labels: const ['Local', 'Remote'],
                icons: const [Icons.phone_android, Icons.screen_share],
                isVertical: isVertical,
                onToggle: (index) => selectedIndex = index,
              ),
            ),
          ),
        ),
      );

      final local = tester.getCenter(find.text('Local'));
      final remote = tester.getCenter(find.text('Remote'));
      expect(
        isVertical ? remote.dy : remote.dx,
        greaterThan(isVertical ? local.dy : local.dx),
      );

      await tester.tap(find.text('Remote'));
      await tester.pumpAndSettle();
      expect(selectedIndex, 1);
    });
  }
}
