import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

bool get useMobileModalDesign =>
    !kIsWeb &&
    (defaultTargetPlatform == TargetPlatform.android ||
        defaultTargetPlatform == TargetPlatform.iOS);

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
    final colors = ColorScheme.fromSeed(
      seedColor: inherited.colorScheme.secondary,
      brightness: inherited.brightness,
    );
    final theme = ThemeData.from(colorScheme: colors, useMaterial3: true)
        .copyWith(
          extensions: inherited.extensions.values,
          platform: inherited.platform,
          materialTapTargetSize: MaterialTapTargetSize.padded,
          listTileTheme: const ListTileThemeData(
            minTileHeight: 48,
            contentPadding: EdgeInsets.symmetric(horizontal: 16),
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
                      elevation: 8,
                      clipBehavior: Clip.antiAlias,
                      borderRadius: const BorderRadius.vertical(
                        top: Radius.circular(28),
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
                          minimum: const EdgeInsets.only(bottom: 12),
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
                                    20,
                                    8,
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
                                            style: theme.textTheme.titleLarge,
                                            maxLines: 2,
                                            overflow: TextOverflow.ellipsis,
                                            child: title,
                                          ),
                                        ),
                                      ),
                                      IconButton(
                                        key: const Key(
                                          'mobile-menu-sheet-close',
                                        ),
                                        tooltip: MaterialLocalizations.of(
                                          context,
                                        ).closeButtonLabel,
                                        onPressed: onClose,
                                        icon: const Icon(Icons.close),
                                      ),
                                    ],
                                  ),
                                ),
                              ),
                              Flexible(
                                child: Padding(
                                  padding: const EdgeInsets.fromLTRB(
                                    12,
                                    0,
                                    12,
                                    0,
                                  ),
                                  child: scrollable
                                      ? SingleChildScrollView(
                                          primary: false,
                                          child: child,
                                        )
                                      : child,
                                ),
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

/// Connected rows share an ink surface so focus and pressed states remain
/// visible at the rounded edges of the group.
class MobileMenuGroup extends StatelessWidget {
  const MobileMenuGroup({super.key, required this.children});

  final List<Widget> children;

  @override
  Widget build(BuildContext context) {
    if (children.isEmpty) return const SizedBox.shrink();
    final colors = Theme.of(context).colorScheme;
    return Material(
      color: colors.surfaceContainerHigh,
      borderRadius: BorderRadius.circular(18),
      clipBehavior: Clip.antiAlias,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          for (var index = 0; index < children.length; index++) ...[
            if (index > 0)
              Divider(
                height: 1,
                indent: 16,
                endIndent: 16,
                color: colors.outlineVariant,
              ),
            children[index],
          ],
        ],
      ),
    );
  }
}
