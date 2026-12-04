import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/traffic_stats.dart';
import 'package:flutter_test/flutter_test.dart';

String plain(String key) => key;

void main() {
  test('bytes are shown in binary units with one decimal', () {
    expect(formatTrafficBytes(0, translateText: plain), '0 traffic-unit-B');
    expect(formatTrafficBytes(999, translateText: plain), '999 traffic-unit-B');
    expect(formatTrafficBytes(1023, translateText: plain), '1.0 traffic-unit-KB');
    expect(
      formatTrafficBytes(1006 * 1024, translateText: plain),
      '1.0 traffic-unit-MB',
    );
    expect(formatTrafficBytes(1536, translateText: plain), '1.5 traffic-unit-KB');
    expect(
      formatTrafficBytes(5 * 1024 * 1024 * 1024 ~/ 2, translateText: plain),
      '2.5 traffic-unit-GB',
    );
  });

  test('session time is shown in hours and minutes', () {
    expect(formatTrafficDuration(0, translateText: plain), '0 traffic-unit-min');
    expect(formatTrafficDuration(300, translateText: plain), '5 traffic-unit-min');
    expect(
      formatTrafficDuration(3900, translateText: plain),
      '1 traffic-unit-h 05 traffic-unit-min',
    );
  });

  test('a month is shown by its name', () {
    expect(
      formatTrafficMonth('2026-12', translateText: plain),
      'traffic-month-12 2026',
    );
    expect(formatTrafficMonth('broken', translateText: plain), 'broken');
  });

  test('the summary of a period is read from the native answer', () {
    final summary = TrafficSummary.parse(jsonEncode({
      'enabled': true,
      'retention': 6,
      'total': {'rx': 1000, 'tx': 100},
      'networks': {
        'wifi': {'rx': 900, 'tx': 90},
        'mobile': {'rx': 100, 'tx': 10},
      },
      'peers': [
        {
          'id': 'big',
          'total': {'rx': 900, 'tx': 90},
          'networks': {
            'wifi': {'rx': 900, 'tx': 90},
          },
          'sessions': 2,
          'seconds': 120,
        },
        {
          'id': 'small',
          'total': {'rx': 100, 'tx': 10},
          'sessions': 1,
          'seconds': 30,
        },
      ],
    }));
    expect(summary.enabled, isTrue);
    expect(summary.retention, 6);
    expect(summary.total.total, 1100);
    expect(summary.networks['mobile']!.rx, 100);
    expect(summary.peers.map((peer) => peer.id), ['big', 'small']);
    expect(summary.peers.first.sessions, 2);
    expect(summary.peers.last.networks, isEmpty);
  });

  test('a broken answer gives an empty summary, never an error', () {
    final summary = TrafficSummary.parse('not json');
    expect(summary.peers, isEmpty);
    expect(summary.total.total, 0);
    expect(summary.retention, kTrafficDefaultRetention);
    expect(summary.enabled, isTrue);
    expect(TrafficPeerMonth.parseList('[]'), isEmpty);
  });

  testWidgets('a peer shows its months with networks, kinds and time', (
    tester,
  ) async {
    final months = TrafficPeerMonth.parseList(jsonEncode({
      'months': [
        {
          'month': '2026-12',
          'total': {'rx': 3 * 1024 * 1024, 'tx': 1024 * 1024},
          'networks': {
            'wifi': {'rx': 2 * 1024 * 1024, 'tx': 1024 * 1024},
            'mobile': {'rx': 1024 * 1024, 'tx': 0},
          },
          'kinds': {
            'desktop': {'rx': 3 * 1024 * 1024 - 1024, 'tx': 1024 * 1024},
            'file': {'rx': 1024, 'tx': 0},
          },
          'sessions': 3,
          'seconds': 3900,
        },
        {
          'month': '2026-11',
          'total': {'rx': 10, 'tx': 5},
          'kinds': {
            'desktop': {'rx': 10, 'tx': 5},
          },
          'sessions': 1,
          'seconds': 60,
        },
      ],
    }));
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: SingleChildScrollView(
          child: PeerTrafficMonths(months: months, translateText: plain),
        ),
      ),
    ));

    // Newest first.
    final first = tester.getTopLeft(find.text('traffic-month-12 2026'));
    final second = tester.getTopLeft(find.text('traffic-month-11 2026'));
    expect(first.dy, lessThan(second.dy));
    // Wi-Fi and mobile apart, and the kinds when there are more than one.
    expect(find.textContaining('traffic-network-wifi'), findsOneWidget);
    expect(find.textContaining('traffic-network-mobile'), findsOneWidget);
    expect(find.textContaining('traffic-kind-file'), findsOneWidget);
    // One kind only: no breakdown line for November.
    expect(find.textContaining('traffic-kind-desktop'), findsOneWidget);
    expect(find.textContaining('Time in sessions'), findsNWidgets(2));
    expect(tester.takeException(), isNull);
  });

  testWidgets('a peer without counted traffic says so', (tester) async {
    await tester.pumpWidget(const MaterialApp(
      home: Scaffold(
        body: PeerTrafficMonths(months: [], translateText: plain),
      ),
    ));
    expect(find.text('traffic-empty'), findsOneWidget);
  });

  group('the statistics of a period', () {
    String summaryOf(String period) => jsonEncode({
          'enabled': true,
          'retention': 12,
          'total': period == 'this'
              ? {'rx': 3 * 1024 * 1024, 'tx': 1024 * 1024}
              : {'rx': 0, 'tx': 0},
          'networks': period == 'this'
              ? {
                  'wifi': {'rx': 2 * 1024 * 1024, 'tx': 1024 * 1024},
                  'mobile': {'rx': 1024 * 1024, 'tx': 0},
                }
              : {},
          'peers': period == 'this'
              ? [
                  {
                    'id': '123456789',
                    'total': {'rx': 2 * 1024 * 1024, 'tx': 1024 * 1024},
                    'networks': {
                      'wifi': {'rx': 2 * 1024 * 1024, 'tx': 1024 * 1024},
                    },
                  },
                  {
                    'id': '10.0.77.3',
                    'total': {'rx': 1024 * 1024, 'tx': 0},
                    'networks': {
                      'mobile': {'rx': 1024 * 1024, 'tx': 0},
                    },
                  },
                ]
              : [],
        });

    Widget view(List<String> asked) => MaterialApp(
          home: Scaffold(
            body: SingleChildScrollView(
              child: TrafficStatsView(
                showOptions: false,
                translateText: plain,
                peerTitle: (id) => id == '10.0.77.3' ? 'Office PC' : id,
                loadSummary: (period) async {
                  asked.add(period);
                  return summaryOf(period);
                },
              ),
            ),
          ),
        );

    testWidgets('shows the totals, the networks and the peers by traffic', (
      tester,
    ) async {
      final asked = <String>[];
      await tester.pumpWidget(view(asked));
      await tester.pumpAndSettle();

      expect(asked, ['this']);
      expect(find.text('4.0 traffic-unit-MB'), findsOneWidget);
      expect(
        find.text('traffic-network-wifi 3.0 traffic-unit-MB · '
            'traffic-network-mobile 1.0 traffic-unit-MB'),
        findsOneWidget,
      );
      // Largest first, as the native side ordered them; the alias with the ID under it.
      final first = tester.getTopLeft(find.byKey(const ValueKey('traffic-peer-123456789')));
      final second = tester.getTopLeft(find.byKey(const ValueKey('traffic-peer-10.0.77.3')));
      expect(first.dy, lessThan(second.dy));
      expect(find.text('Office PC'), findsOneWidget);
      expect(find.textContaining('10.0.77.3 · traffic-network-mobile'), findsOneWidget);
    });

    testWidgets('another period is asked for and an empty one says so', (
      tester,
    ) async {
      final asked = <String>[];
      await tester.pumpWidget(view(asked));
      await tester.pumpAndSettle();

      await tester.tap(find.text('traffic-period-last'));
      await tester.pumpAndSettle();
      expect(asked, ['this', 'last']);
      expect(find.text('traffic-empty'), findsOneWidget);
      expect(find.byKey(const ValueKey('traffic-peer-123456789')), findsNothing);
    });
  });
}
