import 'package:flutter/foundation.dart';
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

@immutable
final class NetworkScenarioRule {
  const NetworkScenarioRule({
    required this.id,
    required this.enabled,
    required this.transport,
    this.ssid = '',
    required this.action,
    this.profileId = '',
    this.group = '',
    this.proxy = '',
  });

  factory NetworkScenarioRule.fromJson(Map<String, dynamic> json) =>
      NetworkScenarioRule(
        id: json['id'] as String? ?? '',
        enabled: json['enabled'] != false,
        transport: json['transport'] as String? ?? 'any',
        ssid: json['ssid'] as String? ?? '',
        action: json['action'] as String? ?? 'suspend',
        profileId: json['profileId'] as String? ?? '',
        group: json['group'] as String? ?? '',
        proxy: json['proxy'] as String? ?? '',
      );

  final String id;
  final bool enabled;
  final String transport;
  final String ssid;
  final String action;
  final String profileId;
  final String group;
  final String proxy;

  NetworkScenarioRule copyWith({
    bool? enabled,
    String? transport,
    String? ssid,
    String? action,
    String? profileId,
    String? group,
    String? proxy,
  }) => NetworkScenarioRule(
    id: id,
    enabled: enabled ?? this.enabled,
    transport: transport ?? this.transport,
    ssid: ssid ?? this.ssid,
    action: action ?? this.action,
    profileId: profileId ?? this.profileId,
    group: group ?? this.group,
    proxy: proxy ?? this.proxy,
  );

  Map<String, dynamic> toJson() => {
    'id': id,
    'enabled': enabled,
    'transport': transport,
    if (ssid.isNotEmpty) 'ssid': ssid,
    'action': action,
    if (profileId.isNotEmpty) 'profileId': profileId,
    if (group.isNotEmpty) 'group': group,
    if (proxy.isNotEmpty) 'proxy': proxy,
  };

  @override
  bool operator ==(Object other) =>
      other is NetworkScenarioRule &&
      other.id == id &&
      other.enabled == enabled &&
      other.transport == transport &&
      other.ssid == ssid &&
      other.action == action &&
      other.profileId == profileId &&
      other.group == group &&
      other.proxy == proxy;

  @override
  int get hashCode =>
      Object.hash(id, enabled, transport, ssid, action, profileId, group, proxy);
}

final networkRulesProvider =
    NotifierProvider<NetworkRulesProjection, List<NetworkScenarioRule>>(
      NetworkRulesProjection.new,
    );

class NetworkRulesProjection extends Notifier<List<NetworkScenarioRule>> {
  @override
  List<NetworkScenarioRule> build() => const [];

  void project(Object? raw) {
    final next = <NetworkScenarioRule>[
      if (raw is List)
        for (final item in raw)
          if (item is Map)
            NetworkScenarioRule.fromJson(Map<String, dynamic>.from(item)),
    ];
    if (listEquals(state, next)) return;
    state = List.unmodifiable(next);
  }
}
