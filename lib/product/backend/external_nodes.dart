import 'package:flutter/foundation.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

typedef ExternalNodeScope = ({
  String? instance,
  int? generation,
  String? profile,
  bool running,
});
typedef ExternalNodeStamp = (ExternalNodeScope?, Object?);

/// Canonical human-readable protocol label for built-in external transports.
String externalNodeDisplayType(String type) => switch (type) {
  'byedpi' => 'ByeDPI',
  'soar' => 'Soar',
  'olcrtc' => 'OlcRTC',
  'stormdns' => 'StormDNS',
  'qwdtt' => 'qWDTT',
  'naiveproxy' => 'NaiveProxy',
  _ => type,
};

/// A presentation epoch changes with identity, sleep or startup readiness. A real
/// failure of an awake process must still accept its delay-test result.
class ExternalNodeStatus {
  ExternalNodeStatus(
    this.id, {
    required this.epoch,
    required this.type,
    required this.state,
    required this.sleeping,
    required this.awake,
    required this.starting,
    required this.degraded,
    required this.selectionPending,
    required this.canReselect,
    required this.strategyVerified,
  });
  final String id;
  final Object epoch;
  final String type;
  final String state;
  final bool sleeping;
  final bool awake;
  final bool starting;
  final bool degraded;
  final bool selectionPending;
  final bool canReselect;
  final bool strategyVerified;

  String get displayType => externalNodeDisplayType(type);
}

class ExternalNodes {
  const ExternalNodes({this.scope, this.nodes = const {}});
  final ExternalNodeScope? scope;
  final Map<String, ExternalNodeStatus> nodes;

  ExternalNodeStatus? status(String name) => nodes[name];
  bool sleeping(String name) => nodes[name]?.sleeping == true;
  ExternalNodeStamp stamp(String name) => (scope, nodes[name]?.epoch);
  bool accepts(String name, ExternalNodeStamp stamp) =>
      !sleeping(name) && this.stamp(name) == stamp;
}

final externalNodesProvider =
    NotifierProvider<ExternalNodesProjection, ExternalNodes>(
      ExternalNodesProjection.new,
    );

/// Read-only projection of backend state; never starts or stops a node.
class ExternalNodesProjection extends Notifier<ExternalNodes> {
  @override
  ExternalNodes build() => const ExternalNodes();

  void project({
    required Map runtime,
    required String? profileId,
    required String? appliedProfileId,
    required int viewGeneration,
  }) {
    final scope = (
      instance: runtime['instanceId'] as String?,
      generation: (runtime['appliedGeneration'] as num?)?.toInt(),
      profile: profileId,
      running: runtime['appliedRunning'] == true,
    );
    final coherent =
        profileId != null &&
        profileId == appliedProfileId &&
        scope.generation == viewGeneration &&
        runtime['nodesGeneration'] == scope.generation;
    final nodes = <String, ExternalNodeStatus>{};
    if (coherent) {
      for (final raw in runtime['nodes'] as List? ?? const []) {
        if (raw is! Map) continue;
        final name = raw['name'];
        final id = raw['nodeId'];
        if (name is! String || name.isEmpty || id is! String) continue;
        final type = raw['type'] as String? ?? '';
        final nodeState = raw['state'] as String? ?? '';
        final awake = raw['awake'] == true;
        final starting = nodeState == 'starting';
        final sleeping = nodeState == 'sleeping' && raw['awake'] == false;
        final degraded = nodeState == 'degraded';
        final selectionPending = raw['selectionPending'] == true;
        final canReselect = raw['canReselect'] == true;
        final strategyVerified = raw['strategyVerified'] == true;
        final old = state.scope == scope ? state.nodes[name] : null;
        final sameEpoch =
            old != null &&
            old.id == id &&
            old.sleeping == sleeping &&
            old.awake == awake &&
            old.starting == starting;
        nodes[name] =
            sameEpoch &&
                old.type == type &&
                old.state == nodeState &&
                old.degraded == degraded &&
                old.selectionPending == selectionPending &&
                old.canReselect == canReselect &&
                old.strategyVerified == strategyVerified
            ? old
            : ExternalNodeStatus(
                id,
                epoch: sameEpoch ? old.epoch : Object(),
                type: type,
                state: nodeState,
                sleeping: sleeping,
                awake: awake,
                starting: starting,
                degraded: degraded,
                selectionPending: selectionPending,
                canReselect: canReselect,
                strategyVerified: strategyVerified,
              );
      }
    }
    if (state.scope == scope && mapEquals(state.nodes, nodes)) return;
    state = ExternalNodes(scope: scope, nodes: Map.unmodifiable(nodes));
  }
}
