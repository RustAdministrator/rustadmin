import 'package:flutter/material.dart';

import 'mobile_modal.dart';
import 'remote_session_controls.dart';

enum MobileSettingsLayout { modern, classic }

MobileSettingsLayout normalizeMobileSettingsLayout(
  String value, {
  required MobileSettingsLayout fallback,
}) {
  return switch (value) {
    'modern' => MobileSettingsLayout.modern,
    'classic' => MobileSettingsLayout.classic,
    _ => fallback,
  };
}

String mobileSettingsLayoutOption(MobileSettingsLayout layout) => layout.name;

class MobileSettingsNavigationChevron extends StatelessWidget {
  const MobileSettingsNavigationChevron({super.key});

  @override
  Widget build(BuildContext context) =>
      const Icon(Icons.chevron_right, size: 22);
}

/// A bottom sheet with one choice per row, for the caller's modal overlay. The
/// current choice only closes it.
class MobileSettingsChoiceSheet<T> extends StatelessWidget {
  const MobileSettingsChoiceSheet({
    super.key,
    required this.title,
    required this.choices,
    required this.value,
    required this.onChanged,
    required this.onClose,
  });

  final String title;
  final List<(T, String)> choices;
  final T value;
  final ValueChanged<T>? onChanged;
  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    final onChanged = this.onChanged;
    return MobileMenuSheet(
      title: Text(title),
      onClose: onClose,
      child: Builder(
        builder: (context) => MobileMenuGroup(
          children: [
            for (final (choice, label) in choices)
              MobileMenuRow(
                title: Text(label),
                enabled: onChanged != null,
                selected: choice == value,
                trailing: mobileRemoteChoiceAffordance(
                  context,
                  selected: choice == value,
                ),
                onTap: onChanged == null
                    ? null
                    : choice == value
                    ? onClose
                    : () => onChanged(choice),
              ),
          ],
        ),
      ),
    );
  }
}

class MobileSettingsLayoutSelector extends StatelessWidget {
  const MobileSettingsLayoutSelector({
    super.key,
    required this.layout,
    required this.title,
    required this.modernLabel,
    required this.classicLabel,
    required this.onChanged,
  });

  final MobileSettingsLayout layout;
  final String title;
  final String modernLabel;
  final String classicLabel;
  final ValueChanged<MobileSettingsLayout>? onChanged;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(title, style: Theme.of(context).textTheme.labelLarge),
        const SizedBox(height: 8),
        SizedBox(
          width: double.infinity,
          child: SegmentedButton<MobileSettingsLayout>(
            key: const Key('mobile-settings-layout-selector'),
            showSelectedIcon: false,
            segments: [
              ButtonSegment(
                value: MobileSettingsLayout.modern,
                label: Text(modernLabel),
                icon: const Icon(Icons.view_agenda_outlined),
              ),
              ButtonSegment(
                value: MobileSettingsLayout.classic,
                label: Text(classicLabel),
                icon: const Icon(Icons.view_list_outlined),
              ),
            ],
            selected: {layout},
            onSelectionChanged: onChanged == null
                ? null
                : (selection) {
                    if (selection.isNotEmpty) {
                      onChanged!(selection.first);
                    }
                  },
            style: const ButtonStyle(
              visualDensity: VisualDensity.compact,
              tapTargetSize: MaterialTapTargetSize.shrinkWrap,
            ),
          ),
        ),
      ],
    );
  }
}

class MobileSettingsNavigationItem {
  const MobileSettingsNavigationItem({
    required this.id,
    required this.title,
    required this.icon,
    required this.onPressed,
    this.subtitle,
  });

  final String id;
  final String title;
  final String? subtitle;
  final IconData icon;
  final VoidCallback onPressed;
}

class MobileSettingsHome extends StatelessWidget {
  const MobileSettingsHome({
    super.key,
    required this.selector,
    required this.items,
  });

  final Widget selector;
  final List<MobileSettingsNavigationItem> items;

  @override
  Widget build(BuildContext context) {
    return MobileMenuSurface(
      child: ListView(
        key: const Key('mobile-settings-modern-root'),
        padding: const EdgeInsets.only(top: 12, bottom: 24),
        physics: const ClampingScrollPhysics(),
        children: [
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: mobileMenuInset),
            child: selector,
          ),
          const SizedBox(height: 12),
          MobileMenuGroup(
            children: [
              for (final item in items)
                MobileMenuRow(
                  key: Key('mobile-settings-open-${item.id}'),
                  leading: Icon(item.icon),
                  title: Text(item.title),
                  subtitle: item.subtitle == null ? null : Text(item.subtitle!),
                  trailing: const MobileSettingsNavigationChevron(),
                  onTap: item.onPressed,
                ),
            ],
          ),
        ],
      ),
    );
  }
}

class MobileSettingsCategoryGroup {
  const MobileSettingsCategoryGroup({
    required this.title,
    required this.children,
  });

  final String title;
  final List<Widget> children;
}

class MobileSettingsCategoryView extends StatelessWidget {
  const MobileSettingsCategoryView({
    super.key,
    required this.id,
    required this.title,
    required this.onBack,
    required this.groups,
  });

  final String id;
  final String title;
  final VoidCallback onBack;
  final List<MobileSettingsCategoryGroup> groups;

  @override
  Widget build(BuildContext context) => MobileMenuSurface(
    child: Builder(
      builder: (context) {
        final theme = Theme.of(context);
        return ListView(
          key: Key('mobile-settings-category-$id'),
          padding: const EdgeInsets.only(top: 4, bottom: 24),
          physics: const ClampingScrollPhysics(),
          children: [
            Row(
              children: [
                MobileMenuBackButton(
                  key: const Key('mobile-settings-category-back'),
                  label: MaterialLocalizations.of(context).backButtonTooltip,
                  onPressed: onBack,
                ),
                const SizedBox(width: 8),
                Expanded(
                  child: Semantics(
                    header: true,
                    child: Text(title, style: theme.textTheme.titleLarge),
                  ),
                ),
              ],
            ),
            for (var index = 0; index < groups.length; index++) ...[
              if (index > 0) const SizedBox(height: 12),
              // The first group usually has the name of the category.
              if (groups[index].title.isNotEmpty &&
                  (index > 0 || groups[index].title != title))
                Padding(
                  padding: const EdgeInsets.fromLTRB(
                    mobileMenuInset,
                    8,
                    mobileMenuInset,
                    4,
                  ),
                  child: Semantics(
                    header: true,
                    child: Text(
                      groups[index].title,
                      style: theme.textTheme.titleSmall,
                    ),
                  ),
                ),
              MobileMenuGroup(children: groups[index].children),
            ],
          ],
        );
      },
    ),
  );
}
