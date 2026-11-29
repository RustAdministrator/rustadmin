import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/raised_segmented_control.dart';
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
        .widget<RaisedSegmentedControl<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onChanged?.call(kVideoProfileMovie);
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
          'video-profile-standard' => 'Стандартный',
          'video-profile-movie' => 'Режим кино',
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

  testWidgets('the profile labels share one font size and fit their segments', (
    tester,
  ) async {
    const labels = ['Стандартный', 'Режим кино', 'Текст'];
    await tester.pumpWidget(
      controls(
        showQuality: false,
        showFps: false,
        showVideoProfile: true,
        showTextProfile: true,
        setVideoProfile: (_) {},
        width: 360,
        textScale: 1.3,
        translateText: (value) => switch (value) {
          'video-profile-standard' => 'Стандартный',
          'video-profile-movie' => 'Режим кино',
          'Text mode' => 'Текст',
          _ => value,
        },
      ),
    );

    // A long label next to a short one used to shrink alone.
    final sizes = {
      for (final label in labels)
        tester.widget<Text>(find.text(label)).style?.fontSize,
    };
    expect(sizes.length, 1, reason: '$sizes');
    expect(sizes.single, isNotNull);
    expect(sizes.single!, lessThanOrEqualTo(15));

    final control = tester.getSize(
      find.byKey(const Key('custom-image-video-profile-segmented')),
    );
    final segment = control.width / labels.length;
    for (final label in labels) {
      expect(tester.getSize(find.text(label)).width, lessThanOrEqualTo(segment));
    }
    expect(tester.takeException(), isNull);
  });

  testWidgets('slider values end at one edge and their names start at one', (
    tester,
  ) async {
    await tester.pumpWidget(controls(quality: 100, fps: 60));

    final quality = tester.getRect(
      find.byKey(const Key('custom-image-quality-value')),
    );
    final bitrate = tester.getRect(find.text('Bitrate'));
    final fps = tester.getRect(find.byKey(const Key('custom-image-fps-value')));
    // The value does not run into its name.
    expect(bitrate.left - quality.right, greaterThanOrEqualTo(10));
    expect(tester.getRect(find.text('FPS')).left - fps.right,
        greaterThanOrEqualTo(10));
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
        .widget<RaisedSegmentedControl<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onChanged?.call(kVideoProfileText);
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
          .widget<RaisedSegmentedControl<int>>(
            find.byKey(const Key('custom-image-text-bitrate-segmented')),
          )
          .selected,
      kTextDefaultBitrateKbps,
    );

    grayscale.onChanged?.call(true);
    await tester.pump();
    tester
        .widget<RaisedSegmentedControl<int>>(
          find.byKey(const Key('custom-image-text-bitrate-segmented')),
        )
        .onChanged?.call(500);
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
        .widget<RaisedSegmentedControl<String>>(
          find.byKey(const Key('custom-image-video-profile-segmented')),
        )
        .onChanged?.call(kVideoProfileStandard);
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
          .widget<RaisedSegmentedControl<String>>(
            find.byKey(const Key('custom-image-video-profile-segmented')),
          )
          .selected,
      kVideoProfileStandard,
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

  group('on a phone', () {
    setUp(() => isMobile = true);
    tearDown(() => isMobile = false);

    String ru(String value) => switch (value) {
          'video-profile-standard' => 'Обычный',
          'video-profile-movie' => 'Кино',
          'Text mode' => 'Текст',
          'Bitrate' => 'Битрейт',
          'FPS' => 'Частота кадров',
          'Adaptive FPS cap' => 'Адаптивный',
          'Fixed FPS' => 'Постоянный',
          _ => value,
        };

    // The panel of a phone with a large system font: about 238 wide at a text scale
    // of 1.3. The value used to be cut there and the names broke inside a word.
    testWidgets('a narrow panel has a name and a value above each slider', (
      tester,
    ) async {
      // In the test font every character is as wide as the font is high, so a shorter
      // value stands in for "100%", which fits beside the name in a real font.
      await tester.pumpWidget(
        controls(
          quality: 60,
          fps: 60,
          showVideoProfile: true,
          showTextProfile: true,
          setQuality: (_) {},
          setFps: (_) {},
          setFpsMode: (_) {},
          setVideoProfile: (_) {},
          width: 238,
          textScale: 1.3,
          translateText: ru,
        ),
      );
      expect(tester.takeException(), isNull);

      final name = tester.getRect(find.text('Битрейт'));
      final value = tester.getRect(
        find.byKey(const Key('custom-image-quality-value')),
      );
      final slider = tester.getRect(
        find.byKey(const Key('custom-image-quality-slider')),
      );
      expect(name.right, lessThan(value.left));
      expect(value.right, closeTo(238, 0.5));
      expect(slider.top, greaterThanOrEqualTo(name.bottom - 0.5));
      // On one line. (The frame rate's name has two words, which the wide test font puts
      // on two lines; it is not broken inside a word.)
      expect(name.height, lessThan(2 * 16 * 1.3));
      expect(
        tester.getRect(find.text('Частота кадров')).height,
        lessThan(3 * 16 * 1.3),
      );
    });

    testWidgets('every switch of the panel has labels of one size', (
      tester,
    ) async {
      await tester.pumpWidget(
        controls(
          showVideoProfile: true,
          showTextProfile: true,
          setFpsMode: (_) {},
          setVideoProfile: (_) {},
          width: 238,
          textScale: 1.3,
          translateText: ru,
        ),
      );

      final sizes = {
        for (final label in [
          'Обычный',
          'Кино',
          'Текст',
          'Адаптивный',
          'Постоянный',
        ])
          tester.widget<Text>(find.text(label)).style?.fontSize,
      };
      expect(sizes.length, 1, reason: '$sizes');
      // Not shrunk into something unreadable.
      expect(sizes.single!, greaterThanOrEqualTo(8));
      expect(tester.takeException(), isNull);
    });
  });

  test('stored video profiles are normalised', () {
    expect(normalizeVideoProfile(kVideoProfileText), kVideoProfileText);
    expect(normalizeVideoProfile(kVideoProfileMovie), kVideoProfileMovie);
    expect(normalizeVideoProfile('cinema'), kVideoProfileStandard);
    expect(normalizeVideoProfile(null), kVideoProfileStandard);
  });
}
