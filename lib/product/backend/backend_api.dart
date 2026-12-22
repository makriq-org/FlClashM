import 'backend_client.dart';

/// Canonical Go backend API v1 method names.
///
/// Verified against `core/backend/service/api_v1_contract.json` by both Go
/// (`api_contract_test.go`) and Dart (`backend_api_contract_test.dart`) tests.
abstract final class BackendApiMethod {
  static const int apiVersion = 1;

  // Queries
  static const String capabilities = 'capabilities';
  static const String snapshot = 'snapshot';
  static const String presentation = 'presentation';
  static const String runtimeView = 'runtime.view';
  static const String settingsGet = 'settings.get';
  static const String profileGet = 'profile.get';
  static const String profileInspect = 'profile.inspect';
  static const String operationGet = 'operation.get';
  static const String operationCancel = 'operation.cancel';
  static const String authoringSnapshot = 'authoring.snapshot';
  static const String authoringEvaluate = 'authoring.evaluate';
  static const String authoringParseLinks = 'authoring.parseLinks';
  static const String authoringResourceRead = 'authoring.resource.read';
  static const String resourceGet = 'resource.get';
  static const String providerInspect = 'provider.inspect';
  static const String proxyInspect = 'proxy.inspect';
  static const String linkSessionStart = 'linkSession.start';
  static const String linkSessionGet = 'linkSession.get';
  static const String linkSessionStop = 'linkSession.stop';
  static const String ipQualityGet = 'ipQuality.get';
  static const String platformRefreshNetwork = 'platform.refreshNetwork';
  static const String blobCreate = 'blob.create';
  static const String blobAppend = 'blob.append';
  static const String blobRead = 'blob.read';
  static const String blobDelete = 'blob.delete';

  // Runtime commands
  static const String runtimeToggle = 'runtime.toggle';
  static const String runtimeStart = 'runtime.start';
  static const String runtimeApply = 'runtime.apply';
  static const String runtimeRestart = 'runtime.restart';
  static const String runtimeStop = 'runtime.stop';
  static const String runtimeRecover = 'runtime.recover';

  // Application & engine commands
  static const String authoringCopyProxy = 'authoring.copyProxy';
  static const String providerExport = 'provider.export';
  static const String authoringResourceExport = 'authoring.resource.export';
  static const String storageClearCache = 'storage.clearCache';
  static const String storageCollect = 'storage.collect';
  static const String profileClearCache = 'profile.clearCache';
  static const String authoringReplace = 'authoring.replace';
  static const String authoringImport = 'authoring.import';
  static const String authoringResourceUpdate = 'authoring.resource.update';
  static const String resourcePut = 'resource.put';
  static const String resourceRefresh = 'resource.refresh';
  static const String profileRender = 'profile.render';
  static const String subscriptionUpdate = 'subscription.update';
  static const String uiAttach = 'ui.attach';
  static const String uiDetach = 'ui.detach';
  static const String dataReset = 'data.reset';
  static const String settingsPatch = 'settings.patch';
  static const String profilePut = 'profile.put';
  static const String profileDelete = 'profile.delete';
  static const String profileSelect = 'profile.select';
  static const String profileReorder = 'profile.reorder';
  static const String profileValidate = 'profile.validate';
  static const String profileExport = 'profile.export';
  static const String proxySelect = 'proxy.select';
  static const String nodeRestart = 'node.restart';
  static const String nodeReselect = 'node.reselect';
  static const String subscriptionRefresh = 'subscription.refresh';
  static const String profileImportUrl = 'profile.import.url';
  static const String profileImportFile = 'profile.import.file';
  static const String backupExport = 'backup.export';
  static const String backupRestore = 'backup.restore';
  static const String engineCommand = 'engine.command';

  static const Set<String> queries = {
    capabilities,
    snapshot,
    presentation,
    runtimeView,
    settingsGet,
    profileGet,
    profileInspect,
    operationGet,
    operationCancel,
    authoringSnapshot,
    authoringEvaluate,
    authoringParseLinks,
    authoringResourceRead,
    resourceGet,
    providerInspect,
    proxyInspect,
    linkSessionStart,
    linkSessionGet,
    linkSessionStop,
    ipQualityGet,
    platformRefreshNetwork,
    blobCreate,
    blobAppend,
    blobRead,
    blobDelete,
  };

  static const Set<String> runtimeCommands = {
    runtimeToggle,
    runtimeStart,
    runtimeApply,
    runtimeRestart,
    runtimeStop,
    runtimeRecover,
  };

  static const Set<String> applicationCommands = {
    authoringCopyProxy,
    providerExport,
    authoringResourceExport,
    storageClearCache,
    storageCollect,
    profileClearCache,
    authoringReplace,
    authoringImport,
    authoringResourceUpdate,
    resourcePut,
    resourceRefresh,
    profileRender,
    subscriptionUpdate,
    uiAttach,
    uiDetach,
    dataReset,
    settingsPatch,
    profilePut,
    profileDelete,
    profileSelect,
    profileReorder,
    profileValidate,
    profileExport,
    proxySelect,
    nodeRestart,
    nodeReselect,
    subscriptionRefresh,
    profileImportUrl,
    profileImportFile,
    backupExport,
    backupRestore,
    engineCommand,
  };

  static const Set<String> all = {
    ...queries,
    ...runtimeCommands,
    ...applicationCommands,
  };
}

final class BackendCapabilities {
  const BackendCapabilities({
    required this.apiVersion,
    required this.storageVersion,
    required this.platform,
    required this.transports,
  });

  factory BackendCapabilities.fromJson(Map<String, dynamic> json) =>
      BackendCapabilities(
        apiVersion: (json['apiVersion'] as num).toInt(),
        storageVersion: (json['storageVersion'] as num).toInt(),
        platform: json['platform'] as String? ?? '',
        transports: [
          for (final item in json['transports'] as List? ?? const [])
            item.toString(),
        ],
      );

  final int apiVersion;
  final int storageVersion;
  final String platform;
  final List<String> transports;

  Map<String, dynamic> toJson() => {
    'apiVersion': apiVersion,
    'storageVersion': storageVersion,
    'platform': platform,
    'transports': transports,
  };
}

final class BackendBlobRef {
  const BackendBlobRef({required this.token, required this.size});

  factory BackendBlobRef.fromJson(Map<String, dynamic> json) => BackendBlobRef(
    token: json['token'] as String? ?? '',
    size: (json['size'] as num?)?.toInt() ?? 0,
  );

  final String token;
  final int size;

  Map<String, dynamic> toJson() => {'token': token, 'size': size};
}

final class BackendReceipt {
  const BackendReceipt({
    required this.operationId,
    required this.status,
    this.revision,
    this.profileId,
    this.runtimeOperationId,
    this.blob,
    this.error,
    this.errorCode,
    this.errorDetails = const {},
  });

  factory BackendReceipt.fromJson(Map<String, dynamic> json) => BackendReceipt(
    operationId: json['operationId'] as String? ?? '',
    status: json['status'] as String? ?? '',
    revision: (json['revision'] as num?)?.toInt(),
    profileId: json['profileId'] as String?,
    runtimeOperationId: json['runtimeOperationId'] as String?,
    blob: json['blob'] is Map
        ? BackendBlobRef.fromJson(Map<String, dynamic>.from(json['blob'] as Map))
        : null,
    error: json['error'] as String?,
    errorCode: json['errorCode'] as String?,
    errorDetails: json['errorDetails'] is Map
        ? Map<String, dynamic>.from(json['errorDetails'] as Map)
        : const {},
  );

  final String operationId;
  final String status;
  final int? revision;
  final String? profileId;
  final String? runtimeOperationId;
  final BackendBlobRef? blob;
  final String? error;
  final String? errorCode;
  final Map<String, dynamic> errorDetails;

  bool get isSucceeded => status == 'succeeded';
  bool get isAccepted => status == 'accepted';

  Map<String, dynamic> toJson() => {
    'operationId': operationId,
    'status': status,
    if (revision != null) 'revision': revision,
    if (profileId != null) 'profileId': profileId,
    if (runtimeOperationId != null) 'runtimeOperationId': runtimeOperationId,
    if (blob != null) 'blob': blob!.toJson(),
    if (error != null) 'error': error,
    if (errorCode != null) 'errorCode': errorCode,
    if (errorDetails.isNotEmpty) 'errorDetails': errorDetails,
  };
}

final class BackendRuntimeObservation {
  const BackendRuntimeObservation({required this.state, this.reason});

  factory BackendRuntimeObservation.fromJson(Map<String, dynamic> json) =>
      BackendRuntimeObservation(
        state: json['state'] as String? ?? 'unknown',
        reason: json['reason'] as String?,
      );

  final String state;
  final String? reason;

  Map<String, dynamic> toJson() => {
    'state': state,
    if (reason != null) 'reason': reason,
  };
}

final class BackendRuntimeSnapshot {
  const BackendRuntimeSnapshot({
    required this.instanceId,
    required this.apiVersion,
    required this.seq,
    required this.generation,
    required this.appliedGeneration,
    required this.desiredRunning,
    required this.appliedRunning,
    this.suspended = false,
    this.networkSsid,
    this.networkTransport,
    required this.observed,
    this.operationId,
    this.startedAt,
  });

  factory BackendRuntimeSnapshot.fromJson(Map<String, dynamic> json) =>
      BackendRuntimeSnapshot(
        instanceId: json['instanceId'] as String? ?? '',
        apiVersion: (json['apiVersion'] as num?)?.toInt() ?? 1,
        seq: (json['seq'] as num?)?.toInt() ?? 0,
        generation: (json['generation'] as num?)?.toInt() ?? 0,
        appliedGeneration: (json['appliedGeneration'] as num?)?.toInt() ?? 0,
        desiredRunning: json['desiredRunning'] == true,
        appliedRunning: json['appliedRunning'] == true,
        suspended: json['suspended'] == true,
        networkSsid: json['networkSsid'] as String?,
        networkTransport: json['networkTransport'] as String?,
        observed: BackendRuntimeObservation.fromJson(
          json['observed'] is Map
              ? Map<String, dynamic>.from(json['observed'] as Map)
              : const <String, dynamic>{},
        ),
        operationId: json['operationId'] as String?,
        startedAt: (json['startedAt'] as num?)?.toInt(),
      );

  final String instanceId;
  final int apiVersion;
  final int seq;
  final int generation;
  final int appliedGeneration;
  final bool desiredRunning;
  final bool appliedRunning;
  final bool suspended;
  final String? networkSsid;
  final String? networkTransport;
  final BackendRuntimeObservation observed;
  final String? operationId;
  final int? startedAt;
}

final class BackendCatalogProfile {
  const BackendCatalogProfile({
    required this.metadata,
    required this.revision,
  });

  factory BackendCatalogProfile.fromJson(Map<String, dynamic> json) =>
      BackendCatalogProfile(
        metadata: json['metadata'] is Map
            ? Map<String, dynamic>.from(json['metadata'] as Map)
            : const {},
        revision: (json['revision'] as num?)?.toInt() ?? 0,
      );

  final Map<String, dynamic> metadata;
  final int revision;
}

final class BackendCatalogSnapshot {
  const BackendCatalogSnapshot({
    required this.revision,
    required this.settings,
    required this.profiles,
  });

  factory BackendCatalogSnapshot.fromJson(Map<String, dynamic> json) =>
      BackendCatalogSnapshot(
        revision: (json['revision'] as num?)?.toInt() ?? 0,
        settings: json['settings'] is Map
            ? Map<String, dynamic>.from(json['settings'] as Map)
            : const {},
        profiles: [
          for (final item in json['profiles'] as List? ?? const [])
            if (item is Map)
              BackendCatalogProfile.fromJson(Map<String, dynamic>.from(item)),
        ],
      );

  final int revision;
  final Map<String, dynamic> settings;
  final List<BackendCatalogProfile> profiles;
}

final class BackendSnapshot {
  const BackendSnapshot({
    required this.apiVersion,
    required this.seq,
    required this.runtime,
    required this.catalog,
  });

  factory BackendSnapshot.fromJson(Map<String, dynamic> json) =>
      BackendSnapshot(
        apiVersion: (json['apiVersion'] as num?)?.toInt() ?? 1,
        seq: (json['seq'] as num?)?.toInt() ?? 0,
        runtime: BackendRuntimeSnapshot.fromJson(
          json['runtime'] is Map
              ? Map<String, dynamic>.from(json['runtime'] as Map)
              : const <String, dynamic>{},
        ),
        catalog: BackendCatalogSnapshot.fromJson(
          json['catalog'] is Map
              ? Map<String, dynamic>.from(json['catalog'] as Map)
              : const <String, dynamic>{},
        ),
      );

  final int apiVersion;
  final int seq;
  final BackendRuntimeSnapshot runtime;
  final BackendCatalogSnapshot catalog;
}

final class BackendProfileRecord {
  const BackendProfileRecord({
    required this.metadata,
    required this.source,
    required this.revision,
    required this.digest,
  });

  factory BackendProfileRecord.fromJson(Map<String, dynamic> json) =>
      BackendProfileRecord(
        metadata: json['metadata'] is Map
            ? Map<String, dynamic>.from(json['metadata'] as Map)
            : const {},
        source: json['source'] as String? ?? '',
        revision: (json['revision'] as num?)?.toInt() ?? 0,
        digest: json['digest'] as String? ?? '',
      );

  final Map<String, dynamic> metadata;
  final String source;
  final int revision;
  final String digest;
}

final class BackendProviderInspect {
  const BackendProviderInspect({
    required this.format,
    required this.size,
    required this.editable,
  });

  factory BackendProviderInspect.fromJson(Map<String, dynamic> json) =>
      BackendProviderInspect(
        format: json['format'] as String? ?? 'binary',
        size: (json['size'] as num?)?.toInt() ?? 0,
        editable: json['editable'] == true,
      );

  final String format;
  final int size;
  final bool editable;
}

final class BackendLinkSession {
  const BackendLinkSession({
    required this.sessionId,
    required this.url,
    required this.expiresAt,
    this.link,
  });

  factory BackendLinkSession.fromJson(Map<String, dynamic> json) =>
      BackendLinkSession(
        sessionId: json['sessionId'] as String? ?? '',
        url: json['url'] as String? ?? '',
        link: json['link'] as String?,
        expiresAt: DateTime.parse(json['expiresAt'] as String),
      );

  final String sessionId;
  final String url;
  final String? link;
  final DateTime expiresAt;
}

final class BackendIpQualityResult {
  const BackendIpQualityResult({
    required this.quality,
    required this.checkedAt,
  });

  factory BackendIpQualityResult.fromJson(Map<String, dynamic> json) =>
      BackendIpQualityResult(
        quality: json['quality'] is Map
            ? Map<String, dynamic>.from(json['quality'] as Map)
            : const {},
        checkedAt: DateTime.parse(json['checkedAt'] as String),
      );

  final Map<String, dynamic> quality;
  final DateTime checkedAt;
}

/// Typed Go API v1 helpers layered over [BackendClient].
extension BackendClientTypedApi on BackendClient {
  BackendSnapshot get typedSnapshot => BackendSnapshot.fromJson(snapshot);

  Future<BackendCapabilities> capabilities() async =>
      BackendCapabilities.fromJson(
        Map<String, dynamic>.from(
          await request(BackendApiMethod.capabilities) as Map,
        ),
      );

  Future<BackendProfileRecord> getProfile(String profileId) async =>
      BackendProfileRecord.fromJson(await profile(profileId));

  Future<BackendProviderInspect> inspectProvider({
    required String name,
    required String type,
  }) async => BackendProviderInspect.fromJson(
    Map<String, dynamic>.from(
      await request(BackendApiMethod.providerInspect, {
            'name': name,
            'type': type,
          })
          as Map,
    ),
  );

  Future<BackendLinkSession> startLinkSession() async =>
      BackendLinkSession.fromJson(
        Map<String, dynamic>.from(
          await request(BackendApiMethod.linkSessionStart) as Map,
        ),
      );

  Future<BackendLinkSession> getLinkSession(String sessionId) async =>
      BackendLinkSession.fromJson(
        Map<String, dynamic>.from(
          await request(BackendApiMethod.linkSessionGet, {
                'sessionId': sessionId,
              })
              as Map,
        ),
      );

  Future<bool> stopLinkSession(String sessionId) async =>
      await request(BackendApiMethod.linkSessionStop, {
        'sessionId': sessionId,
      }) ==
      true;

  Future<BackendIpQualityResult> getIpQuality(
    String ip, {
    bool refresh = false,
  }) async => BackendIpQualityResult.fromJson(
    Map<String, dynamic>.from(
      await request(BackendApiMethod.ipQualityGet, {
            'ip': ip,
            if (refresh) 'refresh': true,
          })
          as Map,
    ),
  );

  Future<BackendReceipt> selectProfile(String? profileId) async =>
      BackendReceipt.fromJson(
        await command(BackendApiMethod.profileSelect, {'profileId': profileId}),
      );

  Future<BackendReceipt> patchSettings(Map<String, dynamic> patch) async =>
      BackendReceipt.fromJson(
        await command(BackendApiMethod.settingsPatch, {'patch': patch}),
      );

  Future<BackendReceipt> selectProxy({
    required String group,
    required String proxy,
  }) async => BackendReceipt.fromJson(
    await command(BackendApiMethod.proxySelect, {
      'group': group,
      'proxy': proxy,
    }),
  );

  Future<Map<String, dynamic>> inspectProxy(String name) async =>
      Map<String, dynamic>.from(
        await request(BackendApiMethod.proxyInspect, {'name': name}) as Map,
      );

  Future<BackendReceipt> restartNode(String name) async =>
      BackendReceipt.fromJson(
        await command(BackendApiMethod.nodeRestart, {'name': name}),
      );

  Future<BackendReceipt> reselectNode(String name) async =>
      BackendReceipt.fromJson(
        await command(BackendApiMethod.nodeReselect, {'name': name}),
      );

  Future<BackendReceipt> engineCommand(
    String method, [
    Map<String, dynamic> params = const {},
  ]) async => BackendReceipt.fromJson(
    await command(BackendApiMethod.engineCommand, {
      'method': method,
      'params': params,
    }),
  );

  Future<BackendReceipt> startRuntime() async =>
      BackendReceipt.fromJson(await command(BackendApiMethod.runtimeStart));

  Future<BackendReceipt> stopRuntime() async =>
      BackendReceipt.fromJson(await command(BackendApiMethod.runtimeStop));

  Future<BackendReceipt> restartRuntime() async =>
      BackendReceipt.fromJson(await command(BackendApiMethod.runtimeRestart));

  Future<BackendReceipt> applyRuntime() async =>
      BackendReceipt.fromJson(await command(BackendApiMethod.runtimeApply));
}
