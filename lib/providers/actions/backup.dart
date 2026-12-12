part of '../action.dart';

typedef BackupDelivery = Future<bool> Function(String archivePath);

/// Returns the archive to restore, or null when the user backed out. A source
/// that downloads writes to [downloadPath], which is removed afterwards.
typedef BackupFetch = Future<String?> Function(String downloadPath);

typedef BackupPasswordPrompt = Future<String?> Function({bool invalid});

@Riverpod(keepAlive: true)
class BackupAction extends _$BackupAction {
  @override
  void build() {}

  Future<bool> backup(BackupDelivery deliver, {String? password}) {
    return _withWorkDir((workDir) async {
      return deliver(await _createArchive(workDir, password: password));
    });
  }

  Future<bool> restore(
    RestoreOption option,
    BackupFetch fetch, {
    BackupPasswordPrompt? askPassword,
  }) {
    return _withWorkDir((workDir) async {
      final path = await fetch(join(workDir, 'download.zip'));
      if (path == null) return false;
      final token = await backendClient.upload(await File(path).readAsBytes());
      try {
        String? password;
        while (true) {
          try {
            await backendClient.command('backup.restore', {
              'token': token,
              'onlyProfiles': option == RestoreOption.onlyProfiles,
              'replace':
                  ref.read(appSettingProvider).restoreStrategy ==
                  RestoreStrategy.override,
              if (password != null && password.isNotEmpty) 'password': password,
            });
            break;
          } on BackendException catch (error) {
            final needsPassword = error.code == 'password_required';
            final wrongPassword = error.code == 'invalid_password';
            if ((needsPassword || wrongPassword) && askPassword != null) {
              password = await askPassword(invalid: wrongPassword);
              if (password == null || password.isEmpty) {
                return false;
              }
              continue;
            }
            rethrow;
          }
        }
      } finally {
        await backendClient.discardBlob(token);
      }
      return true;
    });
  }

  Future<bool> _withWorkDir(Future<bool> Function(String workDir) run) async {
    final workDir = Directory(join(await appPath.tempPath, 'backup$uniqueId'));
    await workDir.create(recursive: true);
    try {
      return await run(workDir.path);
    } finally {
      await workDir.safeDelete(recursive: true);
      await _discardLegacyStaging();
    }
  }

  /// Earlier versions staged restores in the home directory and never removed
  /// the downloaded archive.
  Future<void> _discardLegacyStaging() async {
    final homeDirPath = await appPath.homeDirPath;
    await File(join(homeDirPath, 'backup.zip')).safeDelete();
    await Directory(join(homeDirPath, 'restore')).safeDelete(recursive: true);
  }

  Future<String> _createArchive(String workDir, {String? password}) async {
    final receipt = await backendClient.command('backup.export', {
      if (password != null && password.isNotEmpty) 'password': password,
    });
    final blob = receipt['blob'] as Map;
    try {
      final path = join(workDir, 'backup.zip');
      await File(path).writeAsBytes(
        await backendClient.download(
          blob['token'] as String,
          (blob['size'] as num).toInt(),
        ),
      );
      return path;
    } finally {
      await backendClient.discardBlob(blob['token'] as String);
    }
  }
}
