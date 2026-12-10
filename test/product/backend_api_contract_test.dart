import 'dart:convert';
import 'dart:io';

import 'package:flclashx/product/backend/backend.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  final contract =
      jsonDecode(
            File('core/backend/service/api_v1_contract.json').readAsStringSync(),
          )
          as Map<String, dynamic>;

  test('Dart BackendApiMethod matches Go api_v1_contract.json 1:1', () {
    expect(contract['apiVersion'], BackendApiMethod.apiVersion);
    expect(
      BackendApiMethod.queries,
      Set<String>.from(contract['queries'] as List),
    );
    expect(
      BackendApiMethod.runtimeCommands,
      Set<String>.from(contract['runtimeCommands'] as List),
    );
    expect(
      BackendApiMethod.applicationCommands,
      Set<String>.from(contract['applicationCommands'] as List),
    );
  });

  test('Dart DTOs decode all Go golden payloads faithfully', () {
    final golden = contract['goldenPayloads'] as Map<String, dynamic>;

    final capabilities = BackendCapabilities.fromJson(
      Map<String, dynamic>.from(golden['capabilities'] as Map),
    );
    expect(capabilities.apiVersion, 1);
    expect(capabilities.platform, 'android');
    expect(
      capabilities.transports,
      containsAll(['byedpi', 'olcrtc', 'qwdtt', 'soar']),
    );
    expect(capabilities.toJson(), golden['capabilities']);

    final snapshot = BackendSnapshot.fromJson(
      Map<String, dynamic>.from(golden['snapshot'] as Map),
    );
    expect(snapshot.seq, 4);
    expect(snapshot.runtime.instanceId, 'inst-1');
    expect(snapshot.runtime.appliedRunning, isTrue);
    expect(snapshot.runtime.observed.state, 'running');
    expect(snapshot.catalog.revision, 3);
    expect(snapshot.catalog.profiles.single.metadata['id'], 'p1');

    final receipt = BackendReceipt.fromJson(
      Map<String, dynamic>.from(golden['receipt'] as Map),
    );
    expect(receipt.isSucceeded, isTrue);
    expect(receipt.revision, 3);
    expect(receipt.runtimeOperationId, 'rt-op-1');
    expect(receipt.blob?.token, 'blob-1');
    expect(receipt.blob?.size, 1024);
    expect(receipt.toJson(), golden['receipt']);

    final profile = BackendProfileRecord.fromJson(
      Map<String, dynamic>.from(golden['profileGet'] as Map),
    );
    expect(profile.metadata['id'], 'p1');
    expect(profile.digest, 'abc123');

    final inspect = BackendProviderInspect.fromJson(
      Map<String, dynamic>.from(golden['providerInspect'] as Map),
    );
    expect(inspect.format, 'text');
    expect(inspect.size, 256);
    expect(inspect.editable, isTrue);

    final linkSession = BackendLinkSession.fromJson(
      Map<String, dynamic>.from(golden['linkSession'] as Map),
    );
    expect(linkSession.sessionId, 'sess-1');
    expect(linkSession.link, 'https://example.com/sub');
    expect(linkSession.expiresAt.isUtc, isTrue);

    final quality = BackendIpQualityResult.fromJson(
      Map<String, dynamic>.from(golden['ipQuality'] as Map),
    );
    expect(quality.quality['ip'], '1.1.1.1');
    expect(quality.checkedAt.isUtc, isTrue);
  });

  test('typed BackendClient extension methods invoke canonical Go methods', () async {
    final golden = contract['goldenPayloads'] as Map<String, dynamic>;
    final methods = <String>[];
    final client = BackendClient(
      transport: (request) async {
        final method = request['method'] as String;
        methods.add(method);
        final result = switch (method) {
          BackendApiMethod.capabilities => golden['capabilities'],
          BackendApiMethod.providerInspect => golden['providerInspect'],
          BackendApiMethod.linkSessionStart => golden['linkSession'],
          BackendApiMethod.ipQualityGet => golden['ipQuality'],
          _ => throw StateError('unexpected $method'),
        };
        return {'apiVersion': 1, 'result': result};
      },
      events: const Stream.empty(),
    );

    final caps = await client.capabilities();
    final inspect = await client.inspectProvider(name: 'rules', type: 'rule');
    final link = await client.startLinkSession();
    final quality = await client.getIpQuality('1.1.1.1');

    expect(caps.platform, 'android');
    expect(inspect.editable, isTrue);
    expect(link.sessionId, 'sess-1');
    expect(quality.quality['country'], 'AU');
    expect(methods, [
      BackendApiMethod.capabilities,
      BackendApiMethod.providerInspect,
      BackendApiMethod.linkSessionStart,
      BackendApiMethod.ipQualityGet,
    ]);
  });
}
