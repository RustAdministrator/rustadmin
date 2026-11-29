import 'dart:ui' as ui;

import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/hidden_frames.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Future<ui.Image> image(WidgetTester tester) async =>
      (await tester.runAsync(() => createTestImage(width: 4, height: 4)))!;

  // The states an application passes on its way to the background and back.
  void hide(WidgetTester tester) {
    for (final state in [
      AppLifecycleState.inactive,
      AppLifecycleState.hidden,
      AppLifecycleState.paused,
    ]) {
      tester.binding.handleAppLifecycleStateChanged(state);
    }
  }

  void show(WidgetTester tester) {
    for (final state in [
      AppLifecycleState.hidden,
      AppLifecycleState.inactive,
      AppLifecycleState.resumed,
    ]) {
      tester.binding.handleAppLifecycleStateChanged(state);
    }
  }

  setUp(() {
    TestWidgetsFlutterBinding.ensureInitialized()
        .handleAppLifecycleStateChanged(AppLifecycleState.resumed);
  });

  testWidgets('on screen a retired image waits for the next frame', (
    tester,
  ) async {
    final retired = RetiredImages();
    final a = await image(tester);

    retired.retire(a);
    expect(a.debugDisposed, isFalse);
    expect(retired.waiting, 1);

    await tester.pump();
    expect(a.debugDisposed, isTrue);
    expect(retired.waiting, 0);
  });

  testWidgets(
      'hidden, every retired image is disposed at once: no frame will come for it',
      (tester) async {
    final retired = RetiredImages();
    final before = await image(tester);
    retired.retire(before);
    expect(before.debugDisposed, isFalse);

    hide(tester);
    addTearDown(() => show(tester));
    // What a decoder produces in the background: frame after frame, none drawn.
    final images = <ui.Image>[];
    for (var i = 0; i < 40; i++) {
      final next = await image(tester);
      images.add(next);
      retired.retire(next);
      expect(retired.waiting, 0);
    }

    expect(before.debugDisposed, isTrue);
    expect(images.every((image) => image.debugDisposed), isTrue);
  });

  testWidgets('a view that falls behind keeps no more than the limit', (
    tester,
  ) async {
    final retired = RetiredImages(limit: 2);
    final a = await image(tester);
    final b = await image(tester);
    final c = await image(tester);

    retired
      ..retire(a)
      ..retire(b)
      ..retire(c);
    expect(a.debugDisposed, isTrue);
    expect(b.debugDisposed, isFalse);
    expect(c.debugDisposed, isFalse);
    expect(retired.waiting, 2);

    await tester.pump();
    expect(b.debugDisposed, isTrue);
    expect(c.debugDisposed, isTrue);
  });

  testWidgets('retiring nothing is harmless', (tester) async {
    final retired = RetiredImages();
    retired.retire(null);
    retired.retireAll(const []);
    expect(retired.waiting, 0);
  });

  testWidgets('frames are skipped only while hidden, then refreshed once', (
    tester,
  ) async {
    final refreshed = <Set<int>>[];
    final skips = HiddenFrameSkips(refreshed.add);

    expect(skips.shouldSkip(0), isFalse);
    await tester.pump();
    expect(refreshed, isEmpty);

    hide(tester);
    expect(skips.shouldSkip(0), isTrue);
    expect(skips.shouldSkip(0), isTrue);
    expect(skips.shouldSkip(1), isTrue);
    expect(skips.count, 3);
    // Still hidden: no frame, nothing is asked of the host.
    await tester.pump();
    expect(refreshed, isEmpty);

    show(tester);
    expect(skips.shouldSkip(0), isFalse);
    tester.binding.scheduleFrame();
    await tester.pump();
    expect(refreshed, [
      {0, 1},
    ]);
    expect(skips.count, 0);

    // Nothing more on the frames that follow.
    tester.binding.scheduleFrame();
    await tester.pump();
    expect(refreshed.length, 1);
  });

  testWidgets('a closed session forgets its skipped frames', (tester) async {
    final refreshed = <Set<int>>[];
    final skips = HiddenFrameSkips(refreshed.add);
    hide(tester);
    expect(skips.shouldSkip(0), isTrue);
    skips.clear();
    show(tester);
    tester.binding.scheduleFrame();
    await tester.pump();
    expect(refreshed, isEmpty);
  });

  test('hidden means the states in which Flutter draws no frames', () {
    expect(appLifecycleIsHidden(AppLifecycleState.resumed), isFalse);
    expect(appLifecycleIsHidden(AppLifecycleState.inactive), isFalse);
    expect(appLifecycleIsHidden(AppLifecycleState.hidden), isTrue);
    expect(appLifecycleIsHidden(AppLifecycleState.paused), isTrue);
    expect(appLifecycleIsHidden(AppLifecycleState.detached), isTrue);
  });
}
