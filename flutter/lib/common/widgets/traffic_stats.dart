import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/formatter/id_formatter.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart';
import 'package:flutter_hbb/common/widgets/raised_segmented_control.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';

/// Traffic statistics of outgoing sessions per peer ID (native: `traffic_stats.rs`).

const kOptionEnableTrafficStats = 'enable-traffic-stats';
const kOptionTrafficStatsMonths = 'traffic-stats-months';
const kTrafficRetentionChoices = [3, 6, 12, 24];
const kTrafficDefaultRetention = 12;
const kTrafficPeriods = ['this', 'last', '3', '12'];

/// Network kinds in the order they are shown.
const kTrafficNetworks = ['wifi', 'mobile', 'other'];

/// Session kinds in the order they are shown.
const kTrafficKinds = ['desktop', 'file', 'terminal', 'camera', 'forward'];

class TrafficBytes {
  const TrafficBytes(this.rx, this.tx);

  final int rx;
  final int tx;

  int get total => rx + tx;

  static TrafficBytes fromJson(dynamic json) {
    if (json is! Map) return const TrafficBytes(0, 0);
    int number(dynamic value) => value is num ? value.toInt() : 0;
    return TrafficBytes(number(json['rx']), number(json['tx']));
  }
}

Map<String, TrafficBytes> _bytesMap(dynamic json) {
  if (json is! Map) return const {};
  return {
    for (final entry in json.entries)
      entry.key.toString(): TrafficBytes.fromJson(entry.value),
  };
}

int _int(dynamic value) => value is num ? value.toInt() : 0;

class TrafficPeerRow {
  const TrafficPeerRow({
    required this.id,
    required this.total,
    required this.networks,
    required this.sessions,
    required this.seconds,
  });

  final String id;
  final TrafficBytes total;
  final Map<String, TrafficBytes> networks;
  final int sessions;
  final int seconds;

  static TrafficPeerRow fromJson(Map json) => TrafficPeerRow(
        id: json['id']?.toString() ?? '',
        total: TrafficBytes.fromJson(json['total']),
        networks: _bytesMap(json['networks']),
        sessions: _int(json['sessions']),
        seconds: _int(json['seconds']),
      );
}

class TrafficSummary {
  const TrafficSummary({
    required this.enabled,
    required this.retention,
    required this.total,
    required this.networks,
    required this.peers,
  });

  final bool enabled;
  final int retention;
  final TrafficBytes total;
  final Map<String, TrafficBytes> networks;
  final List<TrafficPeerRow> peers;

  static TrafficSummary parse(String text) {
    dynamic json;
    try {
      json = jsonDecode(text);
    } catch (_) {}
    if (json is! Map) json = const {};
    final peers = json['peers'];
    return TrafficSummary(
      enabled: json['enabled'] != false,
      retention: _int(json['retention']) == 0
          ? kTrafficDefaultRetention
          : _int(json['retention']),
      total: TrafficBytes.fromJson(json['total']),
      networks: _bytesMap(json['networks']),
      peers: peers is List
          ? peers.whereType<Map>().map(TrafficPeerRow.fromJson).toList()
          : const [],
    );
  }
}

class TrafficPeerMonth {
  const TrafficPeerMonth({
    required this.month,
    required this.total,
    required this.networks,
    required this.kinds,
    required this.sessions,
    required this.seconds,
  });

  final String month;
  final TrafficBytes total;
  final Map<String, TrafficBytes> networks;
  final Map<String, TrafficBytes> kinds;
  final int sessions;
  final int seconds;

  static List<TrafficPeerMonth> parseList(String text) {
    dynamic json;
    try {
      json = jsonDecode(text);
    } catch (_) {}
    final months = json is Map ? json['months'] : null;
    if (months is! List) return const [];
    return months
        .whereType<Map>()
        .map((month) => TrafficPeerMonth(
              month: month['month']?.toString() ?? '',
              total: TrafficBytes.fromJson(month['total']),
              networks: _bytesMap(month['networks']),
              kinds: _bytesMap(month['kinds']),
              sessions: _int(month['sessions']),
              seconds: _int(month['seconds']),
            ))
        .toList();
  }
}

/// 1536 → "1.5 KB" (binary units, one decimal from KB on). A value moves to the next unit
/// at 1000, so that no number has four digits before the point ("1006.8 KB" → "1.0 MB").
String formatTrafficBytes(int bytes,
    {String Function(String) translateText = translate}) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  var value = bytes.toDouble();
  var unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  final number =
      unit == 0 ? value.toStringAsFixed(0) : value.toStringAsFixed(1);
  return '$number ${translateText('traffic-unit-${units[unit]}')}';
}

/// 3900 → "1 h 05 min", 300 → "5 min", 0 → "0 min".
String formatTrafficDuration(int seconds,
    {String Function(String) translateText = translate}) {
  final minutes = seconds ~/ 60;
  final hours = minutes ~/ 60;
  final rest = minutes % 60;
  final min = translateText('traffic-unit-min');
  if (hours == 0) return '$minutes $min';
  return '$hours ${translateText('traffic-unit-h')} ${rest.toString().padLeft(2, '0')} $min';
}

/// "2026-12" → "December 2026".
String formatTrafficMonth(String month,
    {String Function(String) translateText = translate}) {
  final parts = month.split('-');
  final number = parts.length == 2 ? int.tryParse(parts[1]) : null;
  if (number == null || number < 1 || number > 12) return month;
  return '${translateText('traffic-month-$number')} ${parts[0]}';
}

String trafficNetworkLabel(String network,
        {String Function(String) translateText = translate}) =>
    translateText('traffic-network-$network');

String trafficKindLabel(String kind,
        {String Function(String) translateText = translate}) =>
    translateText('traffic-kind-$kind');


String _peerTitle(String id) {
  String alias = '';
  try {
    alias = bind.mainGetPeerOptionSync(id: id, key: 'alias');
  } catch (_) {}
  return alias.isNotEmpty ? alias : formatID(id);
}

/// Received / sent / total of one set of bytes, side by side.
class TrafficTotalsRow extends StatelessWidget {
  const TrafficTotalsRow(this.bytes,
      {super.key, this.large = false, this.translateText = translate});

  final TrafficBytes bytes;
  final bool large;
  final String Function(String) translateText;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final valueStyle = (large
            ? theme.textTheme.titleMedium
            : theme.textTheme.bodyMedium)
        ?.copyWith(fontWeight: FontWeight.w600);
    final labelStyle = theme.textTheme.bodySmall;
    Widget cell(String label, int value) => Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(translateText(label), style: labelStyle),
              Text(formatTrafficBytes(value, translateText: translateText),
                  style: valueStyle),
            ],
          ),
        );
    return Row(
      children: [
        cell('Received', bytes.rx),
        cell('Sent', bytes.tx),
        cell('Total', bytes.total),
      ],
    );
  }
}

/// "Wi-Fi 1.2 GB · Mobile data 300 MB", for the networks that carried anything.
String trafficNetworksLine(Map<String, TrafficBytes> networks,
    {String Function(String) translateText = translate}) {
  return kTrafficNetworks
      .where((network) => (networks[network]?.total ?? 0) > 0)
      .map((network) =>
          '${trafficNetworkLabel(network, translateText: translateText)} '
          '${formatTrafficBytes(networks[network]!.total, translateText: translateText)}')
      .join(' · ');
}

/// The traffic of one peer, every kept month. From the peer card's menu and from the
/// settings table.
void showPeerTrafficDialog(String id, {VoidCallback? onChanged}) {
  final title = _peerTitle(id);
  gFFI.dialogManager.show((setState, close, context) {
    return CustomAlertDialog(
      title: Text('${translate('Traffic statistics')}: $title'),
      content: SizedBox(
        width: 420,
        child: FutureBuilder<String>(
          future: bind.mainGetPeerTrafficStats(id: id),
          builder: (context, snapshot) {
            if (!snapshot.hasData) {
              return const Padding(
                padding: EdgeInsets.all(24),
                child: Center(child: CircularProgressIndicator()),
              );
            }
            return PeerTrafficMonths(
              months: TrafficPeerMonth.parseList(snapshot.data!),
            );
          },
        ),
      ),
      actions: [
        dialogButton('traffic-reset-peer', isOutline: true, onPressed: () {
          CommonConfirmDialog(
            gFFI.dialogManager,
            translate('traffic-reset-peer-confirm'),
            () async {
              await bind.mainResetTrafficStats(id: id);
              close();
              onChanged?.call();
            },
          );
        }),
        dialogButton('Close', onPressed: close),
      ],
      onCancel: close,
    );
  }, backDismiss: true, clickMaskDismiss: true);
}

/// The months of one peer, newest first.
class PeerTrafficMonths extends StatelessWidget {
  const PeerTrafficMonths(
      {super.key, required this.months, this.translateText = translate});

  final List<TrafficPeerMonth> months;
  final String Function(String) translateText;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final tr = translateText;
    if (months.isEmpty) {
      return Padding(
        padding: const EdgeInsets.symmetric(vertical: 16),
        child: Text(tr('traffic-empty')),
      );
    }
    final small = theme.textTheme.bodySmall;
    return Column(
      key: const Key('peer-traffic-months'),
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        for (final month in months) ...[
          Text(
            formatTrafficMonth(month.month, translateText: tr),
            style: theme.textTheme.titleSmall
                ?.copyWith(fontWeight: FontWeight.w600),
          ),
          const SizedBox(height: 4),
          TrafficTotalsRow(month.total, translateText: tr),
          if (trafficNetworksLine(month.networks, translateText: tr).isNotEmpty)
            Text(trafficNetworksLine(month.networks, translateText: tr),
                    style: small)
                .marginOnly(top: 4),
          if (month.kinds.length > 1)
            Text(
              kTrafficKinds
                  .where((kind) => (month.kinds[kind]?.total ?? 0) > 0)
                  .map((kind) =>
                      '${trafficKindLabel(kind, translateText: tr)} '
                      '${formatTrafficBytes(month.kinds[kind]!.total, translateText: tr)}')
                  .join(' · '),
              style: small,
            ).marginOnly(top: 2),
          Text(
            '${tr('Sessions')}: ${month.sessions} · '
            '${tr('Time in sessions')}: ${formatTrafficDuration(month.seconds, translateText: tr)}',
            style: small,
          ).marginOnly(top: 2),
          const Divider(height: 20),
        ],
      ],
    );
  }
}

/// The statistics of a period: totals, networks, the peers by traffic, and the options.
class TrafficStatsView extends StatefulWidget {
  const TrafficStatsView({
    super.key,
    this.showOptions = true,
    this.loadSummary,
    this.peerTitle,
    this.translateText = translate,
  });

  final bool showOptions;

  /// The native summary of a period; tests give their own.
  final Future<String> Function(String period)? loadSummary;

  /// The name shown for a peer ID: its alias, or the ID.
  final String Function(String id)? peerTitle;
  final String Function(String) translateText;

  @override
  State<TrafficStatsView> createState() => _TrafficStatsViewState();
}

class _TrafficStatsViewState extends State<TrafficStatsView> {
  String _period = 'this';
  late Future<TrafficSummary> _summary = _load();

  Future<TrafficSummary> _load() async {
    final load = widget.loadSummary ??
        (String period) => bind.mainGetTrafficStats(period: period);
    return TrafficSummary.parse(await load(_period));
  }

  // A block, not an arrow: setState refuses a callback that returns the Future.
  void _reload() => setState(() {
        _summary = _load();
      });

  String _title(String id) => (widget.peerTitle ?? _peerTitle)(id);

  String _subtitle(TrafficPeerRow peer) {
    final title = _title(peer.id);
    return [
      if (title != formatID(peer.id)) formatID(peer.id),
      trafficNetworksLine(peer.networks, translateText: widget.translateText),
    ].where((text) => text.isNotEmpty).join(' · ');
  }

  // Short names: four of them share the width of a phone.
  String _periodLabel(String period) =>
      widget.translateText('traffic-period-$period');

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final tr = widget.translateText;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        RaisedSegmentedControl<String>(
          key: const Key('traffic-period'),
          height: isMobile ? 44 : 38,
          fontSize: isMobile ? 15 : 14,
          segments: [
            for (final period in kTrafficPeriods)
              RaisedSegment(value: period, label: _periodLabel(period)),
          ],
          selected: _period,
          onChanged: (period) {
            _period = period;
            _reload();
          },
        ),
        const SizedBox(height: 12),
        FutureBuilder<TrafficSummary>(
          future: _summary,
          builder: (context, snapshot) {
            final summary = snapshot.data;
            if (summary == null) {
              return const Padding(
                padding: EdgeInsets.all(16),
                child: Center(child: CircularProgressIndicator()),
              );
            }
            return Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                TrafficTotalsRow(summary.total,
                    large: true, translateText: tr),
                if (trafficNetworksLine(summary.networks, translateText: tr)
                    .isNotEmpty)
                  Text(
                    trafficNetworksLine(summary.networks, translateText: tr),
                    style: theme.textTheme.bodySmall,
                  ).marginOnly(top: 4),
                const SizedBox(height: 8),
                if (summary.peers.isEmpty)
                  Padding(
                    padding: const EdgeInsets.symmetric(vertical: 12),
                    child: Text(tr('traffic-empty')),
                  )
                else
                  for (final peer in summary.peers)
                    ListTile(
                      key: ValueKey('traffic-peer-${peer.id}'),
                      dense: true,
                      contentPadding: EdgeInsets.zero,
                      title: Text(_title(peer.id)),
                      subtitle: Text(_subtitle(peer)),
                      trailing: Text(
                        formatTrafficBytes(peer.total.total, translateText: tr),
                        style: theme.textTheme.bodyMedium
                            ?.copyWith(fontWeight: FontWeight.w600),
                      ),
                      onTap: () =>
                          showPeerTrafficDialog(peer.id, onChanged: _reload),
                    ),
                Text(
                  tr('traffic-vpn-note'),
                  style: theme.textTheme.bodySmall,
                ).marginOnly(top: 8),
                if (widget.showOptions) _options(summary),
              ],
            );
          },
        ),
      ],
    );
  }

  Widget _options(TrafficSummary summary) {
    final retention = kTrafficRetentionChoices.contains(summary.retention)
        ? summary.retention
        : kTrafficDefaultRetention;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const Divider(height: 24),
        SwitchListTile(
          key: const Key('traffic-enabled'),
          contentPadding: EdgeInsets.zero,
          dense: true,
          title: Text(widget.translateText('Count traffic')),
          value: summary.enabled,
          onChanged: (value) async {
            await bind.mainSetLocalOption(
                key: kOptionEnableTrafficStats, value: value ? '' : 'N');
            _reload();
          },
        ),
        Row(
          children: [
            Expanded(child: Text(widget.translateText('Keep statistics'))),
            DropdownButton<int>(
              key: const Key('traffic-retention'),
              value: retention,
              items: [
                for (final months in kTrafficRetentionChoices)
                  DropdownMenuItem(
                    value: months,
                    child: Text(widget.translateText('$months months')),
                  ),
              ],
              onChanged: (value) async {
                if (value == null) return;
                await bind.mainSetLocalOption(
                  key: kOptionTrafficStatsMonths,
                  value: value == kTrafficDefaultRetention ? '' : '$value',
                );
                _reload();
              },
            ),
          ],
        ),
        Align(
          alignment: Alignment.centerLeft,
          child: TextButton.icon(
            key: const Key('traffic-clear-all'),
            icon: const Icon(Icons.delete_outline),
            label: Text(widget.translateText('Clear all')),
            onPressed: () => CommonConfirmDialog(
              gFFI.dialogManager,
              translate('traffic-clear-all-confirm'),
              () async {
                await bind.mainResetTrafficStats(id: '');
                _reload();
              },
            ),
          ),
        ),
      ],
    );
  }
}

/// The statistics as a page of their own, for the mobile settings.
class TrafficStatsPage extends StatelessWidget {
  const TrafficStatsPage({super.key});

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: Text(translate('Traffic statistics'))),
      body: ListView(
        padding: const EdgeInsets.all(16),
        children: const [TrafficStatsView()],
      ),
    );
  }
}
