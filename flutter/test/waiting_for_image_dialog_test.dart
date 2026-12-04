import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding implements Rustadmin {
  int imageTimeouts = 0;

  @override
  String translate({
    required String name,
    required String locale,
    dynamic hint,
  }) => name;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<void> sessionOnWaitingForImageDialogShow({
    required SessionID sessionId,
    dynamic hint,
  }) async {}

  @override
  Future<void> sessionInputOsPassword({
    required SessionID sessionId,
    required String value,
    dynamic hint,
  }) async {
    imageTimeouts++;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.initForTest(binding);
    await initGlobalFFI();
  });

  testWidgets('a repeated wait replaces the dialog and its timer', (
    tester,
  ) async {
    await tester.pumpWidget(
      MaterialApp(navigatorKey: globalKey, home: const Scaffold()),
    );
    final model = gFFI.ffiModel;
    model.waitForFirstImage.value = true;
    for (var i = 0; i < 2; i++) {
      model.showConnectedWaitingForImage(
        gFFI.dialogManager,
        gFFI.sessionId,
        'success',
        'Successful',
        kMsgboxTextWaitingForImage,
      );
    }
    await tester.pump();
    expect(find.text(kMsgboxTextWaitingForImage), findsOneWidget);

    await tester.pump(const Duration(milliseconds: 1500));
    expect(binding.imageTimeouts, 1);
    gFFI.dialogManager.dismissAll();
    model.waitForFirstImage.value = false;
    await tester.pumpAndSettle();
    expect(find.text(kMsgboxTextWaitingForImage), findsNothing);
  });
}
