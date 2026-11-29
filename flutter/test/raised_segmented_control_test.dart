import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/raised_segmented_control.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Widget host({
    required String selected,
    ValueChanged<String>? onChanged,
    double width = 300,
  }) {
    return MaterialApp(
      home: Scaffold(
        body: Center(
          child: SizedBox(
            width: width,
            child: RaisedSegmentedControl<String>(
              segments: const [
                RaisedSegment(value: 'a', label: 'One'),
                RaisedSegment(value: 'b', label: 'Two'),
                RaisedSegment(value: 'c', label: 'Three'),
              ],
              selected: selected,
              onChanged: onChanged,
            ),
          ),
        ),
      ),
    );
  }

  testWidgets('a tap reports the other value, not the selected one', (
    tester,
  ) async {
    final chosen = <String>[];
    await tester.pumpWidget(host(selected: 'a', onChanged: chosen.add));

    await tester.tap(find.text('One'));
    expect(chosen, isEmpty);
    await tester.tap(find.text('Three'));
    expect(chosen, ['c']);
  });

  testWidgets('the thumb sits under the selected segment and follows it', (
    tester,
  ) async {
    Rect thumb() =>
        tester.getRect(find.byKey(const ValueKey('raised-segmented-thumb')));
    await tester.pumpWidget(host(selected: 'a', onChanged: (_) {}));
    expect(thumb().contains(tester.getCenter(find.text('One'))), isTrue);

    await tester.pumpWidget(host(selected: 'c', onChanged: (_) {}));
    await tester.pumpAndSettle();
    expect(thumb().contains(tester.getCenter(find.text('Three'))), isTrue);
    expect(thumb().contains(tester.getCenter(find.text('One'))), isFalse);
  });

  testWidgets('without a callback nothing is reported', (tester) async {
    await tester.pumpWidget(host(selected: 'a'));
    await tester.tap(find.text('Two'));
    expect(tester.takeException(), isNull);
  });

  testWidgets('a size fitted by the caller is used as it is', (tester) async {
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SizedBox(
            width: 120,
            child: RaisedSegmentedControl<String>(
              segments: const [
                RaisedSegment(value: 'a', label: 'A long label'),
                RaisedSegment(value: 'b', label: 'B'),
              ],
              selected: 'a',
              onChanged: (_) {},
              fontSize: 9,
              fitLabels: false,
            ),
          ),
        ),
      ),
    );
    for (final label in ['A long label', 'B']) {
      expect(tester.widget<Text>(find.text(label)).style?.fontSize, 9);
    }
    expect(tester.takeException(), isNull);
  });

  test('labels keep the wanted size when they fit, and shrink together', () {
    const style = TextStyle(fontFamily: 'Ahem');
    // In the test font every character is as wide as the font size.
    expect(
      RaisedSegmentedControl.fittedFontSize(
        labels: const ['abc', 'abcdef'],
        fontSize: 10,
        available: 60,
        style: style,
      ),
      10,
    );
    expect(
      RaisedSegmentedControl.fittedFontSize(
        labels: const ['abc', 'abcdefgh'],
        fontSize: 10,
        available: 60,
        style: style,
      ),
      closeTo(7.5, 0.01),
    );
    // Not below half the wanted size; the label is cut with an ellipsis then.
    expect(
      RaisedSegmentedControl.fittedFontSize(
        labels: const ['abcdefghijklmnopqrstuvwxyz'],
        fontSize: 10,
        available: 60,
        style: style,
      ),
      5,
    );
  });
}
