import 'dart:math' as math;

import 'package:flutter/material.dart';

class RaisedSegment<T> {
  const RaisedSegment({required this.value, required this.label});

  final T value;
  final String label;
}

/// A choice of one of a few values, drawn with depth: a recessed track and a raised thumb
/// that slides under the chosen label.
///
/// Every label has the same font size: the largest, up to [fontSize], at which the longest
/// of them fits its segment on one line. Labels that each shrink on their own end up in
/// different sizes side by side.
class RaisedSegmentedControl<T> extends StatelessWidget {
  const RaisedSegmentedControl({
    super.key,
    required this.segments,
    required this.selected,
    required this.onChanged,
    this.height = 44,
    this.fontSize = 15,
    this.fitLabels = true,
  }) : assert(segments.length > 0);

  final List<RaisedSegment<T>> segments;
  final T selected;

  /// Called with the tapped value when it is not the selected one. `null` disables the
  /// control.
  final ValueChanged<T>? onChanged;
  final double height;

  /// The font size of the labels, before the text scale of the device.
  final double fontSize;

  /// Whether [fontSize] is lowered until the longest label fits. `false` when the caller
  /// has fitted it already, for several controls that are to look alike.
  final bool fitLabels;

  static const double _inset = 3;
  static const double _labelPadding = 6;
  static const FontWeight _selectedWeight = FontWeight.w600;

  /// The width a label has in a control [width] wide with [count] segments.
  static double labelWidth(double width, int count) =>
      (width - _inset * 2) / count - _labelPadding * 2;

  /// The font size at which the widest of [labels] is [available] wide, up to [fontSize]
  /// and not below [minimumScale] of it.
  static double fittedFontSize({
    required Iterable<String> labels,
    required double fontSize,
    required double available,
    required TextStyle style,
    TextScaler textScaler = TextScaler.noScaling,
    double minimumScale = 0.5,
  }) {
    var widest = 0.0;
    for (final label in labels) {
      final painter = TextPainter(
        // The weight of a selected label, the widest a label gets.
        text: TextSpan(
          text: label,
          style: style.copyWith(
            fontSize: fontSize,
            fontWeight: _selectedWeight,
          ),
        ),
        textDirection: TextDirection.ltr,
        textScaler: textScaler,
        maxLines: 1,
      )..layout();
      widest = math.max(widest, painter.width);
      painter.dispose();
    }
    if (widest <= available || widest <= 0 || available <= 0) return fontSize;
    return math.max(fontSize * minimumScale, fontSize * available / widest);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final dark = theme.brightness == Brightness.dark;
    final enabled = onChanged != null;
    final textScaler = MediaQuery.textScalerOf(context);
    final baseStyle = theme.textTheme.bodyMedium ?? const TextStyle();

    final track = Color.alphaBlend(
      scheme.onSurface.withValues(alpha: dark ? 0.18 : 0.10),
      scheme.surface,
    );
    final trackShade = Color.lerp(track, Colors.black, dark ? 0.30 : 0.10)!;
    final thumbTop = Color.lerp(scheme.primary, Colors.white, 0.22)!;
    final thumbBottom = Color.lerp(scheme.primary, Colors.black, 0.14)!;

    return LayoutBuilder(
      builder: (context, constraints) {
        final width = constraints.maxWidth;
        final segmentWidth = (width - _inset * 2) / segments.length;
        final found = segments.indexWhere((s) => s.value == selected);
        final index = found < 0 ? 0 : found;
        final labelSize = fitLabels
            ? fittedFontSize(
                labels: segments.map((s) => s.label),
                fontSize: fontSize,
                available: labelWidth(width, segments.length),
                style: baseStyle,
                textScaler: textScaler,
              )
            : fontSize;
        final thumbRadius = BorderRadius.circular((height - _inset * 2) / 2);

        return Opacity(
          opacity: enabled ? 1 : 0.5,
          child: SizedBox(
            height: height,
            child: DecoratedBox(
              // Recessed: darker along the top edge, as if lit from above.
              decoration: BoxDecoration(
                borderRadius: BorderRadius.circular(height / 2),
                gradient: LinearGradient(
                  begin: Alignment.topCenter,
                  end: Alignment.bottomCenter,
                  colors: [trackShade, track, track],
                  stops: const [0, 0.35, 1],
                ),
                border: Border.all(
                  color: scheme.onSurface.withValues(alpha: dark ? 0.24 : 0.14),
                ),
              ),
              child: Padding(
                padding: const EdgeInsets.all(_inset),
                child: Stack(
                  children: [
                    AnimatedPositionedDirectional(
                      key: const ValueKey('raised-segmented-thumb'),
                      duration: const Duration(milliseconds: 180),
                      curve: Curves.easeOutCubic,
                      start: index * segmentWidth,
                      top: 0,
                      bottom: 0,
                      width: segmentWidth,
                      // Raised: lighter on top, a shadow underneath.
                      child: DecoratedBox(
                        decoration: BoxDecoration(
                          borderRadius: thumbRadius,
                          gradient: LinearGradient(
                            begin: Alignment.topCenter,
                            end: Alignment.bottomCenter,
                            colors: [thumbTop, scheme.primary, thumbBottom],
                            stops: const [0, 0.5, 1],
                          ),
                          boxShadow: [
                            BoxShadow(
                              color: Colors.black.withValues(alpha: 0.30),
                              blurRadius: 5,
                              offset: const Offset(0, 2),
                            ),
                            BoxShadow(
                              color: Colors.black.withValues(alpha: 0.14),
                              blurRadius: 1,
                              offset: const Offset(0, 1),
                            ),
                          ],
                        ),
                      ),
                    ),
                    Row(
                      children: [
                        for (var i = 0; i < segments.length; i++)
                          Expanded(
                            child: Semantics(
                              button: true,
                              enabled: enabled,
                              selected: i == index,
                              child: GestureDetector(
                                key: ValueKey(
                                  'raised-segment-${segments[i].value}',
                                ),
                                behavior: HitTestBehavior.opaque,
                                onTap: !enabled || i == index
                                    ? null
                                    : () => onChanged!(segments[i].value),
                                child: Center(
                                  child: Padding(
                                    padding: const EdgeInsets.symmetric(
                                      horizontal: _labelPadding,
                                    ),
                                    child: Text(
                                      segments[i].label,
                                      maxLines: 1,
                                      softWrap: false,
                                      overflow: TextOverflow.ellipsis,
                                      style: baseStyle.copyWith(
                                        fontSize: labelSize,
                                        height: 1.1,
                                        fontWeight: i == index
                                            ? _selectedWeight
                                            : FontWeight.w500,
                                        color: i == index
                                            ? scheme.onPrimary
                                            : scheme.onSurface
                                                .withValues(alpha: 0.87),
                                      ),
                                    ),
                                  ),
                                ),
                              ),
                            ),
                          ),
                      ],
                    ),
                  ],
                ),
              ),
            ),
          ),
        );
      },
    );
  }
}
