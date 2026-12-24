package main

import (
	"context"
	"encoding/json"
	"errors"

	prepare "core/backend/compile"
	"core/profilecodec"
)

// Definitions come only from the applied private config or a trusted engine
// provider cache; the UI supplies a name, never a file path or a URL to fetch.
func readBackendProxyDefinition(ctx context.Context, name string) (map[string]any, error) {
	if engine.Connected() {
		if def, err := engine.ProxyDefinition(ctx, name); err == nil && len(def) > 0 {
			return def, nil
		}
	}

	runLock.RLock()
	proxies := proxiesWithDescriptions()
	proxyMap, _ := proxies[name].(map[string]any)
	encoded, err := json.Marshal(currentRuntimeRawConfig)
	runLock.RUnlock()
	if proxyMap == nil {
		return nil, errors.New("proxy not found")
	}
	if err != nil {
		return nil, err
	}
	provider, _ := proxyMap["provider-name"].(string)

	var cfg map[string]any
	if err = json.Unmarshal(encoded, &cfg); err != nil {
		return nil, err
	}
	definitions, _ := cfg["proxies"].([]any)
	override := map[string]any{}
	if provider != "" {
		providers, _ := cfg["proxy-providers"].(map[string]any)
		mapping, _ := providers[provider].(map[string]any)
		if mapping == nil {
			return nil, errors.New("provider definition unavailable")
		}
		if value, ok := mapping["override"].(map[string]any); ok {
			override = value
		}
		if override["proxy-name"] != nil || override["override-expr"] != nil {
			return nil, errors.New("provider name rewrite cannot be exported")
		}
		if mapping["type"] == "inline" {
			definitions, _ = mapping["payload"].([]any)
		} else {
			data, err := readBackendProviderResource(ctx, provider, "proxy")
			if err != nil {
				return nil, err
			}
			parsed, err := prepare.ParseProfile(string(data))
			if err != nil {
				var values []any
				for _, group := range profilecodec.DecodeLinks([]string{string(data)}) {
					for _, item := range group {
						values = append(values, item)
					}
				}
				definitions = values
			} else {
				definitions, _ = parsed["proxies"].([]any)
			}
		}
	}
	prefix, _ := override["additional-prefix"].(string)
	suffix, _ := override["additional-suffix"].(string)
	for _, value := range definitions {
		definition, ok := value.(map[string]any)
		if !ok {
			if obj, yes := value.(prepare.Object); yes {
				definition = map[string]any(obj)
			}
		}
		rawName, _ := definition["name"].(string)
		if prefix+rawName+suffix != name {
			continue
		}
		for _, key := range []string{"tfo", "mptcp", "udp", "udp-over-tcp", "up", "down", "dialer-proxy", "skip-cert-verify", "name-cert-verify", "interface-name", "routing-mark", "ip-version"} {
			if value, ok := override[key]; ok {
				definition[key] = value
			}
		}
		definition["name"] = name
		return definition, nil
	}
	return nil, errors.New("proxy definition unavailable")
}

// inspectBackendProxy reads read-only live runtime metadata for any proxy or group.
func inspectBackendProxy(_ context.Context, name string) (map[string]any, error) {
	if name == "" {
		return nil, errors.New("proxy name is required")
	}
	runLock.RLock()
	proxies := proxiesWithDescriptions()
	proxyDescMu.RLock()
	serverDesc := proxyDescriptions[name]
	proxyDescMu.RUnlock()
	runLock.RUnlock()

	rawItem, ok := proxies[name]
	if !ok || rawItem == nil {
		return nil, errors.New("proxy not found")
	}
	raw, err := json.Marshal(rawItem)
	if err != nil {
		return nil, err
	}
	var item map[string]any
	if err := json.Unmarshal(raw, &item); err != nil {
		return nil, err
	}
	if serverDesc != "" {
		item["serverDescription"] = serverDesc
	}
	if all, ok := item["all"].([]any); ok {
		item["membersCount"] = len(all)
		delete(item, "all")
	}
	if history, ok := item["history"].([]any); ok && len(history) > 10 {
		item["history"] = history[len(history)-10:]
	}
	delete(item, "extra")
	item["activeConnections"] = engine.ActiveConnectionsForProxy(name)
	return item, nil
}
