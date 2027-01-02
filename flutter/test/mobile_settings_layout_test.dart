import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/setting_widgets.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_modal.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/mobile/widgets/mobile_settings_layout.dart';

void main() {
  test('settings layout normalization preserves platform fallback', () {
    expect(
      normalizeMobileSettingsLayout('', fallback: MobileSettingsLayout.modern),
      MobileSettingsLayout.modern,
    );
    expect(
      normalizeMobileSettingsLayout(
        'unexpected',
        fallback: MobileSettingsLayout.classic,
      ),
      MobileSettingsLayout.classic,
    );
    expect(
      normalizeMobileSettingsLayout(
        'modern',
        fallback: MobileSettingsLayout.classic,
      ),
      MobileSettingsLayout.modern,
    );
  });

  testWidgets('modern root stays scrollable in landscape', (tester) async {
    await tester.binding.setSurfaceSize(const Size(640, 320));
    addTearDown(() => tester.binding.setSurfaceSize(null));

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileSettingsHome(
            selector: MobileSettingsLayoutSelector(
              layout: MobileSettingsLayout.modern,
              title: 'Settings layout',
              modernLabel: 'Modern',
              classicLabel: 'Classic',
              onChanged: (_) {},
            ),
            items: [
              for (final id in [
                'account',
                'general',
                'security',
                'network',
                'display',
                'about',
              ])
                MobileSettingsNavigationItem(
                  id: id,
                  title: id,
                  icon: Icons.settings,
                  onPressed: () {},
                ),
            ],
          ),
        ),
      ),
    );

    expect(
      find.byKey(const Key('mobile-settings-layout-selector')),
      findsOneWidget,
    );
    expect(find.byType(MobileSettingsNavigationChevron), findsWidgets);
    expect(find.byType(MobileMenuRow), findsWidgets);
    for (final icon in tester.widgetList<Icon>(
      find.byIcon(Icons.chevron_right),
    )) {
      expect(icon.size, 22);
    }
    await tester.scrollUntilVisible(
      find.byKey(const Key('mobile-settings-open-about')),
      120,
      scrollable: find.byType(Scrollable).first,
    );
    expect(find.byKey(const Key('mobile-settings-open-about')), findsOneWidget);
    for (final icon in tester.widgetList<Icon>(
      find.byIcon(Icons.chevron_right),
    )) {
      expect(icon.size, 22);
    }
  });

  testWidgets('layout selector changes immediately', (tester) async {
    MobileSettingsLayout? selected;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileSettingsLayoutSelector(
            layout: MobileSettingsLayout.modern,
            title: 'Settings layout',
            modernLabel: 'Modern',
            classicLabel: 'Classic',
            onChanged: (value) => selected = value,
          ),
        ),
      ),
    );

    await tester.tap(find.text('Classic'));
    expect(selected, MobileSettingsLayout.classic);
  });

  testWidgets('category view renders groups and back action', (tester) async {
    var backPressed = false;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MobileSettingsCategoryView(
            id: 'security',
            title: 'Security',
            onBack: () => backPressed = true,
            groups: const [
              MobileSettingsCategoryGroup(
                title: 'Trust',
                children: [MobileMenuRow(title: Text('Stored peer security'))],
              ),
            ],
          ),
        ),
      ),
    );

    expect(find.text('Stored peer security'), findsOneWidget);
    await tester.tap(find.byKey(const Key('mobile-settings-category-back')));
    expect(backPressed, isTrue);
  });

  const phones = TargetPlatformVariant({
    TargetPlatform.android,
    TargetPlatform.iOS,
  });

  Widget settings(Widget child, {double textScale = 1}) => MaterialApp(
    builder: (context, page) => MobileSystemTextScaler(
      scaler: TextScaler.linear(textScale),
      child: page!,
    ),
    home: Scaffold(body: child),
  );

  testWidgets(
    'category rows line up with their headings on the menu surface',
    (tester) async {
      await tester.pumpWidget(
        settings(
          MobileSettingsCategoryView(
            id: 'security',
            title: 'Security',
            onBack: () {},
            groups: [
              const MobileSettingsCategoryGroup(
                title: 'Security',
                children: [MobileMenuRow(title: Text('Stored peer security'))],
              ),
              MobileSettingsCategoryGroup(
                title: 'Share screen',
                children: [
                  MobileMenuSwitchRow(
                    title: const Text('Use IP Whitelisting'),
                    value: true,
                    onChanged: (_) {},
                  ),
                ],
              ),
            ],
          ),
        ),
      );

      // The first group does not repeat the name of the category.
      expect(find.text('Security'), findsOneWidget);
      for (final label in [
        'Stored peer security',
        'Share screen',
        'Use IP Whitelisting',
      ]) {
        expect(tester.getTopLeft(find.text(label)).dx, mobileMenuInset);
      }
      final page = tester.element(find.text('Share screen'));
      final surface = tester.widget<Material>(
        find
            .ancestor(
              of: find.byKey(const Key('mobile-settings-category-security')),
              matching: find.byType(Material),
            )
            .first,
      );
      expect(surface.color, Theme.of(page).colorScheme.surface);
    },
    variant: phones,
  );

  testWidgets(
    'settings stay usable on a narrow screen with large text',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(320, 568));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      const last = Key('last-setting');
      var value = false;
      await tester.pumpWidget(
        settings(
          textScale: 2,
          StatefulBuilder(
            builder: (context, setState) => MobileSettingsCategoryView(
              id: 'general',
              title: 'General',
              onBack: () {},
              groups: [
                MobileSettingsCategoryGroup(
                  title: 'Recording',
                  children: [
                    for (var i = 0; i < 6; i++)
                      MobileMenuRow(
                        title: const Text('Automatically record sessions'),
                        subtitle: const Text('/storage/emulated/0/Movies'),
                        trailing: const MobileSettingsNavigationChevron(),
                        onTap: () {},
                      ),
                    MobileMenuSwitchRow(
                      key: last,
                      title: const Text(
                        'Keep the screen awake during outgoing sessions',
                      ),
                      value: value,
                      onChanged: (next) => setState(() => value = next),
                    ),
                  ],
                ),
              ],
            ),
          ),
        ),
      );

      final row = tester.element(find.text('Recording'));
      expect(MediaQuery.textScalerOf(row).scale(16), 32);
      await tester.scrollUntilVisible(find.byKey(last), 200);
      await tester.pumpAndSettle();
      await tester.tap(
        find.text('Keep the screen awake during outgoing sessions'),
      );
      await tester.pumpAndSettle();
      expect(value, isTrue);
      expect(tester.takeException(), isNull);
    },
    variant: phones,
  );

  testWidgets('the trackpad speed fits large text', (tester) async {
    await tester.binding.setSurfaceSize(const Size(320, 568));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    await tester.pumpWidget(
      settings(
        textScale: 2,
        MobileMenuSurface(
          child: TrackpadSpeedWidget(value: SimpleWrapper(1000)),
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    // Four digits of 13 sp, 0.57 em wide in Roboto.
    final field = tester.getSize(find.byType(EditableText));
    expect(field.width, greaterThan(4 * 0.57 * 13 * 2));
    expect(tester.getSize(find.byType(Slider)).width, greaterThan(100));
  }, variant: phones);

  testWidgets('a choice sheet marks the value and reports a tap', (
    tester,
  ) async {
    String? chosen;
    var closed = false;
    Widget sheet({required bool enabled}) => settings(
      MobileSettingsChoiceSheet<String>(
        title: 'Keep screen on',
        choices: const [('never', 'Never'), ('service-on', 'During service')],
        value: 'never',
        onChanged: enabled ? (value) => chosen = value : null,
        onClose: () => closed = true,
      ),
    );
    await tester.pumpWidget(sheet(enabled: true));
    await tester.pumpAndSettle();

    bool selected(String label) => tester
        .widget<MobileMenuRow>(
          find.ancestor(
            of: find.text(label),
            matching: find.byType(MobileMenuRow),
          ),
        )
        .selected;
    expect(selected('Never'), isTrue);
    expect(selected('During service'), isFalse);
    await tester.tap(find.text('Never'));
    expect(chosen, isNull);
    expect(closed, isTrue);
    closed = false;
    await tester.tap(find.text('During service'));
    expect(chosen, 'service-on');
    expect(closed, isFalse);
    await tester.tap(find.byKey(const Key('mobile-menu-sheet-close')));
    expect(closed, isTrue);

    chosen = null;
    await tester.pumpWidget(sheet(enabled: false));
    await tester.pumpAndSettle();
    await tester.tap(find.text('During service'));
    expect(chosen, isNull);
  }, variant: phones);
}
