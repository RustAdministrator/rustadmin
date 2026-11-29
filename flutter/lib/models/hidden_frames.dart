import 'dart:ui' as ui;

import 'package:flutter/scheduler.dart';

/// Images that the view has been told to stop drawing.
///
/// An image is disposed after the next frame, because a painter may still hold it until
/// the view is built again. That frame never comes while the application is hidden or
/// paused: Flutter schedules no frames then, and callbacks waiting for one wait until the
/// application is back. A decoder that keeps producing images in that time would keep every
/// one of them, with its texture (about 20 MiB for a 2560x1440 frame); on a phone that
/// exhausts the memory of the whole device within seconds.
///
/// So without frames an image is disposed at once (nothing is painted then, and the first
/// frame afterwards builds the view before it paints), and with frames no more than
/// [limit] images wait: when the view falls behind the decoder, the oldest are disposed
/// first.
class RetiredImages {
  RetiredImages({this.limit = 2}) : assert(limit >= 1);

  /// How many images may wait for the next frame.
  final int limit;

  final List<ui.Image> _waiting = <ui.Image>[];
  bool _scheduled = false;

  /// How many images are waiting for the next frame.
  int get waiting => _waiting.length;

  void retire(ui.Image? image) {
    if (image == null) return;
    final scheduler = SchedulerBinding.instance;
    if (!scheduler.framesEnabled) {
      disposeWaiting();
      image.dispose();
      return;
    }
    _waiting.add(image);
    while (_waiting.length > limit) {
      _waiting.removeAt(0).dispose();
    }
    if (!_scheduled) {
      _scheduled = true;
      scheduler.addPostFrameCallback((_) {
        _scheduled = false;
        disposeWaiting();
      });
    }
    scheduler.ensureVisualUpdate();
  }

  void retireAll(Iterable<ui.Image> images) {
    for (final image in images.toList(growable: false)) {
      retire(image);
    }
  }

  /// Disposes what is waiting, now.
  void disposeWaiting() {
    if (_waiting.isEmpty) return;
    final images = List<ui.Image>.of(_waiting);
    _waiting.clear();
    for (final image in images) {
      image.dispose();
    }
  }
}

/// Frames that arrive while the application cannot draw are skipped, not decoded into
/// images. The picture is then behind, so once frames are drawn again [onVisibleAgain] is
/// called with the displays that were skipped, to ask for a fresh frame of each.
class HiddenFrameSkips {
  HiddenFrameSkips(this.onVisibleAgain);

  final void Function(Set<int> displays) onVisibleAgain;

  final Set<int> _skipped = <int>{};
  bool _scheduled = false;
  int _count = 0;

  /// Frames skipped since the application was last visible.
  int get count => _count;

  /// Whether the frame of [display] is to be skipped: the application draws no frames.
  bool shouldSkip(int display) {
    final scheduler = SchedulerBinding.instance;
    if (scheduler.framesEnabled) return false;
    _skipped.add(display);
    _count++;
    if (!_scheduled) {
      _scheduled = true;
      // Runs after the first frame that is drawn again.
      scheduler.addPostFrameCallback((_) {
        _scheduled = false;
        final displays = Set<int>.of(_skipped);
        _skipped.clear();
        _count = 0;
        if (displays.isNotEmpty) onVisibleAgain(displays);
      });
    }
    return true;
  }

  /// Forgets the skipped frames: the session they belong to is gone.
  void clear() {
    _skipped.clear();
    _count = 0;
  }
}
