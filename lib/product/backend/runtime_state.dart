import 'package:flutter_riverpod/flutter_riverpod.dart';

/// Read-only projection of Go runtime On-Demand suspension state.
final runtimeSuspendedProvider =
    NotifierProvider<RuntimeSuspendedProjection, bool>(
      RuntimeSuspendedProjection.new,
    );

class RuntimeSuspendedProjection extends Notifier<bool> {
  @override
  bool build() => false;

  void project({required bool suspended}) {
    if (state == suspended) return;
    state = suspended;
  }
}

/// Read-only projection of the active physical network transport reported by Go.
final currentNetworkTransportProvider =
    NotifierProvider<NetworkTransportProjection, String>(
      NetworkTransportProjection.new,
    );

class NetworkTransportProjection extends Notifier<String> {
  @override
  String build() => 'none';

  void project(String transport) {
    if (state == transport) return;
    state = transport;
  }
}
