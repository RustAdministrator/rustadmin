import 'dart:async';

import 'package:flutter/material.dart';

import '../../common.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import '../../models/session_event.dart';

class SharedViewersIcon extends StatelessWidget {
  const SharedViewersIcon({
    super.key,
    required this.count,
    required this.size,
    this.color,
  });

  final int count;
  final double size;
  final Color? color;

  @override
  Widget build(BuildContext context) => Stack(
    alignment: Alignment.center,
    children: [
      Icon(Icons.people_alt_outlined, size: size, color: color),
      PositionedDirectional(
        end: 0,
        top: 0,
        child: DecoratedBox(
          decoration: BoxDecoration(
            color: Colors.black87,
            borderRadius: BorderRadius.circular(6),
          ),
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 3),
            child: Text(
              count > 99 ? '99+' : '$count',
              textScaler: TextScaler.noScaling,
              style: const TextStyle(
                color: Colors.white,
                fontSize: 9,
                fontWeight: FontWeight.w700,
                height: 1.1,
              ),
            ),
          ),
        ),
      ),
    ],
  );
}

Iterable<(SharedViewerValue, String)> labeledSharedViewers(
  List<SharedViewerValue> viewers,
) {
  final names = <String>{};
  final duplicates = <String>{};
  for (final viewer in viewers) {
    if (!names.add(viewer.name)) duplicates.add(viewer.name);
  }
  return viewers.map(
    (viewer) => (
      viewer,
      duplicates.contains(viewer.name)
          ? '${viewer.name} (#${viewer.id})'
          : viewer.name,
    ),
  );
}

Future<void> confirmSharedViewerDisconnect(
  FFI ffi, {
  required int? selfId,
  required int epoch,
  required String title,
  int? viewerId,
}) async {
  final roster = ffi.ffiModel.sharedViewers;
  bool canDisconnect() =>
      ffi.screenViewAuthority.accepts(epoch) &&
      roster.canDisconnect &&
      roster.selfId == selfId &&
      roster.viewers.any(
        (v) => v.id != selfId && (viewerId == null || v.id == viewerId),
      );

  if (!canDisconnect()) return;
  final confirmed = await ffi.dialogManager.show<bool>((_, close, __) {
    return ListenableBuilder(
      listenable: roster,
      builder: (context, _) {
        final confirm = canDisconnect() ? () => close(true) : null;
        return CustomAlertDialog(
          title: Text(title),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              if (viewerId == null) ...[
                Text(
                  '${translate('Viewers to disconnect')} '
                  '(${roster.viewers.where((v) => v.id != selfId).length})',
                ),
                const SizedBox(height: 8),
              ],
              Text(translate('Your connection will stay open.')),
            ],
          ),
          actions: [
            dialogButton(
              'Cancel',
              onPressed: () => close(false),
              isOutline: true,
            ),
            dialogButton('Disconnect', onPressed: confirm),
          ],
          onSubmit: confirm,
          onCancel: () => close(false),
        );
      },
    );
  }, backDismiss: isMobile);
  if (confirmed != true || !canDisconnect()) return;
  if (viewerId != null) {
    await bind.sessionDisconnectSharedViewer(
      sessionId: ffi.sessionId,
      viewerId: viewerId,
    );
  } else if (roster.supportsDisconnectOthers) {
    await bind.sessionDisconnectOtherViewers(sessionId: ffi.sessionId);
  } else {
    // Hosts at revision 283 accept one viewer ID per command.
    await Future.wait(
      roster.viewers
          .where((v) => v.id != selfId)
          .map(
            (v) => bind.sessionDisconnectSharedViewer(
              sessionId: ffi.sessionId,
              viewerId: v.id,
            ),
          ),
    );
  }
}

Future<void> showSharedViewersDialog(FFI ffi) async {
  final roster = ffi.ffiModel.sharedViewers;
  final epoch = ffi.screenViewAuthority.epoch;
  if (!roster.isShared || !ffi.screenViewAuthority.accepts(epoch)) return;
  await ffi.dialogManager.show<void>((_, close, __) {
    return ListenableBuilder(
      listenable: roster,
      builder: (context, _) {
        final viewers = ffi.screenViewAuthority.accepts(epoch)
            ? roster.viewers
            : const <SharedViewerValue>[];
        final selfId = roster.selfId;
        final canDisconnect = viewers.length > 1 && roster.canDisconnect;
        return CustomAlertDialog(
          title: Text('${translate('Connected viewers')} (${viewers.length})'),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              ...labeledSharedViewers(viewers).map((entry) {
                final (viewer, label) = entry;
                final isSelf = viewer.id == selfId;
                final disconnectTitle = translate(
                  'Disconnect {}?',
                ).replaceFirst('{}', label);
                return ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: Icon(
                    isSelf ? Icons.person_outline : Icons.computer_outlined,
                  ),
                  title: Text(label),
                  subtitle: isSelf ? Text(translate('This connection')) : null,
                  trailing: canDisconnect && !isSelf
                      ? IconButton(
                          icon: const Icon(Icons.person_remove_outlined),
                          tooltip: disconnectTitle,
                          onPressed: () => unawaited(
                            confirmSharedViewerDisconnect(
                              ffi,
                              selfId: selfId,
                              epoch: epoch,
                              title: disconnectTitle,
                              viewerId: viewer.id,
                            ),
                          ),
                        )
                      : null,
                );
              }),
            ],
          ),
          actions: [
            if (canDisconnect)
              dialogButton(
                'Disconnect Other',
                onPressed: () => unawaited(
                  confirmSharedViewerDisconnect(
                    ffi,
                    selfId: selfId,
                    epoch: epoch,
                    title: translate('Disconnect all other viewers?'),
                  ),
                ),
              ),
            dialogButton('Close', onPressed: () => close(), isOutline: true),
          ],
          onCancel: () => close(),
        );
      },
    );
  }, backDismiss: true);
}
