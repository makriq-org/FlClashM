part of 'database.dart';

class ProfilesTable {
  const ProfilesTable._(this._db);

  final Database _db;

  Future<void> put(Profile profile) =>
      _db._mutate((store) => store.profiles[profile.id] = profile);
}

class ProfilesDao {
  const ProfilesDao._(this._db);

  final Database _db;

  ProjectionQuery<Profile> query() => ProjectionQuery(
    () {
      final list = _db._current.profiles.values.toList()
        ..sort((a, b) {
          final orderCmp = _compareNullableInt(a.order, b.order);
          return orderCmp != 0 ? orderCmp : a.id.compareTo(b.id);
        });
      return list;
    },
    _db._changeStream,
  );

  Future<void> putAll(Iterable<Profile> items) => _db._mutate((store) {
    for (final item in items) {
      store.profiles[item.id] = item;
    }
  });

  ProjectionQuery<String> ids() => ProjectionQuery(
    () => _db._current.profiles.keys.toList(),
    _db._changeStream,
  );

  ProjectionQuery<String> customIds() => ProjectionQuery(
    () => [
      for (final p in _db._current.profiles.values)
        if (p.type == ProfileType.custom) p.id,
    ],
    _db._changeStream,
  );

  Future<Profile?> get(String id) async => _db._current.profiles[id];

  ProjectionQuery<String> fileNames() => ids().map((id) => '$id.yaml');
}

class ScriptsTable {
  const ScriptsTable._(this._db);

  final Database _db;

  Future<void> put(Script script) =>
      _db._mutate((store) => store.scripts[script.id] = script);

  Future<void> removeById(int id) =>
      _db._mutate((store) => store.scripts.remove(id));
}

class ScriptsDao {
  const ScriptsDao._(this._db);

  final Database _db;

  ProjectionQuery<Script> query() => ProjectionQuery(
    () {
      final list = _db._current.scripts.values.toList()
        ..sort((a, b) {
          final orderCmp = _compareNullableInt(a.order, b.order);
          return orderCmp != 0 ? orderCmp : a.id.compareTo(b.id);
        });
      return list;
    },
    _db._changeStream,
  );

  Future<void> putAll(Iterable<Script> items) => _db._mutate((store) {
    for (final item in items) {
      store.scripts[item.id] = item;
    }
  });

  ProjectionQuery<Script> get(int scriptId) => ProjectionQuery(
    () {
      final item = _db._current.scripts[scriptId];
      return item == null ? const [] : [item];
    },
    _db._changeStream,
  );

  ProjectionQuery<int> ids() => ProjectionQuery(
    () => _db._current.scripts.keys.toList(),
    _db._changeStream,
  );

  ProjectionQuery<String> fileNames() => ids().map((id) => '$id.js');
}

class ClashProvidersTable {
  const ClashProvidersTable._(this._db);

  final Database _db;

  Future<void> put(ClashProvider provider) =>
      _db._mutate((store) => store.clashProviders[provider.id] = provider);

  Future<void> removeById(int id) =>
      _db._mutate((store) => store.clashProviders.remove(id));
}

class ClashProvidersDao {
  const ClashProvidersDao._(this._db);

  final Database _db;

  ProjectionQuery<ClashProvider> query() => ProjectionQuery(
    () {
      final list = _db._current.clashProviders.values.toList()
        ..sort((a, b) {
          final orderCmp = _compareNullableInt(a.order, b.order);
          return orderCmp != 0 ? orderCmp : a.id.compareTo(b.id);
        });
      return list;
    },
    _db._changeStream,
  );

  ProjectionQuery<String> fileNames() =>
      query().map((provider) => provider.fileName);

  Future<void> putAll(Iterable<ClashProvider> items) => _db._mutate((store) {
    for (final item in items) {
      store.clashProviders[item.id] = item;
    }
  });
}

class IconSetsTable {
  const IconSetsTable._(this._db);

  final Database _db;

  Future<void> put(IconSet iconSet) =>
      _db._mutate((store) => store.iconSets[iconSet.id] = iconSet);

  Future<void> removeById(int id) =>
      _db._mutate((store) => store.iconSets.remove(id));
}

class IconSetsDao {
  const IconSetsDao._(this._db);

  final Database _db;

  ProjectionQuery<IconSet> query() => ProjectionQuery(
    () {
      final list = _db._current.iconSets.values.toList()
        ..sort((a, b) {
          final orderCmp = _compareNullableInt(a.order, b.order);
          return orderCmp != 0 ? orderCmp : a.id.compareTo(b.id);
        });
      return list;
    },
    _db._changeStream,
  );

  Future<void> putAll(Iterable<IconSet> items) => _db._mutate((store) {
    for (final item in items) {
      store.iconSets[item.id] = item;
    }
  });
}

class IconRecordsDao {
  const IconRecordsDao._(this._db);

  final Database _db;
  static const int maxCapacity = 1000;

  Future<IconRecord?> get(String url) async {
    final existing = _db._current.iconRecords[url];
    if (existing == null) return null;
    final now = DateTime.now().millisecondsSinceEpoch;
    await _db._mutate(
      (store) =>
          store.iconRecords[url] = IconRecord(url: url, lastAccessed: now),
    );
    return existing;
  }

  Future<void> put(String url) {
    final now = DateTime.now().millisecondsSinceEpoch;
    return _db._mutate((store) {
      store.iconRecords[url] = IconRecord(url: url, lastAccessed: now);
      if (store.iconRecords.length > maxCapacity) {
        final sorted = store.iconRecords.values.toList()
          ..sort((a, b) => a.lastAccessed.compareTo(b.lastAccessed));
        final overflow = store.iconRecords.length - maxCapacity;
        for (var i = 0; i < overflow; i++) {
          store.iconRecords.remove(sorted[i].url);
        }
      }
    });
  }

  Future<void> del(String url) =>
      _db._mutate((store) => store.iconRecords.remove(url));

  Future<List<IconRecord>> query(String query) async {
    final list = [
      for (final record in _db._current.iconRecords.values)
        if (record.url.contains(query)) record,
    ]..sort((a, b) => b.lastAccessed.compareTo(a.lastAccessed));
    return list;
  }
}

class RulesDao {
  const RulesDao._(this._db);

  final Database _db;

  List<Rule> _ownedBy(String? profileId) {
    final list = [
      for (final rule in _db._current.rules.values)
        if (rule.profileId == profileId) rule,
    ]..sort((a, b) => _compareNullableString(a.order, b.order));
    return list;
  }

  ProjectionQuery<Rule> queryGlobalRules() =>
      ProjectionQuery(() => _ownedBy(null), _db._changeStream);

  ProjectionQuery<Rule> queryProfileRules(String profileId) =>
      ProjectionQuery(() => _ownedBy(profileId), _db._changeStream);

  ProjectionQuery<int> profileRulesCount(String profileId) =>
      ProjectionQuery(() => [_ownedBy(profileId).length], _db._changeStream);

  ProjectionQuery<int> queryDisabledRuleIds(String profileId) =>
      ProjectionQuery(
        () => [
          for (final item in _db._current.disabledRules.values)
            if (item.profileId == profileId) item.ruleId,
        ],
        _db._changeStream,
      );

  /// The profile's own rules come before the global ones it keeps.
  ProjectionQuery<Rule> queryAddedRules(String profileId) => ProjectionQuery(
    () {
      final disabled = {
        for (final item in _db._current.disabledRules.values)
          if (item.profileId == profileId) item.ruleId,
      };
      final list = [
        for (final rule in _db._current.rules.values)
          if ((rule.profileId == null || rule.profileId == profileId) &&
              !disabled.contains(rule.id))
            rule,
      ]..sort((a, b) {
          final aGlobal = a.profileId == null ? 1 : 0;
          final bGlobal = b.profileId == null ? 1 : 0;
          if (aGlobal != bGlobal) return aGlobal.compareTo(bGlobal);
          return _compareNullableString(a.order, b.order);
        });
      return list;
    },
    _db._changeStream,
  );

  Future<void> putRule(Rule rule, {String? profileId}) {
    final scoped = profileId == null ? rule : rule.copyWith(profileId: profileId);
    return _db._mutate((store) => store.rules[scoped.id] = scoped);
  }

  Future<void> order({required int ruleId, required String order}) =>
      _db._mutate((store) {
        final existing = store.rules[ruleId];
        if (existing != null) {
          store.rules[ruleId] = existing.copyWith(order: order);
        }
      });

  Future<void> delRules(Iterable<int> ruleIds) {
    final ids = ruleIds.toSet();
    return _db._mutate((store) {
      store.rules.removeWhere((id, _) => ids.contains(id));
      store.disabledRules.removeWhere((_, item) => ids.contains(item.ruleId));
    });
  }

  void setProfileRulesWithBatch(
    String profileId,
    DatabaseBatch b,
    Iterable<Rule> rules,
  ) {
    final list = rules.toList();
    final keys = indexing.generateNKeys(list.length);
    b._apply((store) {
      final removedRuleIds = <int>{};
      store.rules.removeWhere((id, item) {
        if (item.profileId == profileId) {
          removedRuleIds.add(id);
          return true;
        }
        return false;
      });
      final keptIds = {for (final item in list) item.id};
      store.disabledRules.removeWhere(
        (_, item) =>
            removedRuleIds.contains(item.ruleId) &&
            !keptIds.contains(item.ruleId),
      );
      for (final (index, item) in list.indexed) {
        final next = item.copyWith(profileId: profileId, order: keys[index]);
        store.rules[next.id] = next;
      }
    });
  }

  Future<void> putDisabled(String profileId, int ruleId) => _db._mutate(
    (store) => store.disabledRules[(profileId, ruleId)] = DisabledRule(
      profileId: profileId,
      ruleId: ruleId,
    ),
  );

  Future<void> delDisabled(String profileId, int ruleId) =>
      _db._mutate((store) => store.disabledRules.remove((profileId, ruleId)));

  Future<void> renameRuleTarget(
    String profileId, {
    required String oldName,
    required String newName,
  }) => _db._mutate((store) {
    for (final entry in store.rules.entries.toList()) {
      final rule = entry.value;
      if (rule.profileId == profileId && rule.ruleTarget == oldName) {
        store.rules[entry.key] = rule.copyWith(ruleTarget: newName);
      }
    }
  });

  Future<Map<String, Set<String>>> targetsNaming(Set<String> names) async {
    final targets = <String, Set<String>>{};
    for (final rule in _db._current.rules.values) {
      final pid = rule.profileId;
      final target = rule.ruleTarget;
      if (pid != null && target != null && names.contains(target)) {
        targets.putIfAbsent(pid, () => <String>{}).add(target);
      }
    }
    return targets;
  }

  Future<int> renameRuleProvider(
    Iterable<String> profileIds, {
    required String oldName,
    required String newName,
  }) async {
    final idSet = profileIds.toSet();
    if (idSet.isEmpty) return 0;
    var renamed = 0;
    await _db._mutate((store) {
      for (final entry in store.rules.entries.toList()) {
        final rule = entry.value;
        if (!idSet.contains(rule.profileId)) continue;
        if (rule.ruleAction == RuleAction.RULE_SET &&
            rule.ruleProvider == oldName) {
          store.rules[entry.key] = rule.copyWith(ruleProvider: newName);
          renamed++;
        } else if (rule.ruleAction.nestsRules &&
            rule.ruleSets.contains(oldName)) {
          store.rules[entry.key] = rule.renamedRuleSets({oldName: newName});
          renamed++;
        }
      }
    });
    return renamed;
  }

  Future<Set<String>> profileIdsUsingRuleProvider(String provider) async {
    final customProfileIds = {
      for (final p in _db._current.profiles.values)
        if (p.type == ProfileType.custom) p.id,
    };
    return {
      for (final rule in _db._current.rules.values)
        if (rule.profileId != null &&
            customProfileIds.contains(rule.profileId) &&
            rule.ruleSets.contains(provider))
          rule.profileId!,
    };
  }
}

class ProxyGroupsTable {
  const ProxyGroupsTable._(this._db);

  final Database _db;

  Future<void> put(ProxyGroup group, [String? profileId]) {
    final scoped = profileId == null
        ? group
        : group.copyWith(profileId: group.profileId ?? profileId);
    return _db._mutate((store) => store.proxyGroups[scoped.id] = scoped);
  }
}

class ProxyGroupsDao {
  const ProxyGroupsDao._(this._db);

  final Database _db;

  ProjectionQuery<ProxyGroup> query(String profileId) => ProjectionQuery(
    () {
      final list = [
        for (final group in _db._current.proxyGroups.values)
          if (group.profileId == profileId) group,
      ]..sort((a, b) => _compareNullableString(a.order, b.order));
      return list;
    },
    _db._changeStream,
  );

  ProjectionQuery<int> profileGroupsCount(String profileId) => ProjectionQuery(
    () => [
      _db._current.proxyGroups.values
          .where((g) => g.profileId == profileId)
          .length,
    ],
    _db._changeStream,
  );

  Future<void> order(
    String profileId, {
    required ProxyGroup proxyGroup,
    required String order,
  }) {
    final next = proxyGroup.copyWith(
      profileId: proxyGroup.profileId ?? profileId,
      order: order,
    );
    return _db._mutate((store) => store.proxyGroups[next.id] = next);
  }

  Future<void> rewrite(
    Iterable<ProxyGroup> groups,
    ProxyGroup Function(ProxyGroup group) rewrite,
  ) => _db._mutate((store) {
    for (final group in groups) {
      final next = rewrite(group);
      if (next != group) {
        store.proxyGroups[next.id] = next;
      }
    }
  });

  ProjectionQuery<String> names({String? except}) => ProjectionQuery(
    () => {
      for (final group in _db._current.proxyGroups.values)
        if (except == null || group.profileId != except) group.name,
    }.toList(),
    _db._changeStream,
  );

  Future<Set<String>> profileIdsUsing(String provider) async => {
    for (final group in _db._current.proxyGroups.values)
      if (group.profileId != null && (group.use?.contains(provider) ?? false))
        group.profileId!,
  };

  Future<void> renameUse(
    Iterable<String> profileIds, {
    required String oldName,
    required String newName,
  }) async {
    final idSet = profileIds.toSet();
    if (idSet.isEmpty) return;
    await _db._mutate((store) {
      for (final entry in store.proxyGroups.entries.toList()) {
        final group = entry.value;
        final use = group.use;
        if (!idSet.contains(group.profileId) ||
            use == null ||
            !use.contains(oldName)) {
          continue;
        }
        final nextUse = [
          for (final name in use)
            if (name == oldName) newName else name,
        ];
        final usePosition = group.usePosition;
        final nextUsePosition = usePosition?.containsKey(oldName) == true
            ? {
                for (final MapEntry(:key, :value) in usePosition!.entries)
                  if (key == oldName) newName: value else key: value,
              }
            : usePosition;
        store.proxyGroups[entry.key] = group.copyWith(
          use: nextUse,
          usePosition: nextUsePosition,
        );
      }
    });
  }

  void setProfileGroupsWithBatch(
    String profileId,
    DatabaseBatch b,
    Iterable<ProxyGroup> proxyGroups,
  ) {
    b._apply((store) {
      store.proxyGroups.removeWhere((_, item) => item.profileId == profileId);
      for (final item in proxyGroups) {
        final scoped = item.copyWith(profileId: item.profileId ?? profileId);
        store.proxyGroups[scoped.id] = scoped;
      }
    });
  }

  Future<void> delAll(Iterable<int> ids) {
    final idSet = ids.toSet();
    return _db._mutate(
      (store) => store.proxyGroups.removeWhere((id, _) => idSet.contains(id)),
    );
  }
}

class ProxyChainsDao {
  const ProxyChainsDao._(this._db);

  final Database _db;

  ProjectionQuery<ProxyChain> query(String profileId) => ProjectionQuery(
    () {
      final list = [
        for (final chain in _db._current.proxyChains.values)
          if (chain.profileId == profileId) chain,
      ]..sort((a, b) {
          final orderCmp = _compareNullableString(a.order, b.order);
          return orderCmp != 0 ? orderCmp : a.id.compareTo(b.id);
        });
      return list;
    },
    _db._changeStream,
  );

  Future<void> put(ProxyChain chain, String profileId) {
    final scoped = chain.copyWith(profileId: profileId);
    return _db._mutate((store) => store.proxyChains[scoped.id] = scoped);
  }

  Future<void> remove(ProxyChain chain) =>
      _db._mutate((store) => store.proxyChains.remove(chain.id));
}

class CustomProxiesTable {
  const CustomProxiesTable._(this._db);

  final Database _db;

  Future<void> put(CustomProxy proxy) =>
      _db._mutate((store) => store.customProxies[proxy.id] = proxy);
}

class CustomProxiesDao {
  const CustomProxiesDao._(this._db);

  final Database _db;

  ProjectionQuery<CustomProxy> query() => ProjectionQuery(
    () {
      final list = _db._current.customProxies.values.toList()
        ..sort((a, b) => _compareNullableString(a.order, b.order));
      return list;
    },
    _db._changeStream,
  );

  Future<void> order({required CustomProxy proxy, required String order}) {
    final next = proxy.copyWith(order: order);
    return _db._mutate((store) => store.customProxies[next.id] = next);
  }

  Future<void> delAll(Iterable<int> ids) {
    final idSet = ids.toSet();
    return _db._mutate((store) {
      store.customProxies.removeWhere((id, _) => idSet.contains(id));
      store.proxyDialers.removeWhere((_, item) => idSet.contains(item.proxyId));
    });
  }

  void putAllWithBatch(DatabaseBatch b, Iterable<CustomProxy> items) {
    b._apply((store) {
      for (final item in items) {
        store.customProxies[item.id] = item;
      }
    });
  }
}

class ProxyDialersDao {
  const ProxyDialersDao._(this._db);

  final Database _db;

  ProjectionQuery<ProxyDialer> query(String profileId) => ProjectionQuery(
    () => [
      for (final dialer in _db._current.proxyDialers.values)
        if (dialer.profileId == profileId) dialer,
    ],
    _db._changeStream,
  );

  Future<void> set(String profileId, int proxyId, String? target) =>
      _db._mutate((store) {
        if (target == null) {
          store.proxyDialers.remove((profileId, proxyId));
        } else {
          store.proxyDialers[(profileId, proxyId)] = ProxyDialer(
            profileId: profileId,
            proxyId: proxyId,
            target: target,
          );
        }
      });

  void setProfileDialersWithBatch(
    String profileId,
    DatabaseBatch b,
    Map<int, String> dialers,
  ) {
    b._apply((store) {
      store.proxyDialers.removeWhere((_, item) => item.profileId == profileId);
      for (final MapEntry(:key, :value) in dialers.entries) {
        store.proxyDialers[(profileId, key)] = ProxyDialer(
          profileId: profileId,
          proxyId: key,
          target: value,
        );
      }
    });
  }

  Future<void> renameTarget(
    String profileId, {
    required String oldName,
    required String newName,
  }) => _db._mutate((store) {
    for (final entry in store.proxyDialers.entries.toList()) {
      final item = entry.value;
      if (item.profileId == profileId && item.target == oldName) {
        store.proxyDialers[entry.key] = item.copyWith(target: newName);
      }
    }
  });

  Future<Map<String, Set<String>>> targetsNaming(Set<String> names) async {
    final targets = <String, Set<String>>{};
    for (final item in _db._current.proxyDialers.values) {
      if (names.contains(item.target)) {
        targets.putIfAbsent(item.profileId, () => <String>{}).add(item.target);
      }
    }
    return targets;
  }
}
