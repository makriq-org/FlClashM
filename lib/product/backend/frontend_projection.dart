import 'dart:async';

import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../common/common.dart';
import '../../database/database.dart';
import '../../enum/enum.dart';
import '../../models/models.dart';
import '../../providers/providers.dart';
import 'backend.dart';
import 'external_nodes.dart';
import 'frontend_settings.dart';

class FrontendProjection {
  ProviderContainer? _container;
  StreamSubscription<void>? _events;
  Future<void> _tail = Future.value();
  Timer? _ticker;
  var _configs = FrontendConfigCache();
  Config? _presentedConfig;
  var _hostVisibility = HostVisibilityProjection();
  final _watcher = ProjectionWatcher();
  void attach(ProviderContainer container) {
    _container = container;
    _configs = FrontendConfigCache();
    _presentedConfig = null;
    _hostVisibility.dispose();
    _hostVisibility = HostVisibilityProjection(
      onError: (error) => commonPrint.log('Backend visibility: $error'),
    );
    frontendSettingsStore.onSettled = () => unawaited(
      refresh().catchError((Object error) {
        commonPrint.log('Backend read-back: $error');
      }),
    );
    unawaited(_events?.cancel());
    _events = backendClient.changeNotifications.listen((_) {
      unawaited(
        refresh().catchError((Object error) {
          commonPrint.log('Backend projection: $error');
        }),
      );
    });
    _ticker?.cancel();
    // Presentation clock only; never schedules subscription/runtime work.
    _ticker = Timer.periodic(
      const Duration(seconds: 1),
      (_) => _runtime(periodic: true),
    );
  }

  /// Releases subscriptions and timers bound to the attached container.
  void detach() {
    _ticker?.cancel();
    _ticker = null;
    unawaited(_events?.cancel());
    _events = null;
    _hostVisibility.dispose();
    _container = null;
  }

  /// Called when the app returns to the foreground so runtime duration and
  /// traffic resume immediately without waiting for the next timer tick.
  void syncRuntime() => _runtime();

  void _runtime({bool periodic = false}) {
    final c = _container;
    if (c == null) return;
    final visible = c.read(appVisibleProvider);
    if (periodic && !visible) return;
    final runtime = backendClient.runtime;
    final running = runtime['appliedRunning'] == true;
    final desiredRunning = runtime['desiredRunning'] == true;
    final suspended = runtime['suspended'] == true;
    final ssidRaw = runtime['networkSsid'];
    final ssid = ssidRaw is String && ssidRaw.isNotEmpty ? ssidRaw : null;
    final transportRaw = runtime['networkTransport'];
    final transport = transportRaw is String && transportRaw.isNotEmpty
        ? transportRaw
        : 'none';
    final timestamp = runtime['startedAt'];
    final started = timestamp is num
        ? DateTime.fromMillisecondsSinceEpoch(timestamp.toInt())
        : null;
    c.read(runtimeSuspendedProvider.notifier).project(suspended: suspended);
    c.read(currentNetworkTransportProvider.notifier).project(transport);
    c.read(currentSSIDProvider.notifier).value = ssid;
    final active = running || (desiredRunning && suspended);
    c.read(runTimeProvider.notifier).value = active
        ? (started == null
              ? 0
              : DateTime.now().difference(started).inMilliseconds)
        : null;
    c.read(coreStatusProvider.notifier).value = CoreStatus.connected;
    if (running &&
        !suspended &&
        visible &&
        c.read(currentPageLabelProvider) == PageLabel.dashboard) {
      unawaited(c.read(commonActionProvider.notifier).updateTraffic());
    }
  }

  Future<void> refresh() {
    final run = _tail.then((_) async {
      final c = _container;
      if (c == null) return;
      await database.refreshFromGo(ifChanged: true);
      final config = _configs.read(backendClient);
      frontendSettingsStore.projecting = true;
      try {
        if (!frontendSettingsStore.pending &&
            (_presentedConfig != config || c.read(configProvider) != config)) {
          frontendSettingsStore.project(config);
          writeConfig(c, config);
          _presentedConfig = config;
        }
        _runtime();
      } finally {
        frontendSettingsStore.projecting = false;
      }
      c
          .read(networkRulesProvider.notifier)
          .project(backendClient.networkRulesSetting);
      c
          .read(appliedMixedPortProvider.notifier)
          .project(backendClient.appliedMixedPort);
      final runtime = backendClient.runtime;
      final appliedProfileId = backendClient.appliedProfileId;
      c
          .read(externalNodesProvider.notifier)
          .project(
            runtime: runtime,
            profileId: config.currentProfileId,
            appliedProfileId: appliedProfileId,
            viewGeneration: backendClient.runtimeViewGeneration,
          );
      final instance = runtime['instanceId'] as String?;
      _hostVisibility.synchronize(instance, () async {
        // A replacement service starts with presentation events and logs disabled.
        final core = c.read(coreHandlerProvider);
        await core.syncHostActive(c.read(appVisibleProvider));
        if (c.read(appSettingProvider).openLogs) {
          await core.syncStartLog();
        }
      });
      final changed = _watcher.observe(
        profileId: config.currentProfileId,
        appliedProfileId: appliedProfileId,
        generation: (runtime['appliedGeneration'] as num?)?.toInt(),
      );
      final needGroups =
          changed != ProjectionChange.none || c.read(groupsProvider).isEmpty;
      final needProviders =
          needGroups || c.read(providersProvider.notifier).needsSync;
      if (needGroups || needProviders) {
        if (changed == ProjectionChange.profile) {
          c.read(delayDataSourceProvider.notifier).value = {};
          c.read(requestsProvider.notifier).value = FixedList(
            maxRequestsLength,
          );
          c.read(requestCountProvider.notifier).value = 0;
          c.read(dnsQueriesProvider.notifier).value = FixedList(
            maxDnsQueriesLength,
          );
          c.read(dnsQueryCountProvider.notifier).value = 0;
          c.read(logsProvider.notifier).value = FixedList(maxLogsLength);
        }
        await Future.wait([
          if (needGroups) c.read(proxiesActionProvider.notifier).updateGroups(),
          if (needProviders) c.read(providersProvider.notifier).syncProviders(),
        ]);
      }
    });
    _tail = run.then<void>((_) {}, onError: (Object _) {});
    return run;
  }
}

final frontendProjection = FrontendProjection();
