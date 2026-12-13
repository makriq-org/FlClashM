import 'package:flclashx/core/controller.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flclashx/views/profiles/custom/custom_proxies.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import '../helpers/test_app.dart';

class _Core extends Fake implements CoreController {
  @override
  Future<List<String>> validateProxies(
    List<Map<String, dynamic>> proxies,
  ) async => List.filled(proxies.length, '');
}

class _Catalog extends CustomProxies {
  _Catalog(this.stored);

  final CustomProxy stored;

  @override
  Stream<List<CustomProxy>> build() => Stream.value([stored]);
}

const _uuid = '11111111-1111-4111-8111-111111111111';

void main() {
  for (final (definition, rows) in [
    (
      {
        'name': 'node',
        'type': 'vmess',
        'server': 'example.org',
        'port': 443,
        'cipher': 'aes-128-gcm',
        'alterId': 0,
        'uuid': _uuid,
      },
      ['aes-128-gcm', _uuid],
    ),
    (
      {
        'name': 'node',
        'type': 'olcrtc',
        'provider': 'vkcalls',
        'room': 'room-1',
        'encryption-key': 'secret',
      },
      ['Room', 'room-1', 'Encryption key'],
    ),
  ]) {
    testWidgets('${definition['type']} editor shows its required rows', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(1200, 5000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      await tester.pumpWidget(
        TestApp(
          wrapInProviderScope: true,
          overrides: [
            currentProfileProvider.overrideWith((ref) => null),
            customProxiesProvider.overrideWith(
              () => _Catalog(CustomProxy(id: 1, definition: definition)),
            ),
            customGroupNamesProvider.overrideWith(
              (ref) => Stream.value(<String>{}),
            ),
            coreHandlerProvider.overrideWithValue(_Core()),
          ],
          child: const CustomProxiesView(),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('node'));
      await tester.pumpAndSettle();
      for (final row in rows) {
        expect(find.text(row), findsOneWidget, reason: row);
      }
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    });
  }
}
