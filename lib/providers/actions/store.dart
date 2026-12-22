part of '../action.dart';

@Riverpod(keepAlive: true)
class StoreAction extends _$StoreAction {
  Timer? _saveTimer;

  @override
  void build() {
    ref.onDispose(() {
      if (_saveTimer != null) {
        _saveTimer?.cancel();
        _saveTimer = null;
        frontendSettingsStore.clearPending();
      }
    });
  }

  Future<void> shakingStore() async {
    await backendClient.command('storage.collect');
  }

  void savePreferencesDebounce() {
    frontendSettingsStore.markPending();
    _saveTimer?.cancel();
    _saveTimer = Timer(const Duration(milliseconds: 150), () {
      _saveTimer = null;
      final config = ref.read(configProvider);
      unawaited(
        globalState.safeRun(() => frontendSettingsStore.save(config)),
      );
    });
  }

  Future<void> handleClear({bool everything = false}) async {
    await backendClient.command(
      everything ? 'data.reset' : 'storage.clearCache',
    );
  }
}
