import 'dart:io';

import 'package:device_info_plus/device_info_plus.dart';
import 'package:flclashx/common/boot_record.dart';
import 'package:flclashx/plugins/app.dart';
import 'package:flutter/services.dart';

bool isTelevision(Iterable<String> systemFeatures) => systemFeatures.any(
  const {
    'android.hardware.type.television',
    'android.software.leanback',
  }.contains,
);

class System {
  static System? _instance;
  bool _isTV = false;

  System._internal();

  factory System() {
    _instance ??= System._internal();
    return _instance!;
  }

  bool get isDesktop => false;

  bool get isWindows => false;

  bool get isMacOS => false;

  bool get isAndroid => Platform.isAndroid;

  bool get isLinux => false;

  bool get isTV => _isTV;

  Future<int> init() async {
    final deviceInfo = await DeviceInfoPlugin().deviceInfo;
    if (deviceInfo is AndroidDeviceInfo) {
      _isTV = isTelevision(deviceInfo.systemFeatures);
      return deviceInfo.version.sdkInt;
    }
    _isTV = false;
    return 0;
  }

  Future<AppExitInfo?> lastExitInfo() async {
    if (!isAndroid) return null;
    return app?.getLastExitInfo();
  }

  Future<void> back() async {
    await app?.moveTaskToBack();
  }

  Future<void> exit() async {
    if (isAndroid) {
      await SystemNavigator.pop();
    }
  }
}

final system = System();
