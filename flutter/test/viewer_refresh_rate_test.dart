import 'dart:ui' show Display, FlutterView;

import 'package:flutter_hbb/utils/viewer_refresh_rate.dart';
import 'package:flutter_test/flutter_test.dart';

class _ViewerDisplay extends Fake implements Display {
  _ViewerDisplay(this.refreshRate);

  @override
  final double refreshRate;
}

class _ViewerView extends Fake implements FlutterView {
  _ViewerView(this._readDisplay);

  final Display Function() _readDisplay;

  @override
  Display get display => _readDisplay();
}

void main() {
  test('refresh rate is passed in thousandths of a hertz', () {
    expect(viewerRefreshMillihz(60), 60000);
    expect(viewerRefreshMillihz(59.94), 59940);
    expect(viewerRefreshMillihz(143.998), 143998);
  });

  test('a rate the platform cannot name is passed as unknown', () {
    expect(viewerRefreshMillihz(null), 0);
    expect(viewerRefreshMillihz(0), 0);
    expect(viewerRefreshMillihz(-60), 0);
    expect(viewerRefreshMillihz(double.nan), 0);
    expect(viewerRefreshMillihz(double.infinity), 0);
    expect(viewerRefreshMillihz(100000), 0);
  });

  test('only a change is reported', () {
    final reported = <int>[];
    final reporter = ViewerRefreshRateReporter(reported.add);
    reporter.update(60);
    reporter.update(60);
    reporter.update(60.0001);
    reporter.update(144);
    reporter.update(null);
    reporter.update(null);
    expect(reported, [60000, 144000, 0]);
  });

  test(
    'a missing view display reports unknown until it is available again',
    () {
      final reported = <int>[];
      final reporter = ViewerRefreshRateReporter(reported.add);
      Display? display = _ViewerDisplay(144);
      final view = _ViewerView(() => display!);

      reporter.updateFromView(view);
      display = null;
      reporter.updateFromView(view);
      reporter.updateFromView(_ViewerView(() => throw AssertionError()));
      reporter.updateFromView(null);
      display = _ViewerDisplay(60);
      reporter.updateFromView(view);

      expect(reported, [144000, 0, 60000]);
    },
  );
}
