import 'package:flclashx/common/common.dart';
import 'package:flclashx/models/models.dart';
import 'package:path/path.dart';

/// Archive entries mirror the data directory, so an entry name is also the
/// file's path relative to the home directory.
abstract final class BackupEntries {
  static String profile(Object id) => '$profilesDirectoryName/$id.yaml';

  static String script(Object id) => 'scripts/$id.js';

  static String provider(ClashProvider provider) =>
      '$providersDirectoryName/$rulesProviderDirectoryName/${provider.fileName}';

  static String resolve(String root, String entry) {
    return joinAll([root, ...posix.split(entry)]);
  }
}
