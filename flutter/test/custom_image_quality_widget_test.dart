import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/setting_widgets.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  Widget controls({
    double quality = 50,
    double fps = 30,
    String fpsMode = kCustomFpsModeAdaptive,
    String videoProfile = kVideoProfileStandard,
    bool textGrayscale = false,
    int textBitrateKbps = kTextDefaultBitrateKbps,
    bool textDisableAudio = false,
    Function(bool, int, bool)? setTextOptions,
    bool showTextProfile = false,
    Function(double)? setQuality,
    Function(double)? setFps,
    Function(String)? setFpsMode,
    Function(String)? setVideoProfile,
    bool showQuality = true,
    bool showFps = true,
    bool showFpsMode = true,
    bool showVideoProfile = false,
    String fpsLabel = 'FPS',
    double width = 800,
    double textScale = 1,
    String Function(String)? translateText,
  }) {
    return MaterialApp(
      home: Scaffold(
        body: MediaQuery(
          data: MediaQueryData(textScaler: TextScaler.linear(textScale)),
          child: SizedBox(
            width: width,
            child: CustomImageQualityWidget(
              initQuality: quality,
              initFps: fps,
              initFpsMode: fpsMode,
              initVideoProfile: videoProfile,
              initTextGrayscale: textGrayscale,
              initTextBitrateKbps: textBitrateKbps,
              initTextDisableAudio: textDisableAudio,
              setTextOptions: setTextOptions,
              showTextProfile: showTextProfile,
              setQuality: setQuality,
              setFps: setFps,
              setFpsMode: setFpsMode,
              setVideoProfile: setVideoProfile,
              showFps: showFps,
              showMoreQuality: true,
              showQuality: showQuality,
              showFpsMode: showFpsMode,
              showVideoProfile: showVideoProfile,
              fpsLabel: fpsLabel,
              translateText: translateText ?? (value) => value,
            ),
          ),
        ),
      ),
    );
  }

  testWidgets('debounces custom quality changes', (tester) async {
    final values = <double>[];
    await tester.pumpWidget(controls(setQuality: values.add));

    final slider = tester.widget<Slider>(
      find.byKey(const Key('custom-image-quality-slider')),
    );
    slider.onChanged?.call(85);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 999));
    expect(values, isEmpty);

    await tester.pump(const Duration(milliseconds: 1));
    expect(values, [85]);
  });

  testWidgets('profile switch cancels pending custom callbacks', (
    tester,
  ) async {
    final qualityValues = <double>[];
    final fpsValues = <double>[];
    await tester.pumpWidget(
      controls(setQuality: qualityValues.add, setFps: fpsValues.add),
    );

    tester
        .widget<Slider>(find.byKey(const Key('custom-image-quality-slider')))
        .onChanged
        ?.call(90);
    tester
        .widget<Slider>(find.byKey(const Key('custom-image-fps-slider')))
        .onChanged
        ?.call(60);
    await tester.pump();

    await tester.pumpWidget(const MaterialApp(home: SizedBox.shrink()));
    await tester.pump(const Duration(seconds: 2));

    expect(qualityValues, isEmpty);
    expect(fpsValues, isEmpty);
  });

  testWidgets('reopening custom restores the supplied values', (tester) async {
    Future<void> pumpCustom() => tester.pumpWidget(
      controls(quality: 125, fps: 15, fpsMode: kCustomFpsModeFixed),
    );

    await pumpCustom();
    expect(
      tester
          .widget<Slider>(find.byKey(const Key('custom-image-quality-slider')))
          .value,
      125,
    );
    expect(
      tester
          .widget<Slider>(find.byKey(const Key('custom-image-fps-slider')))
          .value,
      15,
    );

    await tester.pumpWidget(const MaterialApp(home: SizedBox.shrink()));
    await pumpCustom();
    expect(
      tester
          .widget<DropdownButton<String>>(
            find.byKey(const Key('custom-image-fps-mode-dropdown')),
          )
          .value,
      kCustomFpsModeFixed,
    );
  });

  testWidgets('controlled value updates do not emit user callbacks', (
    tester,
  ) async {
    final qualityValues = <double>[];
    await tester.pumpWidget(
      controls(quality: 50, setQuality: qualityValues.add),
    );

    await tester.pumpWidget(
      controls(quality: 100, setQuality: qualityValues.add),
    );
    await tester.pump(const Duration(seconds: 2));

    expect(
      tester
          .widget<Slider>(find.byKey(const Key('custom-image-quality-slider')))
          .value,
      100,
    );
    expect(qualityValues, isEmpty);

    tester
        .widget<Slider>(find.byKey(const Key('custom-image-quality-slider')))
        .onChanged
        ?.call(50);
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));

    expect(qualityValues, [50]);
  });

  testWidgets('manual quality switches Standard and Movie beside FPS', (
    tester,
  ) async {
    final profiles = <String>[];
    await tester.pumpWidget(
      controls(
        fps: 60,
        showVideoProfile: true,
        setVideoProfile: profiles.add,
      ),
    );

    expect(find.byKey(const Key('custom-image-quality-slider')), findsOneWidget);
    expect(find.byKey(const Key('custom-image-fps-slider')), findsOneWidget);
    expect(
      find.byKey(const Key('custom-image-fps-mode-dropdown')),
      findsOneWidget,
    );

    tester
        .widget<SegmentedButton<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onSelectionChanged
        ?.call({kVideoProfileMovie});
    await tester.pump();

    expect(profiles, [kVideoProfileMovie]);
    expect(find.text('Target FPS'), findsOneWidget);
    expect(
      find.byKey(const Key('custom-image-fps-mode-dropdown')),
      findsNothing,
    );
    expect(find.byKey(const Key('custom-image-quality-slider')), findsOneWidget);
  });

  testWidgets('video profile labels stay on one line at large text scale', (
    tester,
  ) async {
    await tester.pumpWidget(
      controls(
        showQuality: false,
        showFps: false,
        showVideoProfile: true,
        setVideoProfile: (_) {},
        width: 320,
        textScale: 2,
        translateText: (value) => switch (value) {
          'Standard' => 'Стандартный',
          'Movie mode' => 'Режим кино',
          _ => value,
        },
      ),
    );

    expect(
      tester
          .getSize(
            find.byKey(const Key('custom-image-video-profile-segmented')),
          )
          .height,
      40,
    );
    for (final label in ['Стандартный', 'Режим кино']) {
      final text = tester.widget<Text>(find.text(label));
      expect(text.maxLines, 1);
      expect(text.softWrap, isFalse);
    }
    expect(tester.takeException(), isNull);
  });

  testWidgets('the Text profile replaces quality and FPS with its options', (
    tester,
  ) async {
    final profiles = <String>[];
    final options = <(bool, int, bool)>[];
    await tester.pumpWidget(
      controls(
        showVideoProfile: true,
        showTextProfile: true,
        setVideoProfile: profiles.add,
        setTextOptions: (grayscale, kbps, noSound) =>
            options.add((grayscale, kbps, noSound)),
      ),
    );
    expect(find.text('Text mode'), findsOneWidget);
    expect(find.byKey(const Key('custom-image-text-grayscale-switch')),
        findsNothing);

    tester
        .widget<SegmentedButton<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onSelectionChanged
        ?.call({kVideoProfileText});
    await tester.pump();

    expect(profiles, [kVideoProfileText]);
    expect(find.byKey(const Key('custom-image-quality-slider')), findsNothing);
    expect(find.byKey(const Key('custom-image-fps-slider')), findsNothing);
    expect(
      find.byKey(const Key('custom-image-fps-mode-dropdown')),
      findsNothing,
    );
    final grayscale = tester.widget<Switch>(
      find.byKey(const Key('custom-image-text-grayscale-switch')),
    );
    // 8-bit colour by default.
    expect(grayscale.value, isFalse);
    expect(
      tester
          .widget<SegmentedButton<int>>(
            find.byKey(const Key('custom-image-text-bitrate-segmented')),
          )
          .selected,
      {kTextDefaultBitrateKbps},
    );

    grayscale.onChanged?.call(true);
    await tester.pump();
    tester
        .widget<SegmentedButton<int>>(
          find.byKey(const Key('custom-image-text-bitrate-segmented')),
        )
        .onSelectionChanged
        ?.call({500});
    await tester.pump();
    expect(options, [(true, 1000, false), (true, 500, false)]);

    // Sound is on by default; switching it off is reported with the other options.
    final sound = tester.widget<Switch>(
      find.byKey(const Key('custom-image-text-sound-switch')),
    );
    expect(sound.value, isTrue);
    sound.onChanged?.call(false);
    await tester.pump();
    expect(options.last, (true, 500, true));
    expect(
      tester
          .widget<Switch>(
            find.byKey(const Key('custom-image-text-sound-switch')),
          )
          .value,
      isFalse,
    );

    tester
        .widget<SegmentedButton<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onSelectionChanged
        ?.call({kVideoProfileStandard});
    await tester.pump();
    expect(find.byKey(const Key('custom-image-quality-slider')), findsOneWidget);
    expect(find.byKey(const Key('custom-image-fps-slider')), findsOneWidget);
    expect(find.byKey(const Key('custom-image-text-grayscale-switch')),
        findsNothing);
  });

  testWidgets('a host without the Text profile shows Standard instead', (
    tester,
  ) async {
    await tester.pumpWidget(
      controls(
        videoProfile: kVideoProfileText,
        showVideoProfile: true,
        setVideoProfile: (_) {},
      ),
    );

    expect(find.text('Text mode'), findsNothing);
    expect(
      tester
          .widget<SegmentedButton<String>>(
            find.byKey(const Key('custom-image-video-profile-segmented')),
          )
          .selected,
      {kVideoProfileStandard},
    );
    expect(find.byKey(const Key('custom-image-quality-slider')), findsOneWidget);
  });

  testWidgets('the Text profile shows a stored choice of no sound', (
    tester,
  ) async {
    await tester.pumpWidget(
      controls(
        videoProfile: kVideoProfileText,
        textDisableAudio: true,
        showVideoProfile: true,
        showTextProfile: true,
        setVideoProfile: (_) {},
        setTextOptions: (_, __, ___) {},
      ),
    );

    expect(
      tester
          .widget<Switch>(
            find.byKey(const Key('custom-image-text-sound-switch')),
          )
          .value,
      isFalse,
    );
  });

  test('stored video profiles are normalised', () {
    expect(normalizeVideoProfile(kVideoProfileText), kVideoProfileText);
    expect(normalizeVideoProfile(kVideoProfileMovie), kVideoProfileMovie);
    expect(normalizeVideoProfile('cinema'), kVideoProfileStandard);
    expect(normalizeVideoProfile(null), kVideoProfileStandard);
  });
}
