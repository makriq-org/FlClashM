package compile

import (
	"fmt"
	"strings"
)

// AppIsolationSettingKey mirrors the Dart owned-setting key. The engine never
// sees tun.app-isolation: the compiled mode belongs to the Android host.
const AppIsolationSettingKey = "clash.tun.app-isolation"

const appIsolationField = "app-isolation"

// AppIsolation modes accepted from a profile or the local setting.
const (
	AppIsolationOff      = "off"
	AppIsolationBalanced = "balanced"
	AppIsolationStrict   = "strict"
)

func validAppIsolation(value string) bool {
	switch value {
	case AppIsolationOff, AppIsolationBalanced, AppIsolationStrict:
		return true
	}
	return false
}

// parseAppIsolation validates one declared value. A non-string or unknown
// value fails compilation instead of silently weakening protection.
func parseAppIsolation(value any, field string) (string, error) {
	text, ok := value.(string)
	if !ok {
		return "", fmt.Errorf("%s must be off, balanced or strict", field)
	}
	mode := strings.ToLower(strings.TrimSpace(text))
	if !validAppIsolation(mode) {
		return "", fmt.Errorf("%s must be off, balanced or strict, not %q", field, text)
	}
	return mode, nil
}

// resolveAppIsolation picks the Android host mode and strips the client-only
// key from both the engine config and the resolved patch.
func (c *Compiler) resolveAppIsolation(config, patch, settings Object, override bool) (Object, error) {
	android := c.Capabilities.Platform == "android"
	var rawProfile any
	var profilePresent bool
	if tun, ok := asObject(config["tun"]); ok {
		rawProfile, profilePresent = tun[appIsolationField]
		delete(tun, appIsolationField)
	}
	var rawLocal any
	var localPresent bool
	if patchTun, ok := asObject(patch["tun"]); ok {
		rawLocal, localPresent = patchTun[appIsolationField]
		delete(patchTun, appIsolationField)
	}

	profileWins := profilePresent && !override && !ownsSetting(settings, AppIsolationSettingKey)
	mode, source := AppIsolationBalanced, "default"
	if profileWins {
		profileMode, err := parseAppIsolation(rawProfile, "tun.app-isolation")
		if err != nil {
			if !android {
				return Object{}, nil
			}
			return nil, err
		}
		mode, source = profileMode, "profile"
	} else if localPresent && rawLocal != nil {
		localMode, err := parseAppIsolation(rawLocal, "tun.app-isolation")
		if err != nil {
			if !android {
				return Object{}, nil
			}
			return nil, err
		}
		mode, source = localMode, "user"
	}
	if !android {
		return Object{}, nil
	}
	return Object{"mode": mode, "source": source}, nil
}

// hasExplicitAppAccessRules reports whether the user or profile configured
// per-app split-tunneling rules (as opposed to only self-bypass).
func hasExplicitAppAccessRules(access Object, profileAccess Object) bool {
	if profileAccess != nil {
		return true
	}
	if access["enable"] != true {
		return false
	}
	if text(access["mode"]) == "acceptSelected" {
		return true
	}
	return len(list(access["rejectList"])) > 0
}
