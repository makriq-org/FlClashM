import 'dart:convert';

import 'package:flclashx/core/controller.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';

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
}
