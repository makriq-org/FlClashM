import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flclashx/clash/lib.dart';
import 'package:flclashx/common/common.dart';
import 'package:flclashx/core/method.dart';
import 'package:flclashx/enum/enum.dart';
import 'package:flclashx/models/models.dart';
import 'package:flclashx/product/backend/backend.dart';
import 'package:flutter/foundation.dart' show visibleForTesting;
import 'package:flutter/services.dart';
import 'package:path/path.dart';

enum CoreLifecycleOutcome { applied, coalesced, superseded }

final class CoreLifecycleResult {
  const CoreLifecycleResult({
    required this.revision,
    required this.outcome,
  });

  final int revision;
  final CoreLifecycleOutcome outcome;
}

/// Direct UI client for runtime/profile actions (Go API v1) and read-only
/// diagnostic helpers (via [ClashLib]).
class CoreController {
  CoreController._internal({
    Future<dynamic> Function(String, Object?)? legacyInvoke,
  }) : _legacyInvoke = legacyInvoke ?? _invokeAndroidAction;

  factory CoreController() => _instance ??= CoreController._internal();

  @visibleForTesting
  CoreController.scoped({
    Future<dynamic> Function(String, Object?)? legacyInvoke,
  }) : _legacyInvoke = legacyInvoke ?? _invokeAndroidAction;

  static CoreController? _instance;

  final Future<dynamic> Function(String, Object?) _legacyInvoke;
  Future<void> _hostVisibilityTail = Future.value();
  int _revision = 0;

  static Future<dynamic> _invokeAndroidAction(String method, Object? data) =>
      clashLib!.invokeAction(method, data);

  @visibleForTesting
  static void resetInstance() {
    _instance = null;
  }

  Future<CoreLifecycleResult> start() async {
    await backendClient.attach();
    return CoreLifecycleResult(
      revision: ++_revision,
      outcome: CoreLifecycleOutcome.applied,
    );
  }

  Future<CoreLifecycleResult> restart() async {
    await backendClient.restartRuntime();
    return CoreLifecycleResult(
      revision: ++_revision,
      outcome: CoreLifecycleOutcome.applied,
    );
  }

  Future<CoreLifecycleResult> stop() async {
    await backendClient.stopRuntime();
    return CoreLifecycleResult(
      revision: ++_revision,
      outcome: CoreLifecycleOutcome.applied,
    );
  }

  Future<CoreLifecycleResult> close() async {
    await backendClient.detach();
    await clashLib?.destroy();
    return CoreLifecycleResult(
      revision: ++_revision,
      outcome: CoreLifecycleOutcome.applied,
    );
  }

  static Future<void> ensureHomeDir() async {
    final homePath = await appPath.homeDirPath;
    final homeDir = Directory(homePath);
    if (!await homeDir.exists()) {
      await homeDir.create(recursive: true);
    }
  }

  static Future<void> initGeo() async {
    final homePath = await appPath.homeDirPath;
    const geoFileNameList = [MMDB, GEOIP, GEOSITE, ASN];
    try {
      for (final geoFileName in geoFileNameList) {
        final geoFile = File(join(homePath, geoFileName));
        if (await geoFile.exists()) {
          continue;
        }
        final data = await rootBundle.load('assets/data/$geoFileName');
        final List<int> bytes = data.buffer.asUint8List();
        await geoFile.writeAsBytes(bytes, flush: true);
      }
    } catch (e) {
      commonPrint.log(
        'Failed to initialize geo data: $e',
        logLevel: LogLevel.error,
      );
      rethrow;
    }
  }

  Future<bool> init(int version) async {
    await backendClient.attach();
    return backendClient.attached;
  }

  FutureOr<bool> get isInit => backendClient.attached;

  Future<T?> _invokeDiagnostic<T>({
    required CoreMethod method,
    Object? arguments,
    Duration? timeout,
  }) async {
    return await handleWatch<T?>(
      onStart: () {
        commonPrint.log(
          'Invoke method ${method.name} ${DateTime.now()} $arguments',
        );
      },
      function: () async {
        final data = method == CoreMethod.asyncTestDelay
            ? jsonEncode(arguments)
            : arguments;
        final action = method == CoreMethod.getProxies
            ? 'getProxiesData'
            : method.name;
        dynamic result = await _legacyInvoke(
          action,
          data,
        ).timeout(timeout ?? const Duration(seconds: 60));
        if (result is String && T != String) {
          result = decodeLegacyResult(result);
        }
        result = normalizeLegacyJson(result);
        if (method == CoreMethod.getProxies && result is Map) {
          result = legacyProxyEnvelope(result);
        }
        return result as T?;
      },
      onEnd: (_, elapsedMilliseconds) {
        commonPrint.log(
          'Invoke method ${method.name} completed in ${elapsedMilliseconds}ms',
        );
      },
    );
  }

  Future<void> _invokeUnobserved(CoreMethod method, {Object? arguments}) async {
    try {
      await _invokeDiagnostic<Object?>(method: method, arguments: arguments);
    } catch (error) {
      commonPrint.log(
        '${method.name} failed: $error',
        logLevel: coreFailureLogLevel(error),
      );
    }
  }

  Future<String> validateConfig(String path) =>
      validateConfigWithData(File(path).readAsStringSync());

  Future<String> validateProfile(String path, [String ageSecretKey = '']) =>
      _validate(File(path).readAsBytesSync(), ageSecretKey);

  Future<String> _validate(List<int> bytes, String key) async {
    final token = await backendClient.upload(Uint8List.fromList(bytes));
    try {
      final result = await backendClient.request(
        BackendApiMethod.profileValidate,
        {
          'token': token,
          'ageSecretKey': key,
        },
      );
      return (result as Map)['message'] as String;
    } finally {
      await backendClient.discardBlob(token);
    }
  }

  Future<String> validateConfigWithData(String data) =>
      _validate(utf8.encode(data), '');

  Future<List<String>> validateProxies(
    List<Map<String, dynamic>> proxies,
  ) async {
    if (proxies.isEmpty) return const [];
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.validateProxies,
      arguments: proxies,
    );
    if (data == null || data.length != proxies.length) {
      throw CoreMethodException(
        code: 'no_response',
        message: 'Core did not answer ${CoreMethod.validateProxies.name}',
      );
    }
    return data.map((item) => item?.toString() ?? '').toList();
  }

  Future<List<String>> validateFilters(List<String> filters) async {
    if (filters.isEmpty) return const [];
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.validateFilters,
      arguments: filters,
    );
    if (data == null || data.length != filters.length) {
      throw CoreMethodException(
        code: 'no_response',
        message: 'Core did not answer ${CoreMethod.validateFilters.name}',
      );
    }
    return data.map((item) => item?.toString() ?? '').toList();
  }

  Future<List<String>> encodeShareLinks(
    List<Map<String, dynamic>> proxies,
  ) async {
    if (proxies.isEmpty) return const [];
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.encodeShareLinks,
      arguments: proxies,
    );
    if (data == null || data.length != proxies.length) {
      throw CoreMethodException(
        code: 'no_response',
        message: 'Core did not answer ${CoreMethod.encodeShareLinks.name}',
      );
    }
    return data.map((item) => item?.toString() ?? '').toList();
  }

  Future<List<List<Map<String, dynamic>>>> decodeShareLinks(
    List<String> lines,
  ) async {
    if (lines.isEmpty) return const [];
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.decodeShareLinks,
      arguments: lines,
    );
    if (data == null || data.length != lines.length) {
      throw CoreMethodException(
        code: 'no_response',
        message: 'Core did not answer ${CoreMethod.decodeShareLinks.name}',
      );
    }
    return [
      for (final line in data)
        [
          for (final item in line is List ? line : const [])
            if (item is Map) Map<String, dynamic>.from(item),
        ],
    ];
  }

  Future<ProxiesData> getProxies() async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.getProxies,
    );
    return data != null
        ? ProxiesData.fromJson(data)
        : const ProxiesData(proxies: {}, all: []);
  }

  Future<List<Group>> getProxiesGroups({
    required ProxiesSortType sortType,
    required DelayMap delayMap,
    required Map<String, String> selectedMap,
    required String defaultTestUrl,
  }) async {
    final proxiesData = await getProxies();
    return toGroupsTask(
      ComputeGroupsState(
        proxiesData: proxiesData,
        sortType: sortType,
        delayMap: delayMap,
        selectedMap: selectedMap,
        defaultTestUrl: defaultTestUrl,
      ),
    );
  }

  Future<ChangeProxyResult> changeProxy(
    ChangeProxyParams changeProxyParams,
  ) async {
    final data = changeProxyParams.toJson();
    await backendClient.selectProxy(
      group: data['group-name'] as String,
      proxy: data['proxy-name'] as String,
    );
    return const ChangeProxyResult(changed: true);
  }

  Future<RouteSnapshot?> watchRoute(bool watch) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.watchRoute,
      arguments: watch,
    );
    return data == null ? null : RouteSnapshot.fromJson(data);
  }

  Future<List<TrackerInfo>> getConnections() async {
    final data = await _invokeDiagnostic<Object>(
      method: CoreMethod.getConnections,
    );
    return trackerInfosOf(data);
  }

  Future<int> getConnectionCount() async {
    return await _invokeDiagnostic<int>(method: CoreMethod.getConnectionCount) ??
        0;
  }

  Future<void> closeConnection(String id) async {
    await backendClient.engineCommand('connection.close', {'id': id});
  }

  Future<void> closeConnections() async {
    await backendClient.engineCommand('connections.close');
  }

  Future<void> resetConnections() async {
    await backendClient.engineCommand('connections.reset');
  }

  Future<List<ExternalProvider>> getExternalProviders() async {
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.getExternalProviders,
    );
    return data
            ?.whereType<Map>()
            .map(
              (item) =>
                  ExternalProvider.fromJson(Map<String, Object?>.from(item)),
            )
            .toList() ??
        [];
  }

  Future<ExternalProvider?> getExternalProvider(
    String externalProviderName,
  ) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.getExternalProvider,
      arguments: externalProviderName,
    );
    return data == null ? null : ExternalProvider.fromJson(data);
  }

  Future<String> updateGeoData(String type) async {
    await backendClient.engineCommand('geo.update', {
      'geo-type': switch (type) {
        'GEOIP' => 'GeoIp',
        'GEOSITE' => 'GeoSite',
        _ => type,
      },
    });
    return '';
  }

  Future<String> sideLoadExternalProvider({
    required String providerName,
    required String data,
  }) async {
    await backendClient.engineCommand('provider.sideload', {
      'name': providerName,
      'data': data,
    });
    return '';
  }

  Future<String> updateExternalProvider({required String providerName}) async {
    await backendClient.engineCommand('provider.refresh', {
      'name': providerName,
    });
    return '';
  }

  Future<Delay?> getDelay(
    String url,
    String proxyName, [
    Duration? timeout,
  ]) async {
    final delayParams = {
      'proxy-name': proxyName,
      'timeout': (timeout ?? delayTestTimeoutDuration).inMilliseconds,
      'test-url': url,
    };
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.asyncTestDelay,
      arguments: delayParams,
      timeout: coreGuardFor(
        (timeout ?? delayTestTimeoutDuration).inMilliseconds,
      ),
    );
    return data == null ? null : Delay.fromJson(data);
  }

  Future<ProbeResult?> probe(ProbeParams params) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.probe,
      arguments: params.toJson(),
      timeout: probeGuardDuration(params),
    );
    return data == null ? null : ProbeResult.fromJson(data);
  }

  Future<OutboundIpResult?> outboundIp(OutboundIpParams params) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.outboundIp,
      arguments: params.toJson(),
      timeout: coreGuardFor(params.timeout),
    );
    return data == null ? null : OutboundIpResult.fromJson(data);
  }

  Future<List<ServiceCheckItem>> serviceCheck(ServiceCheckParams params) async {
    final data = await _invokeDiagnostic<List<dynamic>>(
      method: CoreMethod.serviceCheck,
      arguments: params.toJson(),
      timeout: coreGuardFor(
        params.timeout,
        budgetFactor: serviceSweepBudgetFactor,
      ),
    );
    return data == null
        ? const []
        : data
              .map(
                (item) =>
                    ServiceCheckItem.fromJson(item as Map<String, dynamic>),
              )
              .toList();
  }

  Future<Map<String, dynamic>> getConfig(String id) async {
    final result = await backendClient.request(
      BackendApiMethod.profileInspect,
      {'profileId': id},
    );
    return Map<String, dynamic>.from((result as Map)['config'] as Map);
  }

  Future<AuthenticationProps> getProfileAuthentication(String id) async {
    final result = await backendClient.request(
      BackendApiMethod.profileInspect,
      {'profileId': id},
    );
    final auth = (result as Map)['authentication'];
    return AuthenticationProps.fromJson(
      auth == null ? null : Map<String, dynamic>.from(auth as Map),
    );
  }

  Future<AccessControlProps?> getProfileAccessControl(String id) async {
    final result = await backendClient.request(
      BackendApiMethod.profileInspect,
      {'profileId': id},
    );
    final access = (result as Map)['accessControl'];
    return access == null
        ? null
        : AccessControlProps.fromJson(Map<String, dynamic>.from(access as Map));
  }

  Future<Map<String, dynamic>> getProfileOutbounds(String id) async {
    final result = await backendClient.request(
      BackendApiMethod.profileInspect,
      {'profileId': id},
    );
    return Map<String, dynamic>.from((result as Map)['outbounds'] as Map);
  }

  Future<({ProfileBase base, String path})> getProfileBase(String id) async {
    final result =
        await backendClient.request(BackendApiMethod.profileInspect, {
              'profileId': id,
            })
            as Map;
    return (
      base: ProfileBase.fromJson(
        Map<String, dynamic>.from(result['base'] as Map),
      ),
      path: '',
    );
  }

  Future<Traffic> getTraffic(bool onlyStatisticsProxy) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.getTraffic,
      arguments: onlyStatisticsProxy,
    );
    return data == null ? const Traffic() : Traffic.fromJson(data);
  }

  Future<Traffic> getTotalTraffic(bool onlyStatisticsProxy) async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.getTotalTraffic,
      arguments: onlyStatisticsProxy,
    );
    return data == null ? const Traffic() : Traffic.fromJson(data);
  }

  Future<CoreMemoryStats?> getMemoryStats() async {
    final data = await _invokeDiagnostic<Map<String, dynamic>>(
      method: CoreMethod.getMemoryStats,
    );
    return data == null ? null : CoreMemoryStats.fromJson(data);
  }

  Future<String> getCoreVersion() async {
    return await _invokeDiagnostic<String>(method: CoreMethod.getCoreVersion) ??
        '';
  }

  void resetTraffic() {
    unawaited(backendClient.engineCommand('traffic.reset'));
  }

  void startLog() {
    unawaited(_invokeUnobserved(CoreMethod.startLog));
  }

  Future<void> syncStartLog() async {
    final acknowledged = await _invokeDiagnostic<bool>(
      method: CoreMethod.startLog,
    );
    if (acknowledged != true) {
      throw StateError('Log stream start was not acknowledged');
    }
  }

  void stopLog() {
    unawaited(_invokeUnobserved(CoreMethod.stopLog));
  }

  void setHostActive(bool active) {
    unawaited(
      syncHostActive(active).catchError((Object error) {
        commonPrint.log('Backend visibility: $error');
      }),
    );
  }

  /// Serializes lifecycle and restoration writes until each is acknowledged.
  Future<void> syncHostActive(bool active) {
    final delivery = _hostVisibilityTail.then((_) async {
      final acknowledged = await _invokeDiagnostic<bool>(
        method: CoreMethod.setHostActive,
        arguments: active,
      );
      if (acknowledged != true) {
        throw StateError('Host visibility update was not acknowledged');
      }
    });
    _hostVisibilityTail = delivery.then<void>((_) {}, onError: (Object _) {});
    return delivery;
  }

  Future<void> requestGc() async {
    await _invokeDiagnostic<bool>(method: CoreMethod.forceGc);
  }

  Future<void> crash() async {
    await _invokeDiagnostic<bool>(method: CoreMethod.crash);
  }

  Future<String> clearEffect(String profileId) async {
    return backendClient
        .command(BackendApiMethod.profileClearCache, {'profileId': profileId})
        .then((_) => '');
  }
}

final coreController = CoreController();

dynamic decodeLegacyResult(String value) =>
    value.isEmpty ? null : jsonDecode(value);

Map<String, dynamic> legacyProxyEnvelope(Map<dynamic, dynamic> proxies) =>
    proxies['proxies'] is Map && proxies['all'] is List
    ? Map<String, dynamic>.from(proxies)
    : <String, dynamic>{
        'proxies': Map<String, dynamic>.from(proxies),
        'all': proxies.keys.cast<String>().toList(),
      };

/// MethodChannel maps have dynamic keys; generated JSON models require strings
/// at every level, including empty maps inside a snapshot.
dynamic normalizeLegacyJson(Object? value) {
  if (value is Map<String, dynamic>) {
    for (final v in value.values) {
      if ((v is Map && v is! Map<String, dynamic>) || v is List || v is Map) {
        // Recurse only if nested containers might still be non-typed maps.
        return _normalizeMapIfNeeded(value);
      }
    }
    return value;
  }
  if (value is Map) {
    return value.map<String, dynamic>(
      (key, value) => MapEntry(key as String, normalizeLegacyJson(value)),
    );
  }
  if (value is List) {
    return _normalizeListIfNeeded(value);
  }
  return value;
}

Map<String, dynamic> _normalizeMapIfNeeded(Map<String, dynamic> map) {
  Map<String, dynamic>? copy;
  for (final entry in map.entries) {
    final normalized = normalizeLegacyJson(entry.value);
    if (!identical(normalized, entry.value)) {
      copy ??= Map<String, dynamic>.of(map);
      copy[entry.key] = normalized;
    }
  }
  return copy ?? map;
}

List<dynamic> _normalizeListIfNeeded(List<dynamic> list) {
  List<dynamic>? copy;
  for (var i = 0; i < list.length; i++) {
    final item = list[i];
    final normalized = normalizeLegacyJson(item);
    if (!identical(normalized, item)) {
      copy ??= List<dynamic>.of(list);
      copy[i] = normalized;
    }
  }
  return copy ?? list;
}
