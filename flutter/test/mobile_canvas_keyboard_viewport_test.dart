import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/mobile/mobile_viewport.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Bridge implements Rustadmin {
  @override
  dynamic noSuchMethod(Invocation invocation) {
    switch (invocation.memberName) {
      case #translate:
        return invocation.namedArguments[#name] as String;
      case #mainGetUserDefaultOption:
      case #mainGetLocalOption:
      case #getLocalFlutterOption:
      case #mainSupportedInputSource:
      case #mainGetDisplays:
        return '';
      case #isDisableAb:
      case #isDisableAccount:
      case #isDisableGroupPanel:
      case #mainCurrentIsWayland:
      case #mainHasFileClipboard:
        return false;
      case #mainSetOption:
      case #mainSetLocalOption:
      case #setLocalFlutterOption:
      case #mainInitInputSource:
      case #sessionSendMouse:
        return Future<void>.value();
    }
    return super.noSuchMethod(invocation);
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late bool previousIsMobile;
  late FFI ffi;

  setUpAll(() {
    isTest = true;
    platformFFI.initForTest(_Bridge());
  });

  setUp(() {
    previousIsMobile = isMobile;
    isMobile = true;
    ffi = FFI(null)..id = 'mobile-fit-viewport-test';
  });

  tearDown(() {
    ffi.canvasModel.clear();
    ffi.inputModel.disposeRelativeMouseMode();
    isMobile = previousIsMobile;
  });

  void keyboard(WidgetTester tester, {required bool visible}) {
    tester.view.viewInsets = FakeViewPadding(bottom: visible ? 300 : 0);
    final bar = visible
        ? Rect.fromLTWH(0, tester.view.physicalSize.height - 360, 393, 60)
        : null;
    ffi.cursorModel.keyHelpToolsVisibilityChanged(bar, bar, visible);
  }

  for (final screen in [const Size(393, 873), const Size(873, 393)]) {
    for (final mode in MobileRemoteViewScaleMode.values) {
      testWidgets(
        '${mode.label} ignores keyboard insets after reconnect on $screen',
        (tester) async {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = screen;
          tester.view.viewPadding = const FakeViewPadding(top: 24);
          tester.view.padding = const FakeViewPadding(top: 24);
          addTearDown(tester.view.reset);
          final canvas = ffi.canvasModel;
          canvas.applyMobileViewScaleMode(mode);
          final fullSize = canvas.size;
          final originalScale = canvas.scale;

          keyboard(tester, visible: true);
          // The background-timeout cleanup clears the canvas, but UIKit/IME
          // metrics can still include the keyboard when the new session fits.
          canvas.clear();
          canvas.requestMobileViewFit(mode: mode);
          await canvas.updateViewStyle();
          expect(canvas.size.height, lessThan(fullSize.height));
          expect(canvas.getSize(includeKeyboardArea: true), fullSize);
          expect(canvas.scale, closeTo(originalScale, 0.000001));

          // Explicit mode selection while typing must use the same full size.
          canvas.applyMobileViewScaleMode(mode);
          expect(canvas.scale, closeTo(originalScale, 0.000001));
          keyboard(tester, visible: false);
          await tester.pump(const Duration(milliseconds: 200));
          expect(canvas.size, fullSize);
          expect(canvas.scale, closeTo(originalScale, 0.000001));
        },
      );
    }
  }

  testWidgets('the view follows the key bar once the keyboard has settled', (
    tester,
  ) async {
    final canvas = ffi.canvasModel;
    await canvas.updateViewStyle();
    // The model reads the window directly; the insets of a test view do not reach it, so
    // the keyboard is only the bar here, which stands on it.
    final full = canvas.size.height;
    Rect bar(double top) => Rect.fromLTWH(0, top, canvas.size.width, 60);

    // The keyboard begins to slide in: the bar is first measured near the bottom.
    final low = bar(full - 60);
    ffi.cursorModel.keyHelpToolsVisibilityChanged(low, low, true);
    await tester.pump(const Duration(milliseconds: 150));
    expect(canvas.size.height, low.top);

    // It settles above the keyboard: the visible area ends at the bar's new top, so the
    // bar covers none of the remote screen shown above it.
    final settled = bar(full - 300);
    ffi.cursorModel.keyHelpToolsVisibilityChanged(settled, settled, true);
    await tester.pump(const Duration(milliseconds: 50));
    // Moves during the slide wait for the last one.
    expect(canvas.size.height, low.top);
    await tester.pump(const Duration(milliseconds: 100));
    expect(canvas.size.height, settled.top);

    // After the user has panned or zoomed, the view stays where the user put it.
    canvas.isMobileCanvasChanged = true;
    final taller = bar(full - 340);
    ffi.cursorModel.keyHelpToolsVisibilityChanged(taller, taller, true);
    await tester.pump(const Duration(milliseconds: 150));
    expect(canvas.size.height, settled.top);

    ffi.cursorModel.keyHelpToolsVisibilityChanged(null, null, false);
    await tester.pump(const Duration(milliseconds: 200));
    expect(canvas.size.height, full);
  });

  testWidgets(
    'default reconnect fit and minimum zoom ignore the key-help bar',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(873, 393);
      addTearDown(tester.view.reset);
      final canvas = ffi.canvasModel;
      await canvas.updateViewStyle();
      final defaultScale = canvas.scale;
      canvas.applyMobileViewScaleMode(MobileRemoteViewScaleMode.fitAll);
      final minimumScale = canvas.scale;

      // Cover a stale custom-key bar before the native inset becomes nonzero.
      const bar = Rect.fromLTWH(0, 150, 873, 60);
      ffi.cursorModel.keyHelpToolsVisibilityChanged(bar, bar, true);
      canvas.clear();
      await canvas.updateViewStyle();
      expect(canvas.mobileViewScaleMode, MobileRemoteViewScaleMode.fitHeight);
      expect(canvas.scale, closeTo(defaultScale, 0.000001));
      canvas.update(0, 0, 0.00001);
      await canvas.updateViewStyle();
      expect(canvas.scale, closeTo(minimumScale, 0.000001));
      expect(canvas.size.height, lessThan(200));
    },
  );
}
