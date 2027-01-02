import 'package:flutter/cupertino.dart'
    show CupertinoButton, CupertinoColors, CupertinoSwitch, CupertinoTheme;
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

bool get useMobileModalDesign =>
    !kIsWeb &&
    (defaultTargetPlatform == TargetPlatform.android ||
        defaultTargetPlatform == TargetPlatform.iOS);

const double mobileMenuInset = 20;

bool mobileMenuUsesCupertino(BuildContext context) =>
    Theme.of(context).platform == TargetPlatform.iOS;

/// Retains the system scaler for mobile surfaces that support it.
class MobileSystemTextScaler extends InheritedWidget {
  const MobileSystemTextScaler({
    super.key,
    required this.scaler,
    required super.child,
  });

  final TextScaler scaler;

  static TextScaler of(BuildContext context) =>
      context
          .dependOnInheritedWidgetOfExactType<MobileSystemTextScaler>()
          ?.scaler ??
      MediaQuery.textScalerOf(context);

  @override
  bool updateShouldNotify(MobileSystemTextScaler oldWidget) =>
      scaler != oldWidget.scaler;
}

class MobileModalScope extends StatelessWidget {
  const MobileModalScope({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    final inherited = Theme.of(context);
    final ios = mobileMenuUsesCupertino(context);
    final dark = inherited.brightness == Brightness.dark;
    final surface = ios
        ? CupertinoColors.secondarySystemGroupedBackground.resolveFrom(context)
        : (dark ? const Color(0xFF202124) : const Color(0xFFFAFAFA));
    final separator = dark ? const Color(0xFF3D3E42) : const Color(0xFFE0E1E3);
    final colors =
        ColorScheme.fromSeed(
          seedColor: inherited.colorScheme.secondary,
          brightness: inherited.brightness,
        ).copyWith(
          primary: ios ? CupertinoColors.systemBlue.resolveFrom(context) : null,
          error: ios ? CupertinoColors.systemRed.resolveFrom(context) : null,
          surface: surface,
          surfaceTint: Colors.transparent,
          surfaceContainerLowest: surface,
          surfaceContainerLow: surface,
          surfaceContainer: surface,
          surfaceContainerHigh: surface,
          surfaceContainerHighest: surface,
          outlineVariant: separator,
        );
    final theme = ThemeData.from(colorScheme: colors, useMaterial3: true)
        .copyWith(
          extensions: inherited.extensions.values,
          platform: inherited.platform,
          materialTapTargetSize: MaterialTapTargetSize.padded,
          listTileTheme: const ListTileThemeData(
            minTileHeight: 48,
            minVerticalPadding: 8,
            minLeadingWidth: 24,
            horizontalTitleGap: 12,
            contentPadding: EdgeInsets.symmetric(horizontal: mobileMenuInset),
          ),
          dividerTheme: DividerThemeData(color: separator),
          // The default track has the colour of the surface here.
          sliderTheme: SliderThemeData(
            inactiveTrackColor: colors.secondaryContainer,
          ),
        );
    return MediaQuery(
      data: MediaQuery.of(
        context,
      ).copyWith(textScaler: MobileSystemTextScaler.of(context)),
      child: Theme(data: theme, child: child),
    );
  }
}

/// The sheets' surface for a whole page.
class MobileMenuSurface extends StatelessWidget {
  const MobileMenuSurface({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) => MobileModalScope(
    child: Builder(
      builder: (context) => SizedBox.expand(
        child: Material(
          color: Theme.of(context).colorScheme.surface,
          child: child,
        ),
      ),
    ),
  );
}

/// A bounded sheet within the caller's modal overlay. The caller owns results
/// and all barrier, back, and session dismissal rules.
class MobileMenuSheet extends StatelessWidget {
  const MobileMenuSheet({
    super.key,
    required this.title,
    required this.child,
    required this.onClose,
    this.scrollable = true,
  });

  final Widget title;
  final Widget child;
  final VoidCallback onClose;
  final bool scrollable;

  @override
  Widget build(BuildContext context) => MobileModalScope(
    child: Builder(
      builder: (context) {
        final theme = Theme.of(context);
        final colors = theme.colorScheme;
        final media = MediaQuery.of(context);
        final wide = media.size.width >= 600;
        return Padding(
          padding: EdgeInsets.only(bottom: media.viewInsets.bottom),
          child: SafeArea(
            minimum: EdgeInsets.fromLTRB(wide ? 16 : 0, 8, wide ? 16 : 0, 0),
            bottom: false,
            child: Align(
              alignment: Alignment.bottomCenter,
              child: TweenAnimationBuilder<double>(
                duration: media.disableAnimations
                    ? Duration.zero
                    : const Duration(milliseconds: 180),
                tween: Tween(begin: 0, end: 1),
                curve: Curves.easeOutCubic,
                builder: (context, value, child) => Transform.translate(
                  offset: Offset(0, (1 - value) * 24),
                  child: Opacity(opacity: value, child: child),
                ),
                child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 560),
                  child: Semantics(
                    scopesRoute: true,
                    explicitChildNodes: true,
                    child: Material(
                      key: const Key('mobile-menu-sheet'),
                      color: colors.surface,
                      clipBehavior: Clip.antiAlias,
                      borderRadius: BorderRadius.vertical(
                        top: Radius.circular(
                          mobileMenuUsesCupertino(context) ? 22 : 20,
                        ),
                      ),
                      child: FocusScope(
                        autofocus: true,
                        onKeyEvent: (_, event) {
                          if (event.logicalKey != LogicalKeyboardKey.escape) {
                            return KeyEventResult.ignored;
                          }
                          if (event is KeyDownEvent) onClose();
                          return KeyEventResult.handled;
                        },
                        child: SafeArea(
                          top: false,
                          left: false,
                          right: false,
                          minimum: const EdgeInsets.only(bottom: 8),
                          child: Column(
                            mainAxisSize: MainAxisSize.min,
                            crossAxisAlignment: CrossAxisAlignment.stretch,
                            children: [
                              GestureDetector(
                                behavior: HitTestBehavior.opaque,
                                onVerticalDragEnd: (details) {
                                  if ((details.primaryVelocity ?? 0) > 350) {
                                    onClose();
                                  }
                                },
                                child: Padding(
                                  padding: const EdgeInsetsDirectional.fromSTEB(
                                    mobileMenuInset,
                                    4,
                                    8,
                                    4,
                                  ),
                                  child: Row(
                                    children: [
                                      Expanded(
                                        child: Semantics(
                                          namesRoute: true,
                                          header: true,
                                          child: DefaultTextStyle.merge(
                                            style:
                                                mobileMenuUsesCupertino(context)
                                                ? CupertinoTheme.of(
                                                    context,
                                                  ).textTheme.navTitleTextStyle
                                                : theme.textTheme.titleLarge,
                                            maxLines: 2,
                                            overflow: TextOverflow.ellipsis,
                                            child: title,
                                          ),
                                        ),
                                      ),
                                      _MobileMenuIconAction(
                                        key: const Key(
                                          'mobile-menu-sheet-close',
                                        ),
                                        label: MaterialLocalizations.of(
                                          context,
                                        ).closeButtonLabel,
                                        onPressed: onClose,
                                        iosIcon: Icons.close,
                                        androidIcon: Icons.close,
                                      ),
                                    ],
                                  ),
                                ),
                              ),
                              const Divider(height: 1, thickness: 0),
                              Flexible(
                                child: scrollable
                                    ? SingleChildScrollView(
                                        primary: false,
                                        child: child,
                                      )
                                    : child,
                              ),
                            ],
                          ),
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
        );
      },
    ),
  );
}

/// Groups rows with inset separators on the sheet's continuous surface.
class MobileMenuGroup extends StatelessWidget {
  const MobileMenuGroup({super.key, required this.children});

  final List<Widget> children;

  @override
  Widget build(BuildContext context) {
    if (children.isEmpty) return const SizedBox.shrink();
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        for (var index = 0; index < children.length; index++) ...[
          if (index > 0)
            const Divider(
              height: 1,
              thickness: 0,
              indent: mobileMenuInset,
              endIndent: mobileMenuInset,
            ),
          children[index],
        ],
      ],
    );
  }
}

class MobileMenuBackButton extends StatelessWidget {
  const MobileMenuBackButton({
    super.key,
    required this.label,
    required this.onPressed,
  });

  final String label;
  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) => _MobileMenuIconAction(
    label: label,
    onPressed: onPressed,
    iosIcon: Icons.arrow_back_ios_new,
    androidIcon: Icons.arrow_back,
  );
}

class _MobileMenuIconAction extends StatelessWidget {
  const _MobileMenuIconAction({
    super.key,
    required this.label,
    required this.onPressed,
    required this.iosIcon,
    required this.androidIcon,
  });

  final String label;
  final VoidCallback onPressed;
  final IconData iosIcon;
  final IconData androidIcon;

  @override
  Widget build(BuildContext context) {
    final color = Theme.of(context).colorScheme.onSurfaceVariant;
    if (mobileMenuUsesCupertino(context)) {
      return Tooltip(
        message: label,
        child: CupertinoButton(
          padding: EdgeInsets.zero,
          minimumSize: const Size.square(44),
          foregroundColor: color,
          onPressed: onPressed,
          child: Icon(iosIcon, size: 20, color: color),
        ),
      );
    }
    return IconButton(
      tooltip: label,
      onPressed: onPressed,
      icon: Icon(androidIcon, size: 22, color: color),
    );
  }
}

class MobileMenuRow extends StatelessWidget {
  const MobileMenuRow({
    super.key,
    required this.title,
    this.subtitle,
    this.leading,
    this.trailing,
    this.onTap,
    this.enabled = true,
    this.selected = false,
    this.destructive = false,
  });

  final Widget title;
  final Widget? subtitle;
  final Widget? leading;
  final Widget? trailing;
  final VoidCallback? onTap;
  final bool enabled;
  final bool selected;
  final bool destructive;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final onPressed = enabled ? onTap : null;
    if (!mobileMenuUsesCupertino(context)) {
      return ListTile(
        title: title,
        subtitle: subtitle,
        leading: leading,
        trailing: trailing,
        onTap: onPressed,
        enabled: enabled,
        selected: selected,
        textColor: destructive ? colors.error : null,
        iconColor: destructive ? colors.error : null,
      );
    }

    final foreground = !enabled
        ? CupertinoColors.tertiaryLabel.resolveFrom(context)
        : destructive
        ? colors.error
        : CupertinoColors.label.resolveFrom(context);
    final style = CupertinoTheme.of(context).textTheme.textStyle;
    final row = ConstrainedBox(
      constraints: const BoxConstraints(minHeight: 44),
      child: Padding(
        padding: const EdgeInsets.symmetric(
          horizontal: mobileMenuInset,
          vertical: 10,
        ),
        child: Row(
          children: [
            if (leading != null) ...[
              ConstrainedBox(
                constraints: const BoxConstraints(minWidth: 24),
                child: IconTheme.merge(
                  data: IconThemeData(size: 22, color: foreground),
                  child: leading!,
                ),
              ),
              const SizedBox(width: 12),
            ],
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                mainAxisSize: MainAxisSize.min,
                children: [
                  DefaultTextStyle.merge(
                    style: style.copyWith(color: foreground),
                    child: title,
                  ),
                  if (subtitle != null)
                    DefaultTextStyle.merge(
                      style: style.copyWith(
                        fontSize: 13,
                        color: CupertinoColors.secondaryLabel.resolveFrom(
                          context,
                        ),
                      ),
                      child: subtitle!,
                    ),
                ],
              ),
            ),
            if (trailing != null) ...[const SizedBox(width: 12), trailing!],
          ],
        ),
      ),
    );
    return Semantics(
      selected: selected ? true : null,
      enabled: enabled,
      child: onTap == null
          ? row
          : CupertinoButton(
              padding: EdgeInsets.zero,
              minimumSize: const Size.square(44),
              onPressed: onPressed,
              child: row,
            ),
    );
  }
}

/// A row that toggles a platform switch wherever it is tapped. Screen readers
/// get the label and the switch as one control.
class MobileMenuSwitchRow extends StatelessWidget {
  const MobileMenuSwitchRow({
    super.key,
    required this.title,
    required this.value,
    required this.onChanged,
    this.subtitle,
    this.leading,
  });

  final Widget title;
  final Widget? subtitle;
  final Widget? leading;
  final bool value;
  final ValueChanged<bool>? onChanged;

  @override
  Widget build(BuildContext context) {
    final onChanged = this.onChanged;
    return MergeSemantics(
      child: MobileMenuRow(
        title: title,
        subtitle: subtitle,
        leading: leading,
        trailing: ExcludeFocus(
          child: mobileMenuUsesCupertino(context)
              ? CupertinoSwitch(value: value, onChanged: onChanged)
              : Switch(value: value, onChanged: onChanged),
        ),
        enabled: onChanged != null,
        onTap: onChanged == null ? null : () => onChanged(!value),
      ),
    );
  }
}
