import 'dart:async';

import 'package:flutter/material.dart';

import '../../common.dart';
import '../../mobile/widgets/mobile_modal.dart';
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
  final request = _ViewerDisconnect(ffi, selfId, epoch, title, viewerId);
  if (await request.confirm() == true) await request.send();
}

class _ViewerDisconnect {
  const _ViewerDisconnect(
    this.ffi,
    this.selfId,
    this.epoch,
    this.title,
    this.viewerId,
  );

  final FFI ffi;
  final int? selfId;
  final int epoch;
  final String title;
  final int? viewerId;

  SharedViewersModel get roster => ffi.ffiModel.sharedViewers;

  bool get canDisconnect =>
      ffi.screenViewAuthority.accepts(epoch) &&
      roster.canDisconnect &&
      roster.selfId == selfId &&
      roster.viewers.any(
        (v) => v.id != selfId && (viewerId == null || v.id == viewerId),
      );

  Future<bool?> confirm() async {
    if (!canDisconnect) return false;
    final confirmed = await ffi.dialogManager.show<bool>(
      (_, close, __) {
        return ListenableBuilder(
          listenable: roster,
          builder: (context, _) {
            final confirm = canDisconnect ? () => close(true) : null;
            return CustomAlertDialog(
              mobilePresentation: true,
              mobileDecision: true,
              mobileDestructive: true,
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
      },
      backDismiss: isMobile || useMobileModalDesign,
      backResult: false,
    );
    return confirmed == null ? null : confirmed && canDisconnect;
  }

  Future<void> send() async {
    if (!canDisconnect) return;
    final targetId = viewerId;
    if (targetId != null) {
      await bind.sessionDisconnectSharedViewer(
        sessionId: ffi.sessionId,
        viewerId: targetId,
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
}

Future<void> showSharedViewersDialog(FFI ffi) async {
  final roster = ffi.ffiModel.sharedViewers;
  final epoch = ffi.screenViewAuthority.epoch;
  if (!roster.isShared || !ffi.screenViewAuthority.accepts(epoch)) return;
  final mobile = useMobileModalDesign;
  while (ffi.screenViewAuthority.accepts(epoch)) {
    final request = await ffi.dialogManager.show<_ViewerDisconnect>((
      _,
      close,
      __,
    ) {
      return ListenableBuilder(
        listenable: roster,
        builder: (context, _) {
          final viewers = ffi.screenViewAuthority.accepts(epoch)
              ? roster.viewers
              : const <SharedViewerValue>[];
          final selfId = roster.selfId;
          final canDisconnect = viewers.length > 1 && roster.canDisconnect;
          final title = Text(
            '${translate('Connected viewers')} (${viewers.length})',
          );

          void disconnect(String title, [int? viewerId]) {
            final request = _ViewerDisconnect(
              ffi,
              selfId,
              epoch,
              title,
              viewerId,
            );
            if (mobile) {
              close(request);
            } else {
              unawaited(() async {
                if (await request.confirm() == true) await request.send();
              }());
            }
          }

          Widget viewerRow(SharedViewerValue viewer, String name) {
            final current = viewer.id == selfId;
            final leading = Icon(
              current ? Icons.person_outline : Icons.computer_outlined,
            );
            final subtitle = current
                ? Text(translate('This connection'))
                : null;
            final confirmation = translate(
              'Disconnect {}?',
            ).replaceFirst('{}', name);
            final trailing = canDisconnect && !current
                ? IconButton(
                    icon: const Icon(Icons.person_remove_outlined),
                    tooltip: confirmation,
                    onPressed: () => disconnect(confirmation, viewer.id),
                  )
                : null;
            if (mobile) {
              return MobileMenuRow(
                key: ValueKey(viewer.id),
                leading: leading,
                title: Text(name),
                subtitle: subtitle,
                trailing: trailing,
              );
            }
            return ListTile(
              key: ValueKey(viewer.id),
              contentPadding: EdgeInsets.zero,
              leading: leading,
              title: Text(name),
              subtitle: subtitle,
              trailing: trailing,
            );
          }

          final rows = [
            for (final (viewer, label) in labeledSharedViewers(viewers))
              viewerRow(viewer, label),
          ];
          void disconnectOthers() =>
              disconnect(translate('Disconnect all other viewers?'));
          if (mobile) {
            return MobileMenuSheet(
              title: title,
              onClose: () => close(),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  MobileMenuGroup(children: rows),
                  if (canDisconnect) ...[
                    const SizedBox(height: 8),
                    MobileMenuRow(
                      leading: const Icon(Icons.group_remove_outlined),
                      title: Text(translate('Disconnect Other')),
                      destructive: true,
                      onTap: disconnectOthers,
                    ),
                  ],
                ],
              ),
            );
          }
          return CustomAlertDialog(
            title: title,
            content: Column(mainAxisSize: MainAxisSize.min, children: rows),
            actions: [
              if (canDisconnect)
                dialogButton('Disconnect Other', onPressed: disconnectOthers),
              dialogButton('Close', onPressed: () => close(), isOutline: true),
            ],
            onCancel: () => close(),
          );
        },
      );
    }, backDismiss: true);
    if (request == null) return;
    final confirmed = await request.confirm();
    if (confirmed == null) return;
    if (confirmed) unawaited(request.send());
  }
}
