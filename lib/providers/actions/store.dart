part of '../action.dart';

@Riverpod(keepAlive: true)
class StoreAction extends _$StoreAction {
  Timer? _saveTimer;

  @override
  void build() {
    ref.onDispose(() {
      _saveTimer?.cancel();
      _saveTimer = null;
    });
  }

  Future<void> shakingStore() async {
    await backendClient.command('storage.collect');
  }

  void savePreferencesDebounce() {
    _saveTimer?.cancel();
    _saveTimer = Timer(const Duration(milliseconds: 150), () {
      _saveTimer = null;
      unawaited(
        globalState.safeRun(
          () => frontendSettingsStore.save(ref.read(configProvider)),
        ),
      );
    });
  }

  Future<void> handleClear({bool everything = false}) async {
    await backendClient.command(
      everything ? 'data.reset' : 'storage.clearCache',
    );
  }
}
