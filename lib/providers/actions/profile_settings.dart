part of '../action.dart';

typedef ProfileSettingsSource = ({
  String? id,
  DateTime? updatedAt,
  ProfileType? type,
  ExtendType? extendType,
});

ProfileSettingsSource profileSettingsSourceOf(Profile? profile) => (
  id: profile?.id,
  updatedAt: profile?.lastUpdateDate,
  type: profile?.type,
  extendType: profile?.extendType,
);

/// The current subscription's or file's config keys become the app's
/// settings on every update and switch (see [syncProfileSettings]); a custom
/// profile has no file and a scripted one may rewrite the keys, so both skip.
@Riverpod(keepAlive: true)
class ProfileSettingsAction extends _$ProfileSettingsAction {
  CoreController get _core => ref.read(coreHandlerProvider);

  int _generation = 0;

  @override
  LogLevel? build() {
    ref.listen(
      currentProfileProvider.select(profileSettingsSourceOf),
      (_, next) => scheduleMicrotask(() => unawaited(apply(next))),
    );
    scheduleMicrotask(
      () => unawaited(
        apply(profileSettingsSourceOf(ref.read(currentProfileProvider))),
      ),
    );
    return null;
  }

  Future<void> takeOverAppIsolation(String key) async {
    final source = profileSettingsSourceOf(ref.read(currentProfileProvider));
    final id = source.id;
    if (id == null) return;
    await ref
        .read(managedSettingsActionProvider.notifier)
        .confirmTakeOver(
          key,
          apply: () async =>
              await globalState.safeRun(
                () => _saveIsolationOwnership(key, id, source),
              ) ??
              false,
        );
  }

  Future<bool> _saveIsolationOwnership(
    String key,
    String id,
    ProfileSettingsSource source,
  ) async {
    await frontendSettingsStore.flush();
    await backendClient.refresh();
    final revision = backendClient.catalogRevision;
    final settings = backendClient.sourceSettings;
    if (!ref.mounted || revision == 0 || settings['currentProfileId'] != id) {
      return false;
    }
    final base = (await _core.getProfileBase(id)).base;
    if (!ref.mounted ||
        source != profileSettingsSourceOf(ref.read(currentProfileProvider)) ||
        !base.present.contains('tun.app-isolation')) {
      return false;
    }
    final app = settings['appSetting'];
    final owned = app is Map ? app['ownedSettings'] : null;
    final override = app is Map && app['overrideNetworkSettings'] == true;
    final local = ref.read(patchClashConfigProvider).tun.appIsolation;
    final mode = override
        ? local
        : profileAppIsolationMode(base.config) ?? local;
    await backendClient.command('settings.patch', {
      'expectedRevision': revision,
      'patch': {
        'appSetting': {
          'ownedSettings': [
            ...{if (owned is List) ...owned.whereType<String>(), key},
          ],
        },
        'patchClashConfig': {
          'tun': {'app-isolation': mode.name},
        },
      },
    });
    return true;
  }

  Future<void> apply(ProfileSettingsSource source) async {
    final generation = ++_generation;
    state = null;
    ref.read(profileAppIsolationProvider.notifier).set(null);
    final id = source.id;
    if (id == null ||
        source.type == ProfileType.custom ||
        source.extendType == ExtendType.script) {
      ref.read(managedClashKeysProvider.notifier).set(const {});
      return;
    }
    final ProfileBase base;
    try {
      base = (await _core.getProfileBase(id)).base;
    } catch (error) {
      commonPrint.log(
        'profile $id settings not read: ${compactError(error)}',
        logLevel: LogLevel.warning,
      );
      return;
    }
    if (generation != _generation) {
      return;
    }
    state = LogLevel.values.asNameMap()[base.config['log-level']];
    ref
        .read(managedClashKeysProvider.notifier)
        .set(managedClashKeysOf(base.present));
    ref
        .read(profileAppIsolationProvider.notifier)
        .set(profileAppIsolationMode(base.config));
  }
}
