import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('applied isolation parsing keeps mode, source and status apart', () {
    final applied = AppliedAppIsolation.parse(
      '{"appIsolation":{"mode":"strict","source":"profile","profileId":"profile-a",'
      '"status":"applied","detail":""}}',
    );
    expect(applied?.mode, AppIsolationMode.strict);
    expect(applied?.source, 'profile');
    expect(applied?.profileId, 'profile-a');
    expect(applied?.status, 'applied');
    expect(AppliedAppIsolation.parse('{"enable":true}'), isNull);
    expect(AppliedAppIsolation.parse(''), isNull);
    expect(AppliedAppIsolation.parse('not json'), isNull);
  });

  test('the setting is a managed clash key for the network page', () {
    expect(managedClashKeysOf(['tun.app-isolation']), {
      'clash.tun.app-isolation',
    });
    expect(networkPageKeys, contains('clash.tun.app-isolation'));
  });

  test('Tun omits unset app-isolation and never leaks it to coreJson', () {
    final empty = Tun.fromJson(const {});
    expect(empty.appIsolation, isNull);
    expect(empty.toJson().containsKey('app-isolation'), isFalse);

    final strict = Tun.fromJson({'app-isolation': 'strict'});
    expect(strict.appIsolation, AppIsolationMode.strict);
    expect(strict.toJson()['app-isolation'], 'strict');
    expect(strict.coreJson.containsKey('app-isolation'), isFalse);

    expect(Tun.fromJson({'app-isolation': 'nonsense'}).appIsolation, isNull);
  });
}
