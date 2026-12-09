import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:flclashx/common/common.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/product/backend/backend.dart';
import 'package:flutter/foundation.dart' show visibleForTesting;

part 'daos.dart';

/// Cached icon access entry persisted in the Go authoring catalog.
final class IconRecord {
  const IconRecord({required this.url, required this.lastAccessed});

  factory IconRecord.fromJson(Map<String, dynamic> json) => IconRecord(
    url: json['url'] as String,
    lastAccessed: (json['lastAccessed'] as num).toInt(),
  );

  final String url;
  final int lastAccessed;

  Map<String, dynamic> toJson() => {'url': url, 'lastAccessed': lastAccessed};

  @override
  bool operator ==(Object other) =>
      other is IconRecord &&
      other.url == url &&
      other.lastAccessed == lastAccessed;

  @override
  int get hashCode => Object.hash(url, lastAccessed);
}

/// Reactive read handle backed by the in-memory Go catalog projection.
class ProjectionQuery<T> {
  const ProjectionQuery(this._read, this._changes);

  final List<T> Function() _read;
  final Stream<void> _changes;

  Future<List<T>> get() async => _read();

  Stream<List<T>> watch() {
    late StreamController<List<T>> controller;
    StreamSubscription<void>? sub;
    controller = StreamController<List<T>>(
      onListen: () {
        sub = _changes.listen(
          (_) {
            if (!controller.isClosed) {
              controller.add(_read());
            }
          },
          onDone: () {
            if (!controller.isClosed) {
              unawaited(controller.close());
            }
          },
        );
        controller.add(_read());
      },
      onCancel: () => sub?.cancel(),
    );
    return controller.stream;
  }

  Future<T?> getSingleOrNull() async {
    final rows = _read();
    return rows.isEmpty ? null : rows.first;
  }

  Future<T> getSingle() async {
    final rows = _read();
    if (rows.isEmpty) {
      throw StateError('Projection query returned no rows');
    }
    return rows.first;
  }

  Stream<T> watchSingle() {
    late StreamController<T> controller;
    StreamSubscription<void>? sub;
    controller = StreamController<T>(
      onListen: () {
        sub = _changes.listen(
          (_) {
            if (controller.isClosed) return;
            final rows = _read();
            if (rows.isNotEmpty) {
              controller.add(rows.first);
            }
          },
          onDone: () {
            if (!controller.isClosed) {
              unawaited(controller.close());
            }
          },
        );
        final rows = _read();
        if (rows.isEmpty) {
          controller.addError(StateError('Projection query returned no rows'));
        } else {
          controller.add(rows.first);
        }
      },
      onCancel: () => sub?.cancel(),
    );
    return controller.stream;
  }

  ProjectionQuery<R> map<R>(R Function(T item) convert) =>
      ProjectionQuery<R>(() => _read().map(convert).toList(), _changes);
}

class _CatalogState {
  _CatalogState({
    Map<String, Profile>? profiles,
    Map<int, Script>? scripts,
    Map<int, Rule>? rules,
    Map<(String, int), DisabledRule>? disabledRules,
    Map<int, ProxyGroup>? proxyGroups,
    Map<int, ProxyChain>? proxyChains,
    Map<int, ClashProvider>? clashProviders,
    Map<int, CustomProxy>? customProxies,
    Map<(String, int), ProxyDialer>? proxyDialers,
    Map<int, IconSet>? iconSets,
    Map<String, IconRecord>? iconRecords,
  }) : profiles = profiles ?? <String, Profile>{},
       scripts = scripts ?? <int, Script>{},
       rules = rules ?? <int, Rule>{},
       disabledRules = disabledRules ?? <(String, int), DisabledRule>{},
       proxyGroups = proxyGroups ?? <int, ProxyGroup>{},
       proxyChains = proxyChains ?? <int, ProxyChain>{},
       clashProviders = clashProviders ?? <int, ClashProvider>{},
       customProxies = customProxies ?? <int, CustomProxy>{},
       proxyDialers = proxyDialers ?? <(String, int), ProxyDialer>{},
       iconSets = iconSets ?? <int, IconSet>{},
       iconRecords = iconRecords ?? <String, IconRecord>{};

  final Map<String, Profile> profiles;
  final Map<int, Script> scripts;
  final Map<int, Rule> rules;
  final Map<(String, int), DisabledRule> disabledRules;
  final Map<int, ProxyGroup> proxyGroups;
  final Map<int, ProxyChain> proxyChains;
  final Map<int, ClashProvider> clashProviders;
  final Map<int, CustomProxy> customProxies;
  final Map<(String, int), ProxyDialer> proxyDialers;
  final Map<int, IconSet> iconSets;
  final Map<String, IconRecord> iconRecords;

  _CatalogState clone() => _CatalogState(
    profiles: Map<String, Profile>.of(profiles),
    scripts: Map<int, Script>.of(scripts),
    rules: Map<int, Rule>.of(rules),
    disabledRules: Map<(String, int), DisabledRule>.of(disabledRules),
    proxyGroups: Map<int, ProxyGroup>.of(proxyGroups),
    proxyChains: Map<int, ProxyChain>.of(proxyChains),
    clashProviders: Map<int, ClashProvider>.of(clashProviders),
    customProxies: Map<int, CustomProxy>.of(customProxies),
    proxyDialers: Map<(String, int), ProxyDialer>.of(proxyDialers),
    iconSets: Map<int, IconSet>.of(iconSets),
    iconRecords: Map<String, IconRecord>.of(iconRecords),
  );
}

class _TransactionContext {
  _TransactionContext(this.draft);

  final _CatalogState draft;
  bool dirty = false;
}

/// Pure-Dart in-memory projection of the Go authoring catalog.
///
/// Go is the sole durable authoring store. Every mutation runs against a
/// cloned draft, commits via `authoring.replace` CAS in Go, and rolls back
/// cleanly on conflict or failure.
class Database {
  factory Database() => Database.backend(backendClient);

  factory Database.backend(BackendClient client) => Database._(client);

  @visibleForTesting
  factory Database.memory() => Database._(null);

  Database._(this.client);

  final BackendClient? client;
  final _txZoneKey = Object();
  final _changes = StreamController<void>.broadcast();
  Future<void> _serialQueue = Future<void>.value();
  _CatalogState _state = _CatalogState();
  List<String> projectedProfileIds = [];
  int authoringRevision = 0;
  int? _projectedSourceRevision;
  int? _projectedCatalogRevision;
  int _rebuildCount = 0;
  bool _closed = false;

  @visibleForTesting
  int get projectionRebuildCount => _rebuildCount;

  Stream<void> get _changeStream => _changes.stream;

  _CatalogState get _current => _activeTx?.draft ?? _state;

  _TransactionContext? get _activeTx {
    final tx = Zone.current[_txZoneKey];
    return tx is _TransactionContext ? tx : null;
  }

  late final ProfilesDao profilesDao = ProfilesDao._(this);
  late final ScriptsDao scriptsDao = ScriptsDao._(this);
  late final RulesDao rulesDao = RulesDao._(this);
  late final ProxyGroupsDao proxyGroupsDao = ProxyGroupsDao._(this);
  late final ProxyChainsDao proxyChainsDao = ProxyChainsDao._(this);
  late final ClashProvidersDao clashProvidersDao = ClashProvidersDao._(this);
  late final CustomProxiesDao customProxiesDao = CustomProxiesDao._(this);
  late final ProxyDialersDao proxyDialersDao = ProxyDialersDao._(this);
  late final IconRecordsDao iconRecordsDao = IconRecordsDao._(this);
  late final IconSetsDao iconSetsDao = IconSetsDao._(this);

  late final ProfilesTable profiles = ProfilesTable._(this);
  late final ScriptsTable scripts = ScriptsTable._(this);
  late final ClashProvidersTable clashProviders = ClashProvidersTable._(this);
  late final IconSetsTable iconSets = IconSetsTable._(this);
  late final ProxyGroupsTable proxyGroups = ProxyGroupsTable._(this);
  late final CustomProxiesTable customProxies = CustomProxiesTable._(this);

  Future<T> _serialized<T>(Future<T> Function() action) {
    final completer = Completer<T>();
    final next = _serialQueue.then((_) async {
      try {
        completer.complete(await action());
      } catch (error, stackTrace) {
        completer.completeError(error, stackTrace);
      }
    });
    _serialQueue = next.then<void>((_) {}, onError: (Object _) {});
    return completer.future;
  }

  Future<T> transaction<T>(Future<T> Function() action) {
    if (_activeTx != null) {
      return action();
    }
    return _serialized(() async {
      final tx = _TransactionContext(_state.clone());
      final result = await runZoned(action, zoneValues: {_txZoneKey: tx});
      if (tx.dirty) {
        await _commitDraft(tx.draft);
      }
      return result;
    });
  }

  Future<void> batch(FutureOr<void> Function(DatabaseBatch b) action) =>
      transaction(() async {
        await action(DatabaseBatch._(this));
      });

  Future<void> _mutate(void Function(_CatalogState store) change) {
    final active = _activeTx;
    if (active != null) {
      change(active.draft);
      active.dirty = true;
      return Future<void>.value();
    }
    return transaction(() async {
      final tx = _activeTx!;
      change(tx.draft);
      tx.dirty = true;
    });
  }

  Future<void> _commitDraft(_CatalogState draft) async {
    final backend = client;
    if (backend == null) {
      _state = draft;
      _notify();
      return;
    }
    final nextProfiles = [
      for (final p in draft.profiles.values) p.toJson(),
    ];
    final collections = <String, dynamic>{
      'scripts': [for (final s in draft.scripts.values) s.toJson()],
      // Rule JSON is also used in mihomo configs, where scope is excluded.
      'rules': [
        for (final r in draft.rules.values)
          {...r.toJson(), 'profileId': r.profileId},
      ],
      'disabledRules': [for (final d in draft.disabledRules.values) d.toJson()],
      'proxyGroups': [for (final g in draft.proxyGroups.values) g.toJson()],
      'proxyChains': [for (final c in draft.proxyChains.values) c.toJson()],
      'clashProviders': [
        for (final p in draft.clashProviders.values) p.toJson(),
      ],
      'customProxies': [for (final p in draft.customProxies.values) p.toJson()],
      'proxyDialers': [for (final d in draft.proxyDialers.values) d.toJson()],
      'iconRecords': [for (final r in draft.iconRecords.values) r.toJson()],
      'iconSets': [for (final s in draft.iconSets.values) s.toJson()],
    };
    final ids = draft.profiles.keys.toSet();
    final encoded = utf8.encode(json.encode(collections));
    await backend.runCatalogWrite(() async {
      String? token;
      if (encoded.length > 128 * 1024) {
        token = await backend.upload(Uint8List.fromList(encoded));
      }
      late Map<String, dynamic> receipt;
      try {
        receipt = await backend.command(BackendApiMethod.authoringReplace, {
          'expectedRevision': backend.resolveAuthoringRevision(
            authoringRevision,
          ),
          if (token == null) 'collections': collections else 'token': token,
          'profiles': nextProfiles,
          'deletedProfileIds': [
            for (final id in projectedProfileIds)
              if (!ids.contains(id)) id,
          ],
        });
      } finally {
        if (token != null) {
          await backend.discardBlob(token);
        }
      }
      authoringRevision = (receipt['revision'] as num).toInt();
      projectedProfileIds = ids.toList();
    });
    _state = draft;
    _notify();
    await _refreshFromGoUnlocked();
  }

  /// Explicit reads always rebuild; runtime notifications reuse the last
  /// committed projection when neither source nor catalog revision moved.
  Future<void> refreshFromGo({bool ifChanged = false}) {
    if (_activeTx != null) {
      return _refreshFromGoUnlocked(ifChanged: ifChanged);
    }
    return _serialized(() => _refreshFromGoUnlocked(ifChanged: ifChanged));
  }

  Future<void> _refreshFromGoUnlocked({bool ifChanged = false}) async {
    final backend = client;
    if (backend == null) return;
    final sourceRevision = backend.sourceRevision;
    if (ifChanged &&
        _projectedSourceRevision == sourceRevision &&
        _projectedCatalogRevision == backend.catalogRevision) {
      return;
    }
    // Invalidate before requesting so a failed read or reconnect during the
    // request never suppresses the next refresh.
    _projectedSourceRevision = null;
    try {
      final snapshot = Map<String, dynamic>.from(
        await backend.request(BackendApiMethod.authoringSnapshot) as Map,
      );
      final collections = Map<String, dynamic>.from(
        snapshot['collections'] as Map,
      );
      final next = _CatalogState();
      final profileList = <Profile>[];
      for (final raw in snapshot['profiles'] as List) {
        final profile = Profile.fromJson(Map<String, dynamic>.from(raw as Map));
        next.profiles[profile.id] = profile;
        profileList.add(profile);
      }
      for (final raw in _rows(collections, 'scripts')) {
        final script = Script.fromJson(raw);
        next.scripts[script.id] = script;
      }
      for (final raw in _rows(collections, 'rules')) {
        final rule = Rule.fromJson(raw).copyWith(
          profileId: raw['profileId'] as String?,
        );
        next.rules[rule.id] = rule;
      }
      for (final raw in _rows(collections, 'disabledRules')) {
        final disabled = DisabledRule.fromJson(raw);
        next.disabledRules[(disabled.profileId, disabled.ruleId)] = disabled;
      }
      for (final raw in _rows(collections, 'proxyChains')) {
        final chain = ProxyChain.fromJson(raw);
        if (chain != null) {
          next.proxyChains[chain.id] = chain;
        }
      }
      for (final raw in _rows(collections, 'proxyGroups')) {
        final group = ProxyGroup.fromJson(raw);
        next.proxyGroups[group.id] = group;
      }
      for (final raw in _rows(collections, 'clashProviders')) {
        final provider = ClashProvider.fromJson(raw);
        next.clashProviders[provider.id] = provider;
      }
      for (final raw in _rows(collections, 'customProxies')) {
        final proxy = CustomProxy.fromJson(raw);
        next.customProxies[proxy.id] = proxy;
      }
      for (final raw in _rows(collections, 'proxyDialers')) {
        final dialer = ProxyDialer.fromJson(raw);
        next.proxyDialers[(dialer.profileId, dialer.proxyId)] = dialer;
      }
      for (final raw in _rows(collections, 'iconSets')) {
        final iconSet = IconSet.fromJson(raw);
        next.iconSets[iconSet.id] = iconSet;
      }
      for (final raw in _rows(collections, 'iconRecords')) {
        final record = IconRecord.fromJson(raw);
        next.iconRecords[record.url] = record;
      }
      _state = next;
      authoringRevision = (snapshot['revision'] as num).toInt();
      projectedProfileIds = profileList.map((p) => p.id).toList();
      _projectedCatalogRevision = authoringRevision;
      _projectedSourceRevision = sourceRevision;
      _rebuildCount++;
      _notify();
    } catch (_) {
      _projectedSourceRevision = null;
      rethrow;
    }
  }

  Future<void> deleteProfile(String profileId) => _mutate((store) {
    store.profiles.remove(profileId);
    final removedRuleIds = <int>{};
    store.rules.removeWhere((id, rule) {
      if (rule.profileId == profileId) {
        removedRuleIds.add(id);
        return true;
      }
      return false;
    });
    store.disabledRules.removeWhere(
      (_, item) =>
          item.profileId == profileId || removedRuleIds.contains(item.ruleId),
    );
    store.proxyGroups.removeWhere((_, item) => item.profileId == profileId);
    store.proxyChains.removeWhere((_, item) => item.profileId == profileId);
    store.proxyDialers.removeWhere((_, item) => item.profileId == profileId);
  });

  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    await _changes.close();
  }

  void _notify() {
    if (!_closed && !_changes.isClosed) {
      _changes.add(null);
    }
  }
}

class DatabaseBatch {
  const DatabaseBatch._(this._db);

  final Database _db;

  void _apply(void Function(_CatalogState store) change) {
    final tx = _db._activeTx;
    if (tx == null) {
      throw StateError('DatabaseBatch used outside an active transaction');
    }
    change(tx.draft);
    tx.dirty = true;
  }
}

Iterable<Map<String, dynamic>> _rows(
  Map<String, dynamic> collections,
  String key,
) => (collections[key] as List? ?? []).map(
  (v) => Map<String, dynamic>.from(v as Map),
);

int _compareNullableInt(int? a, int? b) {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  return a.compareTo(b);
}

int _compareNullableString(String? a, String? b) {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  return a.compareTo(b);
}

Database _database = Database();

Database get database => _database;

@visibleForTesting
set database(Database value) => _database = value;
