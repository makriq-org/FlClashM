import '../../clash/lib.dart';
import 'backend_client.dart';

export 'backend_api.dart';
export 'backend_client.dart';
export 'backend_edits.dart';
export 'backend_errors.dart';
export 'profile_refresh.dart';
export 'projection_watcher.dart';
export 'runtime_state.dart';

final backendClient = BackendClient(
  transport: (request) {
    final bridge = clashLib;
    if (bridge == null) {
      throw UnsupportedError('Android backend host is required');
    }
    return bridge.invokeBackend(request);
  },
  events: clashLib?.backendEvents ?? const Stream.empty(),
  reconnects: clashLib?.backendReconnects,
);
