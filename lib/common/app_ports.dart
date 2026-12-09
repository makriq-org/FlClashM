import 'package:flclashx/models/models.dart';

abstract interface class NotificationPort {
  /// False when the system will not show it, so the caller says it another way.
  Future<bool> show({
    required String title,
    required String body,
    required String channelName,
    String? url,
  });
}

abstract interface class NavigationPort {
  List<NavigationItem> getItems({bool openLogs, bool hasProxies, bool simple});
}

NavigationPort? navigationPort;
NotificationPort? notificationPort;
