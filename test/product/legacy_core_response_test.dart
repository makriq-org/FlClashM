import 'dart:async';
import 'dart:convert';

import 'package:flclashx/common/common.dart';
import 'package:flclashx/core/controller.dart';
import 'package:flclashx/core/event.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/manager/core_manager.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flclashx/views/dashboard/widgets/memory_info.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';

import '../helpers/test_app.dart';

void main() {
  test('rule, global and direct modes project the right group visibility', () {
    final container = ProviderContainer(
      overrides: [
        groupsProvider.overrideWithBuild(
          (_, _) => const [
            Group(name: 'configured', type: GroupType.Selector, hidden: false),
            Group(name: 'GLOBAL', type: GroupType.Selector, hidden: true),
          ],
        ),
      ],
    );
    addTearDown(container.dispose);
    final subscription = container.listen(
      currentGroupsStateProvider,
      (_, _) {},
    );
    addTearDown(subscription.close);
    expect(
      container.read(currentGroupsStateProvider).value.map((g) => g.name),
      ['configured'],
    );
    container.read(patchClashConfigProvider.notifier).value =
        const PatchClashConfig(mode: Mode.global);
    expect(
      container.read(currentGroupsStateProvider).value.map((g) => g.name),
      ['GLOBAL', 'configured'],
    );
    container.read(patchClashConfigProvider.notifier).value =
        const PatchClashConfig(mode: Mode.direct);
    expect(container.read(currentGroupsStateProvider).value, isEmpty);
  });

  test('delay UI sends the legacy JSON payload and reads its result', () async {
    final core = CoreController.scoped(
      legacyInvoke: (method, data) async {
        expect(method, 'asyncTestDelay');
        expect(data, isA<String>());
        final params = jsonDecode(data! as String) as Map;
        expect(params['proxy-name'], 'node-a');
        expect(params['test-url'], 'https://example.com/check');
        expect(params['timeout'], greaterThan(0));
        return jsonEncode({
          'name': params['proxy-name'],
          'url': params['test-url'],
          'value': 42,
        });
      },
    );
    final delay = await core.getDelay(
      'https://example.com/check',
      'node-a',
    );
    expect(delay?.value, 42);
    expect(delay?.name, 'node-a');
    expect(delay?.url, 'https://example.com/check');
  });

  test('proxy UI uses the ordered diagnostic envelope', () async {
    final core = CoreController.scoped(
      legacyInvoke: (method, data) async {
        expect(method, 'getProxiesData');
        return {
          'all': ['second', 'first', 'GLOBAL'],
          'proxies': {
            'GLOBAL': {
              'type': 'Selector',
              'hidden': true,
              'all': ['DIRECT'],
            },
            'first': {
              'type': 'Selector',
              'hidden': false,
              'all': ['DIRECT'],
            },
            'second': {
              'type': 'Selector',
              'hidden': false,
              'all': ['DIRECT'],
            },
          },
        };
      },
    );
    final proxies = await core.getProxies();
    expect(proxies.all, ['second', 'first', 'GLOBAL']);
    expect(proxies.proxies['GLOBAL']['hidden'], true);
  });

  test(
    'connection UI reads the mihomo snapshot through the Android action',
    () async {
      List<Map<String, Object?>>? connections = [
        {
          'id': 'connection-1',
          'metadata': {
            'network': 'tcp',
            'host': 'example.com',
            'destinationPort': '443',
            'dnsMode': 'normal',
          },
          'upload': 128,
          'download': 256,
          'start': '2026-12-11T10:00:00Z',
          'chains': ['DIRECT'],
          'rule': 'Match',
          'rulePayload': '',
        },
      ];
      final core = CoreController.scoped(
        legacyInvoke: (method, data) async {
          expect(method, 'getConnections');
          expect(data, isNull);
          return jsonEncode({
            'uploadTotal': 128,
            'downloadTotal': 256,
            'connections': connections,
            'memory': 0,
          });
        },
      );

      final connection = (await core.getConnections()).single;
      expect(connection.id, 'connection-1');
      expect(connection.metadata.host, 'example.com');
      expect(connection.metadata.destinationPort, '443');
      expect(connection.chains, ['DIRECT']);
      expect(connection.upload, 128);
      expect(connection.download, 256);

      connections = null;
      expect(await core.getConnections(), isEmpty);
    },
  );

  test('absent legacy provider is nullable and malformed JSON still fails', () {
    expect(decodeLegacyResult(''), isNull);
    expect(decodeLegacyResult('null'), isNull);
    expect(() => decodeLegacyResult('{'), throwsFormatException);
  });

  test('channel maps retain types for generated route and proxy models', () {
    final route = RouteSnapshot.fromJson(
      normalizeLegacyJson(<dynamic, dynamic>{
        'picks': <dynamic, dynamic>{'group': 'DIRECT'},
      }),
    );
    expect(route.picks, {'group': 'DIRECT'});
    final proxies = ProxiesData.fromJson(
      normalizeLegacyJson(<dynamic, dynamic>{
        'all': ['group'],
        'proxies': <dynamic, dynamic>{
          'group': <dynamic, dynamic>{
            'type': 'Selector',
            'all': ['DIRECT'],
          },
        },
      }),
    );
    expect(proxies.proxies['group'], isA<Map<String, dynamic>>());
  });

  test('flat engine proxies become a typed upstream proxy envelope', () {
    final response = legacyProxyEnvelope(<dynamic, dynamic>{
      'group': <String, dynamic>{
        'type': 'Selector',
        'all': ['DIRECT'],
      },
    });
    final proxies = ProxiesData.fromJson(response);
    expect(proxies.all, ['group']);
    expect(proxies.proxies['group']['all'], ['DIRECT']);
  });

  test('a group named proxies is not mistaken for a response envelope', () {
    final response = legacyProxyEnvelope({
      'proxies': {
        'type': 'Selector',
        'all': ['DIRECT'],
      },
      'all': {
        'type': 'Selector',
        'all': ['DIRECT'],
      },
    });
    expect(ProxiesData.fromJson(response).all, ['proxies', 'all']);
  });

  test('providers sync loads external providers and ignores transport failures', () async {
    var shouldFail = false;
    final core = CoreController.scoped(
      legacyInvoke: (method, data) async {
        expect(method, 'getExternalProviders');
        if (shouldFail) throw StateError('binder unavailable');
        return jsonEncode([
          {
            'name': 'sub-a',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 12,
            'path': '/providers/sub-a',
            'update-at': '2026-12-18T10:00:00Z',
          },
        ]);
      },
    );
    final container = ProviderContainer(
      overrides: [coreHandlerProvider.overrideWithValue(core)],
    );
    addTearDown(container.dispose);

    expect(await container.read(providersProvider.notifier).syncProviders(), isTrue);
    expect(container.read(providersProvider.notifier).needsSync, isFalse);
    expect(container.read(providersProvider).map((p) => p.name), ['sub-a']);
    expect(container.read(providersProvider).single.count, 12);

    shouldFail = true;
    expect(await container.read(providersProvider.notifier).syncProviders(), isFalse);
    expect(container.read(providersProvider.notifier).needsSync, isTrue);
    expect(container.read(providersProvider).map((p) => p.name), ['sub-a']);

    shouldFail = false;
    expect(await container.read(providersProvider.notifier).syncProviders(), isTrue);
    expect(container.read(providersProvider.notifier).needsSync, isFalse);
  });

  test(
    'providers sync retries automatically when setProvider runs in flight',
    () async {
      final first = Completer<String>();
      final second = Completer<String>();
      var calls = 0;
      final core = CoreController.scoped(
        legacyInvoke: (method, data) {
          expect(method, 'getExternalProviders');
          return ++calls == 1 ? first.future : second.future;
        },
      );
      final container = ProviderContainer(
        overrides: [coreHandlerProvider.overrideWithValue(core)],
      );
      addTearDown(container.dispose);

      final notifier = container.read(providersProvider.notifier)
        ..value = [
          ExternalProvider(
            name: 'sub-a',
            type: 'Proxy',
            vehicleType: 'HTTP',
            count: 5,
            path: '/providers/sub-a',
            updateAt: DateTime.utc(2026, 12, 19, 10),
          ),
        ];

      final pendingSync = notifier.syncProviders();
      notifier.setProvider(
        ExternalProvider(
          name: 'sub-a',
          type: 'Proxy',
          vehicleType: 'HTTP',
          count: 9,
          path: '/providers/sub-a',
          updateAt: DateTime.utc(2026, 12, 19, 11),
        ),
      );

      // Stale full response (count=5, plus a newly added sub-b) must not
      // overwrite count=9 and must immediately trigger a fresh read.
      first.complete(
        jsonEncode([
          {
            'name': 'sub-a',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 5,
            'path': '/providers/sub-a',
            'update-at': '2026-12-19T10:00:00Z',
          },
          {
            'name': 'sub-b',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 3,
            'path': '/providers/sub-b',
            'update-at': '2026-12-19T10:00:00Z',
          },
        ]),
      );
      await Future<void>.delayed(Duration.zero);
      expect(calls, 2);
      expect(container.read(providersProvider).single.count, 9);

      second.complete(
        jsonEncode([
          {
            'name': 'sub-a',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 9,
            'path': '/providers/sub-a',
            'update-at': '2026-12-19T11:00:00Z',
          },
          {
            'name': 'sub-b',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 3,
            'path': '/providers/sub-b',
            'update-at': '2026-12-19T10:00:00Z',
          },
        ]),
      );
      expect(await pendingSync, isTrue);
      expect(
        container.read(providersProvider).map((p) => (p.name, p.count)),
        [('sub-a', 9), ('sub-b', 3)],
      );
      expect(notifier.needsSync, isFalse);
    },
  );

  test('providers sync drops stale out-of-order responses', () async {
    final first = Completer<String>();
    final second = Completer<String>();
    var calls = 0;
    final core = CoreController.scoped(
      legacyInvoke: (method, data) {
        expect(method, 'getExternalProviders');
        return ++calls == 1 ? first.future : second.future;
      },
    );
    final container = ProviderContainer(
      overrides: [coreHandlerProvider.overrideWithValue(core)],
    );
    addTearDown(container.dispose);

    final notifier = container.read(providersProvider.notifier);
    final oldSync = notifier.syncProviders();
    final newSync = notifier.syncProviders();

    second.complete(
      jsonEncode([
        {
          'name': 'profile-b',
          'type': 'Proxy',
          'vehicle-type': 'HTTP',
          'count': 2,
          'path': '/providers/profile-b',
          'update-at': '2026-12-19T10:00:00Z',
        },
      ]),
    );
    expect(await newSync, isTrue);
    expect(container.read(providersProvider).map((p) => p.name), ['profile-b']);

    first.complete(
      jsonEncode([
        {
          'name': 'profile-a',
          'type': 'Proxy',
          'vehicle-type': 'HTTP',
          'count': 1,
          'path': '/providers/profile-a',
          'update-at': '2026-12-19T09:00:00Z',
        },
      ]),
    );
    expect(await oldSync, isFalse);
    expect(container.read(providersProvider).map((p) => p.name), ['profile-b']);
  });

  testWidgets('CoreManager handles loaded("all") and single-provider loaded events', (
    tester,
  ) async {
    final calls = <(String, Object?)>[];
    final core = CoreController.scoped(
      legacyInvoke: (method, data) async {
        calls.add((method, data));
        if (method == 'getExternalProviders') {
          return jsonEncode([
            {
              'name': 'sub-a',
              'type': 'Proxy',
              'vehicle-type': 'HTTP',
              'count': 5,
              'path': '/providers/sub-a',
              'update-at': '2026-12-18T10:00:00Z',
            },
          ]);
        }
        if (method == 'getExternalProvider' && data == 'sub-a') {
          return jsonEncode({
            'name': 'sub-a',
            'type': 'Proxy',
            'vehicle-type': 'HTTP',
            'count': 9,
            'path': '/providers/sub-a',
            'update-at': '2026-12-18T11:00:00Z',
          });
        }
        if (method == 'getProxiesData') {
          return {'all': <String>[], 'proxies': <String, dynamic>{}};
        }
        return true;
      },
    );
    late ProviderContainer container;
    await tester.pumpWidget(
      TestApp(
        wrapInProviderScope: true,
        overrides: [
          coreHandlerProvider.overrideWithValue(core),
          appSettingProvider.overrideWithBuild(
            (_, _) => const AppSettingProps(openLogs: false),
          ),
        ],
        child: CoreManager(
          child: Consumer(
            builder: (context, ref, _) {
              container = ProviderScope.containerOf(context);
              return const SizedBox.shrink();
            },
          ),
        ),
      ),
    );
    await tester.pump();

    coreEventManager.sendEvent(
      const CoreEvent(type: CoreEventType.loaded, data: 'all'),
    );
    await tester.pump();
    await tester.pump();
    expect(container.read(providersProvider).single.count, 5);
    expect(
      calls.any((c) => c.$1 == 'getExternalProvider' && c.$2 == 'all'),
      isFalse,
    );

    coreEventManager.sendEvent(
      const CoreEvent(type: CoreEventType.loaded, data: 'sub-a'),
    );
    await tester.pump();
    await tester.pump();
    expect(container.read(providersProvider).single.count, 9);

    // Cancel debounced updateGroups timer scheduled by onLoaded.
    await tester.pump(const Duration(seconds: 6));
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets('MemoryInfo treats remote core RSS as a separate process', (
    tester,
  ) async {
    const coreRss = 40 * 1024 * 1024;
    const coreHeap = 12 * 1024 * 1024;
    const coreIdle = 4 * 1024 * 1024;
    const coreStack = 1 * 1024 * 1024;
    const coreOther = 3 * 1024 * 1024;
    final core = CoreController.scoped(
      legacyInvoke: (method, data) async {
        expect(method, 'getMemoryStats');
        return {
          'rss': coreRss,
          'heapInuse': coreHeap,
          'heapIdle': coreIdle,
          'stackInuse': coreStack,
          'runtimeOther': coreOther,
        };
      },
    );
    await tester.pumpWidget(
      TestApp(
        wrapInProviderScope: true,
        overrides: [
          coreHandlerProvider.overrideWithValue(core),
          coreStatusProvider.overrideWithBuild((_, _) => CoreStatus.connected),
        ],
        child: const SizedBox(width: 240, height: 140, child: MemoryInfo()),
      ),
    );
    await tester.pump();
    await tester.pump();

    await tester.tap(find.byType(MemoryInfo));
    await tester.pumpAndSettle();

    // Separate :remote process: Core shows full RSS (40 MiB), not runtimeTotal
    // (20 MiB), and the App section is not labeled as shared.
    const runtimeTotal = coreHeap + coreIdle + coreStack + coreOther;
    expect(find.text(coreRss.traffic.show), findsOneWidget);
    expect(find.text(runtimeTotal.traffic.show), findsNothing);
    expect(
      find.descendant(
        of: find.byType(MemoryDetailSheet),
        matching: find.text('App'),
      ),
      findsOneWidget,
    );

    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets(
    'MemoryDetailSheet keeps core breakdown percentages within 100% when heapIdle exceeds RSS',
    (tester) async {
      const coreRss = 4 * 1024 * 1024;
      const coreHeap = 2 * 1024 * 1024;
      const coreIdle = 64 * 1024 * 1024;
      const coreStack = 1 * 1024 * 1024;
      const coreOther = 1 * 1024 * 1024;
      const snapshot = MemorySnapshot(
        app: 20 * 1024 * 1024,
        coreTotal: coreRss,
        core: CoreMemoryStats(
          rss: coreRss,
          heapInuse: coreHeap,
          heapIdle: coreIdle,
          stackInuse: coreStack,
          runtimeOther: coreOther,
        ),
      );
      await tester.pumpWidget(
        TestApp(
          wrapInProviderScope: true,
          child: MemoryDetailSheet(
            initial: snapshot,
            memoryReader: () async => snapshot,
          ),
        ),
      );
      await tester.pump();

      // Core section header keeps RSS, while heapIdle share uses runtimeTotal
      // (64 / 68 = 94.1%) instead of exceeding 100% against RSS.
      expect(find.text(coreRss.traffic.show), findsOneWidget);
      expect(find.text('94.1%'), findsOneWidget);
      for (final widget in tester.widgetList<Text>(find.byType(Text))) {
        final text = widget.data;
        if (text != null && text.endsWith('%')) {
          final value = double.parse(text.substring(0, text.length - 1));
          expect(value, lessThanOrEqualTo(100.0));
        }
      }
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );
}
