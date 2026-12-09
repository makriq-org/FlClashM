import 'dart:async';
import 'dart:convert';

import 'package:flclashx/database/database.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/product/backend/backend_client.dart';
import 'package:flclashx/providers/providers.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';

Map<String, dynamic> copy(Map<String, dynamic> value) =>
    Map<String, dynamic>.from(jsonDecode(jsonEncode(value)) as Map);

class AuthoringHost {
  int revision = 1;
  int profileRevision = 1;
  bool conflict = false;
  bool failCleanup = false;
  bool failSnapshot = false;
  String instance = 'go';
  int sequence = 1;
  final blobs = <String, List<int>>{};
  List<dynamic> deletedProfileIds = [];
  Map<String, dynamic> settings = {};
  Future<void> Function()? beforeAuthoringSnapshot;
  Future<void> Function()? beforeAuthoringReplace;
  Future<void> Function()? beforeSettingsWrite;
  final methods = <String>[];
  Map<String, dynamic> collections = {
    for (final name in [
      'scripts',
      'rules',
      'disabledRules',
      'proxyGroups',
      'clashProviders',
      'customProxies',
      'proxyDialers',
      'proxyChains',
      'iconRecords',
      'iconSets',
    ])
      name: <dynamic>[],
  };
  List<Map<String, dynamic>> profiles = [
    const Profile(
      id: 'opaque/профиль:01',
      label: 'Before',
      autoUpdateDuration: Duration.zero,
    ).toJson(),
  ];
  Future<Map<String, dynamic>> invoke(Map<String, dynamic> request) async {
    final method = request['method'] as String;
    methods.add(method);
    dynamic result;
    switch (method) {
      case 'snapshot':
        result = {
          'seq': sequence,
          'runtime': {'instanceId': instance, 'appliedGeneration': 0},
          'catalog': {
            'revision': revision,
            'profiles': [
              for (final p in profiles)
                {'metadata': p, 'revision': profileRevision},
            ],
            'authoring': collections,
            'settings': settings,
          },
        };
      case 'runtime.view':
        result = {};
      case 'authoring.snapshot':
        await beforeAuthoringSnapshot?.call();
        if (failSnapshot) throw StateError('Snapshot unavailable');
        result = {
          'revision': revision,
          'profiles': profiles,
          'collections': collections,
        };
      case 'settings.patch':
        await beforeSettingsWrite?.call();
        final patch = Map<String, dynamic>.from(
          (request['params'] as Map)['patch'] as Map,
        );
        settings.addAll(patch);
        sequence++;
        result = {'status': 'succeeded', 'revision': ++revision};
      case 'profile.select':
        await beforeSettingsWrite?.call();
        settings['currentProfileId'] =
            (request['params'] as Map)['profileId'];
        sequence++;
        result = {'status': 'succeeded', 'revision': ++revision};
      case 'authoring.replace':
        await beforeAuthoringReplace?.call();
        final params = request['params'] as Map;
        if (conflict || params['expectedRevision'] != revision) {
          return {
            'apiVersion': 1,
            'error': {
              'code': 'conflict',
              'message': 'profile revision changed',
            },
          };
        }
        collections = copy(
          Map<String, dynamic>.from(
            (params['token'] == null
                    ? params['collections']
                    : jsonDecode(utf8.decode(blobs[params['token']]!)))
                as Map,
          ),
        );
        deletedProfileIds = List<dynamic>.from(
          params['deletedProfileIds'] as List,
        );
        profiles = [
          for (final p in params['profiles'] as List)
            Map<String, dynamic>.from(p as Map),
        ];
        sequence++;
        revision++;
        profileRevision = revision;
        result = {'status': 'succeeded', 'revision': revision};
      case 'blob.create':
        blobs['transfer'] = [];
        result = {'token': 'transfer'};
      case 'blob.append':
        final params = request['params'] as Map;
        blobs[params['token']]!.addAll(base64Decode(params['data'] as String));
        result = true;
      case 'blob.delete':
        if (failCleanup) throw StateError('Cleanup unavailable');
        blobs.remove((request['params'] as Map)['token']);
        result = true;
      default:
        throw StateError('Unexpected method $method');
    }
    return {'apiVersion': 1, 'result': jsonDecode(jsonEncode(result))};
  }
}

void main() {
  test('CAS failure rolls back profile metadata and all authoring drafts', () async {
    final host = AuthoringHost();
    final client = BackendClient(
      transport: host.invoke,
      events: const Stream.empty(),
    );
    final db = Database.backend(client);
    addTearDown(db.close);
    await client.attach();
    await db.refreshFromGo();
    final before = await db.profilesDao.query().get();
    host.conflict = true;
    await expectLater(
      db.transaction(() async {
        await db.profiles.put(
          before.single.copyWith(label: 'Draft'),
        );
        await db.scripts.put(
          Script(
            id: 7,
            label: 'Draft script',
            lastUpdateTime: DateTime.utc(2026),
            source: 'function main(c){return c;}',
          ),
        );
      }),
      throwsA(
        isA<BackendException>().having(
          (e) => e.isRevisionConflict,
          'conflict',
          isTrue,
        ),
      ),
    );
    expect((await db.profilesDao.query().get()).single.label, 'Before');
    expect(await db.scriptsDao.query().get(), isEmpty);
    expect(host.profiles.single['label'], 'Before');
    expect(host.collections['scripts'], isEmpty);
    expect(
      host.methods.where((m) => m == 'profile.put' || m == 'profile.delete'),
      isEmpty,
    );
    // An independent Go write replaces the complete projection, preserving IDs.
    host.conflict = false;
    host.revision++;
    host.profiles.single['label'] = 'From Go';
    await client.refresh();
    await db.refreshFromGo();
    final recovered = (await db.profilesDao.query().get()).single;
    expect(recovered.label, 'From Go');
    expect(recovered.id, 'opaque/профиль:01');
    await client.detach();
  });
  test('authored proxy chains survive the projection round trip', () async {
    final host = AuthoringHost();
    final owner = host.profiles.single['id'] as String;
    host.collections['proxyChains'] = [
      {
        'id': 7,
        'profileId': owner,
        'name': 'Chain',
        'hops': ['Entry', 'Exit'],
        'enabled': true,
      },
    ];
    final client = BackendClient(
      transport: host.invoke,
      events: const Stream.empty(),
    );
    final db = Database.backend(client);
    addTearDown(db.close);
    addTearDown(client.detach);
    await client.attach();
    await db.refreshFromGo();
    final chain = (await db.proxyChainsDao.query(owner).get()).single;
    expect(chain.name, 'Chain');
    expect(chain.hops, ['Entry', 'Exit']);

    await db.proxyChainsDao.put(
      chain.copyWith(name: 'Renamed', enabled: false),
      owner,
    );
    expect((host.collections['proxyChains'] as List).single, {
      'id': 7,
      'profileId': owner,
      'name': 'Renamed',
      'hops': ['Entry', 'Exit'],
      'enabled': false,
    });
  });

  test(
    'successful form commit reads back the authoritative Go snapshot',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      await client.attach();
      await db.refreshFromGo();
      final profile = (await db.profilesDao.query().get()).single;
      await db.transaction(() async {
        await db.profiles.put(profile.copyWith(label: 'Saved'));
        await db.scripts.put(
          Script(
            id: 7,
            label: 'Script',
            lastUpdateTime: DateTime.utc(2026),
            source: 'function main(c){return c;}',
          ),
        );
      });
      expect(host.revision, 2);
      expect(host.profiles.single['label'], 'Saved');
      expect((await db.profilesDao.query().get()).single.label, 'Saved');
      expect(
        (await db.scriptsDao.query().get()).single.source,
        'function main(c){return c;}',
      );
      expect(host.methods.where((m) => m == 'authoring.replace'), hasLength(1));
      expect(host.methods.last, 'authoring.snapshot');
      await client.detach();
    },
  );
  test(
    'rule scopes survive read-write-read and profile deletion cascades',
    () async {
      final host = AuthoringHost();
      final owner = host.profiles.single['id'] as String;
      host.profiles.add(
        const Profile(
          id: 'other',
          label: 'Other',
          autoUpdateDuration: Duration.zero,
        ).toJson(),
      );
      host.collections['rules'] = [
        {
          ...const Rule(id: 1, content: 'global.test').toJson(),
          'profileId': null,
        },
        {
          ...const Rule(id: 2, content: 'local.test').toJson(),
          'profileId': owner,
        },
        {
          ...const Rule(id: 3, content: 'other.test').toJson(),
          'profileId': 'other',
        },
      ];
      host.collections['disabledRules'] = [
        {'profileId': owner, 'ruleId': 1},
        {'profileId': owner, 'ruleId': 2},
      ];
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();
      expect((await db.rulesDao.queryGlobalRules().get()).map((r) => r.id), [
        1,
      ]);
      expect(
        (await db.rulesDao.queryProfileRules(owner).get()).single.profileId,
        owner,
      );
      expect((await db.rulesDao.queryProfileRules('other').get()).single.id, 3);

      // An unrelated edit must serialize every rule with its original scope.
      final profile = (await db.profilesDao.query().get()).first;
      await db.profiles.put(profile.copyWith(label: 'Saved'));
      expect(
        (host.collections['rules'] as List).map((r) => (r as Map)['profileId']),
        [null, owner, 'other'],
      );
      await db.refreshFromGo();
      expect((await db.rulesDao.queryGlobalRules().get()).single.id, 1);
      expect((await db.rulesDao.queryProfileRules(owner).get()).single.id, 2);
      expect(await db.rulesDao.queryDisabledRuleIds(owner).get(), [1, 2]);

      await db.deleteProfile(owner);
      expect(host.deletedProfileIds, [owner]);
      expect((host.collections['rules'] as List).map((r) => (r as Map)['id']), [
        1,
        3,
      ]);
      expect(host.collections['disabledRules'], isEmpty);
      await db.refreshFromGo();
      expect(await db.rulesDao.queryProfileRules(owner).get(), isEmpty);
      expect((await db.rulesDao.queryGlobalRules().get()).single.id, 1);
      expect((await db.rulesDao.queryProfileRules('other').get()).single.id, 3);
    },
  );

  test(
    'runtime notifications skip SQL until catalog or source changes',
    () async {
      final host = AuthoringHost()..revision = 0;
      final events = StreamController<Map<String, dynamic>>.broadcast(
        sync: true,
      );
      final reconnects = StreamController<void>.broadcast(sync: true);
      final client = BackendClient(
        transport: host.invoke,
        events: events.stream,
        reconnects: reconnects.stream,
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      addTearDown(events.close);
      addTearDown(reconnects.close);
      await client.attach();
      var tail = Future<void>.value();
      final subscription = client.changes.listen((_) {
        tail = tail.then((_) => db.refreshFromGo(ifChanged: true));
      });
      addTearDown(subscription.cancel);
      int reads() =>
          host.methods.where((m) => m == 'authoring.snapshot').length;
      await db.refreshFromGo(ifChanged: true);
      final initialRebuilds = db.projectionRebuildCount;
      expect(
        reads(),
        1,
      ); // Revision zero still needs the full startup snapshot.
      for (var i = 0; i < 12; i++) {
        events.add({
          'apiVersion': 1,
          'seq': ++host.sequence,
          'runtime': {'instanceId': host.instance, 'appliedGeneration': 0},
          'catalogRevision': host.revision,
        });
      }
      await tail;
      await client.refresh();
      await tail;
      expect(reads(), 1);
      expect(db.projectionRebuildCount, initialRebuilds);

      host.revision++;
      host.sequence++;
      host.profiles.single['label'] = 'Catalog changed';
      await client.refresh();
      await tail;
      expect(reads(), 2);
      expect(
        (await db.profilesDao.query().get()).single.label,
        'Catalog changed',
      );

      // A reconnect can replace storage without changing the visible revision.
      host.profiles.single['label'] = 'Reconnected';
      final reconnected = client.changes.first;
      reconnects.add(null);
      await reconnected;
      await tail;
      expect(reads(), 3);
      expect((await db.profilesDao.query().get()).single.label, 'Reconnected');
      host
        ..instance = 'new-go'
        ..sequence = 0;
      host.profiles.single['label'] = 'Restarted';
      await client.refresh();
      await tail;
      expect(reads(), 4);
      expect((await db.profilesDao.query().get()).single.label, 'Restarted');
    },
  );

  test('direct read-backs share cursor and CAS conflicts cannot mark drafts current', () async {
    final host = AuthoringHost();
    final client = BackendClient(
      transport: host.invoke,
      events: const Stream.empty(),
    );
    final db = Database.backend(client);
    addTearDown(db.close);
    addTearDown(client.detach);
    await client.attach();
    await db.refreshFromGo();
    int reads() => host.methods.where((m) => m == 'authoring.snapshot').length;
    host.revision++;
    host.sequence++;
    host.profiles.single['label'] = 'Independent write';
    await db.refreshFromGo(); // Authoring read arrives before client catalog.
    await client.refresh();
    await db.refreshFromGo(ifChanged: true);
    expect(reads(), 2);
    final profile = (await db.profilesDao.query().get()).single;
    await db.profiles.put(profile.copyWith(label: 'Own write'));
    expect(reads(), 3);
    await db.refreshFromGo(ifChanged: true);
    expect(reads(), 3);
    expect((await db.profilesDao.query().get()).single.label, 'Own write');

    host.revision++;
    host.sequence++;
    host.profiles.single['label'] = 'Racing write';
    await expectLater(
      db.profiles.put(profile.copyWith(label: 'Stale draft')),
      throwsA(
        isA<BackendException>().having(
          (e) => e.isRevisionConflict,
          'conflict',
          isTrue,
        ),
      ),
    );
    await db.refreshFromGo(ifChanged: true);
    expect(reads(), 4);
    expect((await db.profilesDao.query().get()).single.label, 'Racing write');
  });

  test(
    'failed snapshots and resets during a read invalidate revision equality',
    () async {
      final host = AuthoringHost();
      final reconnects = StreamController<void>.broadcast(sync: true);
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
        reconnects: reconnects.stream,
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      addTearDown(reconnects.close);
      await client.attach();
      await db.refreshFromGo();
      host.failSnapshot = true;
      await expectLater(db.refreshFromGo(), throwsA(isA<BackendException>()));
      host.failSnapshot = false;
      host.profiles.single['label'] = 'Retry';
      await db.refreshFromGo(ifChanged: true);
      expect((await db.profilesDao.query().get()).single.label, 'Retry');

      host.beforeAuthoringSnapshot = () async {
        host.beforeAuthoringSnapshot = null;
        final reconnected = client.changes.first;
        reconnects.add(null);
        await reconnected;
      };
      await db.refreshFromGo();
      host.profiles.single['label'] = 'After reset';
      await db.refreshFromGo(ifChanged: true);
      expect((await db.profilesDao.query().get()).single.label, 'After reset');
    },
  );

  test(
    'upload cleanup failure preserves committed read-back and CAS error',
    () async {
      final host = AuthoringHost()..failCleanup = true;
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();
      final script = Script(
        id: 7,
        label: 'Large',
        lastUpdateTime: DateTime.utc(2026),
        source: 'x' * (129 * 1024),
      );
      await db.scripts.put(script);
      expect(host.revision, 2);
      expect((await db.scriptsDao.query().get()).single.source, script.source);
      expect(db.authoringRevision, 2);
      host.conflict = true;
      await expectLater(
        db.scripts.put(script.copyWith(label: 'Rejected')),
        throwsA(
          isA<BackendException>().having(
            (e) => e.isRevisionConflict,
            'conflict',
            isTrue,
          ),
        ),
      );
      expect((await db.scriptsDao.query().get()).single.label, 'Large');
      expect(host.methods.where((m) => m == 'blob.delete'), hasLength(2));
    },
  );

  test(
    'concurrent settings/selection writes and authoring.replace never conflict',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();
      final profile = (await db.profilesDao.query().get()).single;

      // Case 1: profile.select starts first and advances catalog revision while
      // an authoring write is already queued from the previous revision.
      final selectEntered = Completer<void>();
      final releaseSelect = Completer<void>();
      host.beforeSettingsWrite = () async {
        selectEntered.complete();
        await releaseSelect.future;
      };
      final selectTask = client.command('profile.select', {
        'profileId': profile.id,
      });
      await selectEntered.future;
      final putTask = db.profiles.put(
        profile.copyWith(label: 'Renamed During Select'),
      );
      releaseSelect.complete();
      await Future.wait([selectTask, putTask]);

      expect(host.settings['currentProfileId'], profile.id);
      expect(host.profiles.single['label'], 'Renamed During Select');
      expect(host.revision, 3);
      expect(db.authoringRevision, 3);

      // Case 2: authoring.replace starts first while settings.patch arrives
      // concurrently.
      host.beforeSettingsWrite = null;
      final replaceEntered = Completer<void>();
      final releaseReplace = Completer<void>();
      host.beforeAuthoringReplace = () async {
        replaceEntered.complete();
        await releaseReplace.future;
      };
      final secondPut = db.profiles.put(
        profile.copyWith(label: 'Renamed Before Patch'),
      );
      await replaceEntered.future;
      final patchTask = client.command('settings.patch', {
        'patch': {
          'appSetting': {'hidden': true},
        },
      });
      releaseReplace.complete();
      await Future.wait([secondPut, patchTask]);

      expect(host.profiles.single['label'], 'Renamed Before Patch');
      expect(host.settings['appSetting'], {'hidden': true});
      expect(host.revision, 5);
    },
  );

  test(
    'real profile or authoring change after refresh still triggers CAS conflict',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();
      final profile = (await db.profilesDao.query().get()).single;

      // Simulate an external authoring mutation followed by a client snapshot
      // refresh without refreshing the Drift projection.
      host.collections['rules'] = [
        {
          ...const Rule(id: 9, content: 'external.test').toJson(),
          'profileId': null,
        },
      ];
      host.revision++;
      host.sequence++;
      await client.refresh();

      await expectLater(
        db.profiles.put(profile.copyWith(label: 'Stale Write')),
        throwsA(
          isA<BackendException>().having(
            (e) => e.isRevisionConflict,
            'conflict',
            isTrue,
          ),
        ),
      );
      expect(host.profiles.single['label'], 'Before');
    },
  );

  test(
    'putProfile waits for profile write before selecting and skips no-op writes',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      final previousDb = database;
      database = db;
      addTearDown(() async {
        database = previousDb;
        await db.close();
        await client.detach();
      });
      await client.attach();
      await db.refreshFromGo();

      final container = ProviderContainer();
      addTearDown(container.dispose);
      final profilesSub = container.listen(profilesProvider, (_, _) {});
      addTearDown(profilesSub.close);
      final selected = Completer<String>();
      final selectedSub = container.listen(currentProfileIdProvider, (_, next) {
        if (next != null && !selected.isCompleted) {
          selected.complete(next);
        }
      });
      addTearDown(selectedSub.close);
      await Future<void>.delayed(Duration.zero);

      final existing = container.read(profilesProvider).single;
      expect(
        await container.read(profilesProvider.notifier).putAsync(existing),
        isTrue,
      );
      expect(host.methods.where((m) => m == 'authoring.replace'), isEmpty);

      final replaceEntered = Completer<void>();
      final releaseReplace = Completer<void>();
      host.beforeAuthoringReplace = () async {
        replaceEntered.complete();
        await releaseReplace.future;
      };
      container
          .read(profilesActionProvider.notifier)
          .putProfile(existing.copyWith(label: 'Updated First'));
      await replaceEntered.future;
      // Selection must not happen before the profile write finishes.
      expect(container.read(currentProfileIdProvider), isNull);

      releaseReplace.complete();
      expect(await selected.future, existing.id);
      expect(container.read(currentProfileIdProvider), existing.id);
      expect(host.profiles.single['label'], 'Updated First');
    },
  );

  test(
    'concurrent transactions serialize without losing earlier writes',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();

      final firstEntered = Completer<void>();
      final releaseFirst = Completer<void>();
      var replaceCalls = 0;
      host.beforeAuthoringReplace = () async {
        replaceCalls++;
        if (replaceCalls == 1) {
          firstEntered.complete();
          await releaseFirst.future;
        }
      };

      final firstWrite = db.scripts.put(
        Script(
          id: 11,
          label: 'First Script',
          lastUpdateTime: DateTime.utc(2026),
          source: 'function main(c){return c;}',
        ),
      );
      await firstEntered.future;

      final secondWrite = db.iconRecordsDao.put('https://example.com/icon.png');
      releaseFirst.complete();
      await Future.wait([firstWrite, secondWrite]);

      expect(host.revision, 3);
      expect(db.authoringRevision, 3);
      expect((await db.scriptsDao.query().get()).map((s) => s.id), [11]);
      expect(
        (await db.iconRecordsDao.query('example.com')).map((r) => r.url),
        ['https://example.com/icon.png'],
      );
      expect((host.collections['scripts'] as List), hasLength(1));
      expect((host.collections['iconRecords'] as List), hasLength(1));
    },
  );

  test(
    'concurrent refreshFromGo cannot clobber a newer committed write',
    () async {
      final host = AuthoringHost();
      final client = BackendClient(
        transport: host.invoke,
        events: const Stream.empty(),
      );
      final db = Database.backend(client);
      addTearDown(db.close);
      addTearDown(client.detach);
      await client.attach();
      await db.refreshFromGo();

      final snapshotEntered = Completer<void>();
      final releaseSnapshot = Completer<void>();
      host.beforeAuthoringSnapshot = () async {
        host.beforeAuthoringSnapshot = null;
        snapshotEntered.complete();
        await releaseSnapshot.future;
      };

      final refreshTask = db.refreshFromGo();
      await snapshotEntered.future;

      final profile = (await db.profilesDao.query().get()).single;
      final writeTask = db.profiles.put(profile.copyWith(label: 'Committed'));
      releaseSnapshot.complete();
      await Future.wait([refreshTask, writeTask]);

      expect((await db.profilesDao.query().get()).single.label, 'Committed');
      expect(host.profiles.single['label'], 'Committed');
    },
  );

  test(
    'nested transactions on separate Database instances stay isolated',
    () async {
      final db1 = Database.memory();
      final db2 = Database.memory();
      addTearDown(db1.close);
      addTearDown(db2.close);

      await db1.transaction(() async {
        await db1.profiles.put(
          const Profile(
            id: 'p1',
            label: 'One',
            autoUpdateDuration: Duration.zero,
          ),
        );
        await db2.profiles.put(
          const Profile(
            id: 'p2',
            label: 'Two',
            autoUpdateDuration: Duration.zero,
          ),
        );
      });

      expect((await db1.profilesDao.query().get()).map((p) => p.id), ['p1']);
      expect((await db2.profilesDao.query().get()).map((p) => p.id), ['p2']);
    },
  );

  test('ProjectionQuery.watch delivers updates emitted right after listen', () async {
    final db = Database.memory();
    addTearDown(db.close);

    final emissions = <List<String>>[];
    final sub = db.profilesDao.ids().watch().listen(emissions.add);
    addTearDown(sub.cancel);

    await db.profiles.put(
      const Profile(
        id: 'live-1',
        label: 'Live',
        autoUpdateDuration: Duration.zero,
      ),
    );
    await Future<void>.delayed(Duration.zero);

    expect(emissions.first, isEmpty);
    expect(emissions.last, ['live-1']);
  });
}
