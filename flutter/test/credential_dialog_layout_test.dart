import 'package:flutter/cupertino.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_test/flutter_test.dart';

class _CredentialBridge implements Rustadmin {
  @override
  String translate({
    required String name,
    required String locale,
    dynamic hint,
  }) => name;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Widget dialog({
  required int fields,
  String description = '',
  String title = 'Credentials',
  bool mobilePresentation = false,
  bool includeCancel = false,
}) => MaterialApp(
  // Ahem is wider than UI fonts; keep the reference title below the width cap.
  theme: MyTheme.lightTheme.copyWith(
    textTheme: MyTheme.lightTheme.textTheme.copyWith(
      titleLarge: const TextStyle(fontSize: 12),
    ),
  ),
  home: Scaffold(
    body: Builder(
      builder: (context) => CustomAlertDialog(
        mobilePresentation: mobilePresentation,
        preferredContentWidth: credentialDialogWidth(context),
        title: Row(
          mainAxisAlignment: MainAxisAlignment.center,
          children: [
            const Icon(Icons.password_rounded),
            const SizedBox(width: 10),
            Flexible(child: Text(title)),
          ],
        ),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (description.isNotEmpty) Text(description),
            for (var i = 0; i < fields; i++)
              TextField(decoration: InputDecoration(labelText: 'Field $i')),
          ],
        ),
        actions: [
          if (includeCancel)
            TextButton(onPressed: () {}, child: const Text('Cancel')),
          TextButton(onPressed: () {}, child: const Text('Continue')),
        ],
      ),
    ),
  ),
);

Widget decisionDialog({TextScaler scaler = TextScaler.noScaling}) => MaterialApp(
  builder: (context, child) => MobileSystemTextScaler(
    scaler: scaler,
    child: child!,
  ),
  home: Scaffold(
    body: CustomAlertDialog(
      mobilePresentation: true,
      mobileDecision: true,
      content: msgboxContent('info', 'Connection', 'Allow this connection?'),
      actions: [
        TextButton(onPressed: () {}, child: const Text('Cancel')),
        TextButton(onPressed: () {}, child: const Text('Allow')),
      ],
    ),
  ),
);

void main() {
  setUpAll(() {
    isTest = true;
    platformFFI.initForTest(_CredentialBridge());
  });

  testWidgets(
    'credential dialogs keep the same width and fit their own height',
    (tester) async {
      await tester.pumpWidget(dialog(fields: 1));
      await tester.pumpAndSettle();
      final small = tester.getSize(find.byType(IntrinsicWidth).first);
      await tester.pumpWidget(
        dialog(
          fields: 3,
          description: 'Enter your login credentials.',
          title: 'A longer translated title for administrator credentials',
        ),
      );
      await tester.pumpAndSettle();
      final large = tester.getSize(find.byType(IntrinsicWidth).first);
      expect(large.width, small.width);
      expect(large.height, greaterThan(small.height));
      expect(
        tester.getSize(find.byType(TextField).first).width,
        tester
            .widget<CustomAlertDialog>(find.byType(CustomAlertDialog))
            .preferredContentWidth,
      );
      expect(tester.takeException(), isNull);
    },
  );

  testWidgets('narrow screen and long text scroll without hiding the actions', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(360, 420);
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await tester.pumpWidget(
      dialog(
        fields: 3,
        description: List.filled(50, 'Long translated text.').join(' '),
      ),
    );
    await tester.pumpAndSettle();
    expect(
      tester.getSize(find.byType(TextField).first).width,
      lessThan(
        tester
            .widget<CustomAlertDialog>(find.byType(CustomAlertDialog))
            .preferredContentWidth!,
      ),
    );
    expect(find.byType(SingleChildScrollView), findsWidgets);
    expect(tester.getBottomRight(find.text('Continue')).dy, lessThan(420));
    expect(tester.takeException(), isNull);
  });

  testWidgets(
    'mobile credential dialogs use the modern scoped presentation',
    (tester) async {
      await tester.pumpWidget(
        dialog(fields: 1, mobilePresentation: true, includeCancel: true),
      );
      await tester.pumpAndSettle();

      expect(find.byType(MobileModalScope), findsOneWidget);
      expect(find.byType(TextButton), findsNWidgets(2));
      expect(find.byType(TextButtonTheme), findsNothing);
      final alert = tester.widget<AlertDialog>(find.byType(AlertDialog));
      expect(alert.shape, isA<RoundedRectangleBorder>());
      expect(
        (alert.shape! as RoundedRectangleBorder).side,
        BorderSide.none,
      );
      expect(alert.surfaceTintColor, Colors.transparent);
      expect(tester.takeException(), isNull);
    },
    variant: TargetPlatformVariant({TargetPlatform.android, TargetPlatform.iOS}),
  );

  testWidgets(
    'mobile decision dialogs use native actions for each platform',
    (tester) async {
      await tester.pumpWidget(decisionDialog());
      await tester.pumpAndSettle();

      if (defaultTargetPlatform == TargetPlatform.iOS) {
        expect(find.byType(CupertinoAlertDialog), findsOneWidget);
        expect(find.byType(CupertinoDialogAction), findsNWidgets(2));
        expect(find.byType(AlertDialog), findsNothing);
        expect(find.byType(Icon), findsNothing);
        expect(find.text('Connection'), findsOneWidget);
      } else {
        expect(find.byType(AlertDialog), findsOneWidget);
        expect(find.byType(CupertinoAlertDialog), findsNothing);
        expect(find.byType(TextButton), findsNWidgets(2));
      }
      expect(tester.takeException(), isNull);
    },
    variant: TargetPlatformVariant({TargetPlatform.android, TargetPlatform.iOS}),
  );

  testWidgets('Android alert keeps matching insets at 200% text', (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(360, 640);
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await tester.pumpWidget(decisionDialog(scaler: const TextScaler.linear(2)));
    await tester.pumpAndSettle();

    final surface = find.byWidgetPredicate(
      (widget) => widget is Material && widget.type == MaterialType.card,
    );
    final left = tester.getTopLeft(surface).dx + mobileMenuInset;
    expect(tester.getTopLeft(find.text('Connection')).dx, left);
    expect(tester.getTopLeft(find.text('Allow this connection?')).dx, left);
    expect(find.text('Allow').hitTestable(), findsOneWidget);
    expect(tester.takeException(), isNull);
  }, variant: const TargetPlatformVariant({TargetPlatform.android}));
}
