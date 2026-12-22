import 'dart:convert';

import '../../models/models.dart';
import 'backend.dart';

/// Schema bridge; unknown fork and future keys remain in Go untouched.
Map<String, dynamic> frontendSettings(Map<String, dynamic> input) {
  final json = _cloneMap(input);
  const aliases = {
    'appSetting': 'appSettingProps',
    'proxiesStyle': 'proxiesStyleProps',
    'dav': 'davProps',
    'windowProps': 'windowGeometry',
  };
  for (final e in aliases.entries) {
    if (!json.containsKey(e.value) && json.containsKey(e.key)) {
      json[e.value] = json[e.key];
    }
  }
  // The upstream view model shortened this key; Go keeps the fork's schema.
  final appSetting = json['appSettingProps'];
  if (appSetting is Map && appSetting.containsKey('skippedAppUpdateTagName')) {
    appSetting['skippedAppUpdateTag'] = appSetting['skippedAppUpdateTagName'];
  }
  final vpn = json['vpnProps'];
  if (vpn is Map && !vpn.containsKey('accessControlProps')) {
    vpn['accessControlProps'] = vpn['accessControl'];
  }
  return json;
}

Map<String, dynamic> _cloneMap(Map<dynamic, dynamic> value) => {
  for (final entry in value.entries)
    entry.key as String: _cloneValue(entry.value),
};

dynamic _cloneValue(dynamic value) => switch (value) {
  Map() => _cloneMap(value),
  List() => [for (final item in value) _cloneValue(item)],
  _ => value,
};

Map<String, dynamic> backendSettings(Config config) {
  final json = Map<String, dynamic>.from(jsonDecode(jsonEncode(config)) as Map);
  const aliases = {
    'appSettingProps': 'appSetting',
    'proxiesStyleProps': 'proxiesStyle',
    'davProps': 'dav',
    'windowGeometry': 'windowProps',
  };
  for (final e in aliases.entries) {
    if (json.containsKey(e.key)) json[e.value] = json.remove(e.key);
  }
  final appSetting = json['appSetting'];
  if (appSetting is Map && appSetting.containsKey('skippedAppUpdateTag')) {
    appSetting['skippedAppUpdateTagName'] = appSetting.remove(
      'skippedAppUpdateTag',
    );
  }
  final vpn = json['vpnProps'];
  if (vpn is Map) vpn['accessControl'] = vpn.remove('accessControlProps');
  return json;
}

/// Runtime notifications do not change settings. Invalidate on both source
/// revision and catalog revision, since a replacement can reuse revisions.
class FrontendConfigCache {
  (int, int)? _revision;
  late Config _config;

  Config read(BackendClient client) {
    final revision = (client.sourceRevision, client.catalogRevision);
    if (_revision != revision) {
      _config = Config.fromJson(frontendSettings(client.sourceSettings));
      _revision = revision;
    }
    return _config;
  }
}

class FrontendSettings {
  FrontendSettings({BackendClient? client}) : _client = client ?? backendClient;
  final BackendClient _client;
  bool projecting = false;
  int _pending = 0;
  bool _deferred = false;
  bool get pending => _pending > 0 || _deferred;
  Future<void> _tail = Future.value();
  Future<void> _latest = Future.value();
  Map<String, dynamic>? _presented;
  void Function()? onSettled;
  void project(Config config) {
    _presented = backendSettings(config);
  }

  /// Marks unsaved local changes before a debounced [save] runs so incoming
  /// backend events cannot overwrite them during the debounce window.
  void markPending() {
    _deferred = true;
  }

  /// Clears a pending debounce marker when no save will follow (e.g. dispose).
  void clearPending() {
    if (!_deferred) return;
    _deferred = false;
    if (!pending) onSettled?.call();
  }

  Future<void> save(Config config) {
    final next = backendSettings(config);
    final previous =
        _presented ??
        backendSettings(
          Config.fromJson(frontendSettings(_client.sourceSettings)),
        );
    final patch = _diff(previous, next)..remove('currentProfileId');
    final select = previous['currentProfileId'] != next['currentProfileId'];
    if (patch.isEmpty && !select) {
      final hadDeferred = _deferred;
      _deferred = false;
      if (hadDeferred && !pending) onSettled?.call();
      return flush();
    }
    _presented = next;
    _pending++;
    _deferred = false;
    final run = _tail.then((_) async {
      try {
        if (patch.isNotEmpty) {
          await _client.command('settings.patch', {'patch': patch});
        }
        if (select) {
          await _client.command('profile.select', {
            'profileId': next['currentProfileId'],
          });
        }
      } finally {
        _pending--;
        if (!pending) onSettled?.call();
      }
    });
    _latest = run;
    _tail = run.then<void>((_) {}, onError: (Object _) {});
    return run;
  }

  Future<void> flush() => _latest;
  static const _objects = {
    'appSetting',
    'patchClashConfig',
    'networkProps',
    'vpnProps',
    'themeProps',
    'proxiesStyle',
    'windowProps',
    'tun',
    'dns',
    'textScale',
    'accessControl',
    'geox-url',
    'fallback-filter',
  };
  static Map<String, dynamic> _diff(
    Map<String, dynamic> before,
    Map<String, dynamic> after,
  ) => {
    for (final e in after.entries)
      if (!_jsonEquals(before[e.key], e.value))
        e.key:
            _objects.contains(e.key) && before[e.key] is Map && e.value is Map
            ? _diff(
                Map<String, dynamic>.from(before[e.key] as Map),
                Map<String, dynamic>.from(e.value as Map),
              )
            : e.value,
  };

  static bool _jsonEquals(dynamic a, dynamic b) {
    if (identical(a, b)) return true;
    if (a is Map && b is Map) {
      if (a.length != b.length) return false;
      for (final entry in a.entries) {
        if (!b.containsKey(entry.key) || !_jsonEquals(entry.value, b[entry.key])) {
          return false;
        }
      }
      return true;
    }
    if (a is List && b is List) {
      if (a.length != b.length) return false;
      for (var i = 0; i < a.length; i++) {
        if (!_jsonEquals(a[i], b[i])) return false;
      }
      return true;
    }
    return a == b;
  }
}

final frontendSettingsStore = FrontendSettings();
