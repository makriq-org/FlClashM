package service

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"slices"
	"strconv"
	"strings"
	"time"

	"core/backend"
	"core/backend/compile"
	"core/backend/profiles"
)

func (a *App) perform(ctx context.Context, method string, params json.RawMessage, operationID string) (Receipt, error) {
	result := Receipt{}
	if err := ctx.Err(); err != nil {
		return result, err
	}
	apply := false
	switch method {
	case "authoring.copyProxy":
		return a.copyProxy(ctx, params)
	case "provider.export", "authoring.resource.export":
		return a.exportResource(ctx, method, params)
	case "storage.clearCache", "storage.collect", "profile.clearCache":
		return a.cacheCommand(ctx, method, params, operationID)
	case "authoring.replace":
		var err error
		result, err = a.replaceAuthoring(ctx, params, operationID)
		if err != nil {
			return result, err
		}
		if result.RuntimeOperationID != "" {
			return result, nil
		}
		apply = true
	case "authoring.import":
		var err error
		result, err = a.importAuthoring(ctx, params)
		if err != nil {
			return result, err
		}
		apply = a.isCurrent(result.ProfileID)
	case "resource.put", "resource.refresh", "authoring.resource.update":
		var err error
		result, err = a.resourceMutation(ctx, method, params)
		if err != nil {
			return result, err
		}
		apply = true
	case "profile.render":
		var p struct {
			ProfileID  string `json:"profileId"`
			CountsOnly bool   `json:"countsOnly"`
			Format     string `json:"format"`
		}
		if err := decodeParams(params, &p); err != nil {
			return result, err
		}
		blob, err := a.renderProfile(ctx, p.ProfileID, p.CountsOnly, p.Format)
		if err != nil {
			return result, err
		}
		return Receipt{Blob: &blob, ProfileID: p.ProfileID, Revision: a.profiles.Snapshot().Revision}, nil
	case "data.reset":
		if err := decodeParams(params, &struct{}{}); err != nil {
			return result, err
		}
		if !a.resetting.CompareAndSwap(false, true) {
			return result, errors.New("data reset in progress")
		}
		defer a.resetting.Store(false)
		a.operations.mu.Lock()
		var pending []*operation
		for id, op := range a.operations.running {
			if id != operationID {
				op.cancel()
				pending = append(pending, op)
			}
		}
		a.operations.mu.Unlock()
		for _, op := range pending {
			select {
			case <-op.done:
			case <-ctx.Done():
				return result, ctx.Err()
			}
		}
		a.runtimeMu.Lock()
		defer a.runtimeMu.Unlock()
		if err := a.operations.disableBootstrap(); err != nil {
			return result, err
		}
		receipt, err := a.runtime.Submit(backend.Request{APIVersion: backend.APIVersion, OperationID: runtimeID(operationID), Method: "forget"})
		if err != nil {
			return result, err
		}
		completed, err := a.runtime.Await(ctx, receipt.OperationID)
		if err != nil {
			return result, err
		}
		if completed.Status != "succeeded" {
			return result, errors.New(completed.Error)
		}
		if err = a.profiles.Reset(); err != nil {
			return result, err
		}
		if err = a.clearProfileArtifacts(); err != nil {
			return result, err
		}
		a.noticeMu.Lock()
		a.operations.mu.Lock()
		cleared := a.operations.document
		cleared.SubscriptionNotices = nil
		err = a.operations.saveLocked(cleared)
		a.operations.mu.Unlock()
		a.noticeMu.Unlock()
		if err != nil {
			return result, err
		}
		a.presentationMu.Lock()
		a.presentationGeneration = 0
		a.presentationMu.Unlock()
		result.RuntimeOperationID = receipt.OperationID
		return result, nil
	case "ui.detach":
		// The host reports that no UI remains bound. It never changes VPN
		// intent; the coordinator releases nodes kept only for latency checks.
		if err := decodeParams(params, &struct{}{}); err != nil {
			return result, err
		}
		sequence, _ := ctx.Value(uiSequenceKey{}).(uint64)
		return result, a.runtime.SetUISession(false, sequence)
	case "ui.attach":
		var request struct {
			Restore bool `json:"restore"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		sequence, _ := ctx.Value(uiSequenceKey{}).(uint64)
		if err := a.runtime.SetUISession(true, sequence); err != nil {
			return result, err
		}
		catalog := a.profiles.Snapshot()
		var app struct {
			AutoRun bool `json:"autoRun"`
		}
		_ = json.Unmarshal(catalog.Settings["appSetting"], &app)
		snapshot := a.runtime.Snapshot()
		if snapshot.DesiredRunning {
			return result, nil
		}
		var id string
		_ = json.Unmarshal(catalog.Settings["currentProfileId"], &id)
		if _, err := a.profiles.Get(id); err != nil {
			return result, nil
		}
		if !app.AutoRun || request.Restore {
			// Opening the UI prepares nodes for latency checks without requesting
			// VPN permission or persisting an intent to connect after process death.
			if err := a.ensureCurrentSource(ctx); err != nil {
				return result, err
			}
			input, err := a.captureInput()
			if err != nil {
				return result, err
			}
			receipt, err := a.runtime.SubmitAtGeneration(backend.Request{APIVersion: backend.APIVersion, OperationID: runtimeID(operationID), Method: "warm", Input: input}, snapshot.Generation)
			if errors.Is(err, backend.ErrSuperseded) {
				return result, nil
			}
			result.RuntimeOperationID = receipt.OperationID
			return result, err
		}
		if permissions, ok := a.platform.(backend.VPNPermissionReader); ok && a.requiresVPN() {
			granted, err := permissions.VPNPermission(ctx)
			if err != nil {
				return result, err
			}
			if !granted {
				result.PermissionRequired = true
				return result, nil
			}
		}
		if err := a.ensureCurrentSource(ctx); err != nil {
			return result, err
		}
		input, err := a.captureInput()
		if err != nil {
			return result, err
		}
		receipt, err := a.runtime.SubmitAtGeneration(backend.Request{APIVersion: backend.APIVersion, OperationID: runtimeID(operationID), Method: "connect", Input: input}, snapshot.Generation)
		if errors.Is(err, backend.ErrSuperseded) {
			return result, nil
		}
		result.RuntimeOperationID = receipt.OperationID
		return result, err

	case "profile.export":
		var request struct {
			ProfileID string `json:"profileId"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		record, err := a.profiles.Get(request.ProfileID)
		if err != nil {
			return result, err
		}
		if string(record.Metadata["type"]) == `"custom"` {
			blob, err := a.renderProfile(ctx, request.ProfileID, false, "")
			return Receipt{Blob: &blob, ProfileID: request.ProfileID, Revision: record.Revision}, err
		}
		blob, err := a.newBlob()
		if err != nil {
			return result, err
		}
		_, err = a.writeBlob(ctx, blob.Token, func(writer io.Writer) error { _, err := io.Copy(writer, strings.NewReader(record.Source)); return err })
		if err != nil {
			return result, err
		}
		blob.Size = int64(len(record.Source))
		result.Blob = &blob
		result.ProfileID = request.ProfileID
		result.Revision = record.Revision
		return result, ctx.Err()
	case "backup.export":
		var request struct {
			Password string `json:"password"`
		}
		if len(params) > 0 {
			if err := decodeParams(params, &request); err != nil {
				return result, err
			}
		}
		blob, err := a.exportBackup(ctx, request.Password)
		result.Blob = &blob
		return result, err
	case "backup.restore":
		var request struct {
			Token        string `json:"token"`
			OnlyProfiles bool   `json:"onlyProfiles"`
			Replace      bool   `json:"replace"`
			Password     string `json:"password"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		runtimeID, err := a.restoreBackup(ctx, request.Token, request.OnlyProfiles, request.Replace, request.Password)
		result.RuntimeOperationID = runtimeID
		result.Revision = a.profiles.Snapshot().Revision
		return result, err
	case "profile.import.file":
		var request struct {
			AgeSecretKey     string          `json:"ageSecretKey"`
			Token            string          `json:"token"`
			Metadata         profiles.Object `json:"metadata"`
			Select           bool            `json:"select"`
			ExpectedRevision uint64          `json:"expectedRevision"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Metadata == nil {
			return result, errors.New("profile metadata is required")
		}
		name, err := a.blobPath(request.Token)
		if err != nil {
			return result, err
		}
		source, err := readBounded(name, profiles.MaxProfileBytes)
		if err != nil {
			return result, err
		}
		decoded, err := a.readSource(ctx, sourceParams{Source: string(source), AgeSecretKey: request.AgeSecretKey})
		if err != nil {
			return result, err
		}
		if request.AgeSecretKey != "" {
			request.Metadata["ageSecretKey"] = jsonValue(request.AgeSecretKey)
		}
		nested, _ := json.Marshal(map[string]any{"metadata": request.Metadata, "source": decoded, "select": request.Select, "expectedRevision": request.ExpectedRevision})
		return a.perform(ctx, "profile.put", nested, operationID)
	case "settings.patch":
		var request struct {
			Patch            profiles.Object `json:"patch"`
			ExpectedRevision uint64          `json:"expectedRevision"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Patch == nil {
			return result, errors.New("settings patch is required")
		}
		closeBefore := appCloseConnections(a.profiles.Snapshot().Settings["appSetting"])
		ownershipChanged, err := a.patchSettingsWithOwnershipChange(ctx, request.Patch, request.ExpectedRevision)
		if err != nil {
			return result, err
		}
		apply = ownershipChanged
		for key := range request.Patch {
			switch key {
			case "patchClashConfig", "vpnProps", "networkProps", "overrideDns", "scriptProps", "currentProfileId", "excludeSSIDs", "networkRules":
				apply = true
			case "appSetting":
				var fields profiles.Object
				_ = json.Unmarshal(request.Patch[key], &fields)
				for _, field := range []string{"overrideNetworkSettings", "testUrl", "closeConnections"} {
					if _, changed := fields[field]; changed {
						apply = true
					}
				}
				// Handing a setting back or taking it over re-runs the current
				// profile's headers, so the panel speaks only for what it holds.
				if _, changed := fields["ownedSettings"]; changed {
					if err := a.customizeForSelection(ctx); err != nil {
						return result, err
					}
					// A value the headers put back may drive the runtime.
					if appCloseConnections(a.profiles.Snapshot().Settings["appSetting"]) != closeBefore {
						apply = true
					}
				}
			}
		}
	case "profile.put":
		var request struct {
			Metadata         profiles.Object `json:"metadata"`
			Source           *string         `json:"source"`
			ExpectedRevision uint64          `json:"expectedRevision"`
			Select           bool            `json:"select"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Metadata == nil {
			return result, errors.New("profile metadata is required")
		}
		if request.Source == nil && string(request.Metadata["type"]) == `"custom"` && request.ExpectedRevision == 0 {
			source := "{}"
			request.Source = &source
			request.Metadata["autoUpdate"] = jsonValue(false)
		}
		var id string
		_ = json.Unmarshal(request.Metadata["id"], &id)
		if id == "" {
			id = strconv.FormatInt(time.Now().UnixMilli(), 10)
			request.Metadata["id"] = jsonValue(id)
		}
		var record profiles.Record
		var err error
		if request.Source == nil {
			record, err = a.profiles.UpdateMetadata(ctx, id, request.Metadata, request.ExpectedRevision)
		} else {
			request.Metadata["lastUpdateDate"] = jsonValue(time.Now().UTC())
			if request.ExpectedRevision == 0 {
				defaultProfileMetadata(request.Metadata)
			}
			record, err = a.profiles.Put(ctx, request.Metadata, *request.Source, request.ExpectedRevision)
		}
		if err != nil {
			return result, err
		}
		result.ProfileID = id
		result.Revision = record.Revision
		if request.Select {
			if err = a.patchSettings(ctx, profiles.Object{"currentProfileId": jsonValue(id)}, 0); err != nil {
				return result, err
			}
			if err = a.customizeForSelection(ctx); err != nil {
				return result, err
			}
			apply = true
		} else {
			if a.isCurrent(id) || a.currentUsesProfile(id) {
				if request.Source != nil {
					apply = true
				} else {
					for key := range request.Metadata {
						switch key {
						case "selectedMap", "overrideData", "overrides", "extendType", "scriptId", "matchTarget", "type", "providerHeaders", "label":
							apply = true
						}
					}
				}
			}
		}
	case "profile.delete":
		var request struct {
			ProfileID        string `json:"profileId"`
			ExpectedRevision uint64 `json:"expectedRevision"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		uses := a.currentUsesProfile(request.ProfileID)
		var err error
		apply, err = a.profiles.DeleteWithSelection(request.ProfileID, request.ExpectedRevision, func() error {
			if err := a.operations.disableBootstrap(); err != nil {
				return err
			}
			receipt, stopErr := a.runtime.Submit(backend.Request{APIVersion: backend.APIVersion, OperationID: runtimeID(operationID), Method: "stop"})
			result.RuntimeOperationID = receipt.OperationID
			return stopErr
		})
		if err != nil {
			return result, err
		}
		apply = apply || uses
		result.ProfileID = request.ProfileID
		// The deleted profile's headers no longer hold any setting, even when
		// deleting it also stopped the runtime.
		if err := a.customizeForSelection(ctx); err != nil {
			return result, err
		}
		if result.RuntimeOperationID != "" {
			return result, nil
		}
	case "profile.select":
		var request struct {
			ProfileID *string `json:"profileId"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.ProfileID != nil {
			if _, err := a.profiles.Get(*request.ProfileID); err != nil {
				return result, err
			}
			result.ProfileID = *request.ProfileID
			record, err := a.profiles.Get(*request.ProfileID)
			if err != nil {
				return result, err
			}
			if err = a.customizeForProfile(ctx, record.Metadata, false, true); err != nil {
				return result, err
			}
		}
		if err := a.patchSettings(ctx, profiles.Object{"currentProfileId": jsonValue(request.ProfileID)}, 0); err != nil {
			return result, err
		}
		if request.ProfileID == nil {
			// No profile sends anything now: the user's own values come back.
			if err := a.customizeForSelection(ctx); err != nil {
				return result, err
			}
		}
		apply = true
	case "proxy.select":
		var request struct {
			Group string `json:"group"`
			Proxy string `json:"proxy"`
			Reset bool   `json:"reset"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Group == "" || (!request.Reset && request.Proxy == "") {
			return result, errors.New("group and proxy are required")
		}
		var id string
		_ = json.Unmarshal(a.profiles.Snapshot().Settings["currentProfileId"], &id)
		if id == "" {
			return result, errors.New("no active profile")
		}
		var err error
		for range 8 {
			record, readErr := a.profiles.Get(id)
			if readErr != nil {
				return result, readErr
			}
			selected := map[string]string{}
			_ = json.Unmarshal(record.Metadata["selectedMap"], &selected)
			if request.Reset {
				delete(selected, request.Group)
			} else {
				selected[request.Group] = request.Proxy
			}
			_, err = a.profiles.UpdateMetadata(ctx, id, profiles.Object{"selectedMap": jsonValue(selected)}, record.Revision)
			if !errors.Is(err, profiles.ErrConflict) {
				break
			}
		}
		if err != nil {
			return result, err
		}
		apply = a.isCurrent(id)
	case "node.restart", "node.reselect":
		var request struct {
			Name string `json:"name"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Name == "" {
			return result, errors.New("node name is required")
		}
		if method == "node.restart" {
			return result, a.runtime.RestartNode(ctx, request.Name)
		}
		return result, a.runtime.ReselectNode(ctx, request.Name)
	case "profile.reorder":
		var request struct {
			ProfileIDs       []string `json:"profileIds"`
			ExpectedRevision uint64   `json:"expectedRevision"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if err := a.profiles.Reorder(ctx, request.ProfileIDs, request.ExpectedRevision); err != nil {
			return result, err
		}
	case "profile.validate":
		var request struct {
			Source string `json:"source"`
			Token  string `json:"token"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Token != "" {
			name, err := a.blobPath(request.Token)
			if err != nil {
				return result, err
			}
			bytes, err := readBounded(name, profiles.MaxProfileBytes)
			if err != nil {
				return result, err
			}
			request.Source = string(bytes)
		}
		return result, a.validateSource(ctx, request.Source)
	case "subscription.refresh", "subscription.update":
		var request struct {
			ProfileID     string `json:"profileId"`
			DeviceHeaders *bool  `json:"deviceHeaders"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		record, err := a.subscriptions.Update(ctx, request.ProfileID, a.deviceHeadersRequested(request.DeviceHeaders))
		result.ProfileID = request.ProfileID
		result.Revision = record.Revision
		return result, err
	case "profile.import.url":
		var request struct {
			Metadata      profiles.Object `json:"metadata"`
			Select        bool            `json:"select"`
			DeviceHeaders *bool           `json:"deviceHeaders"`
		}
		if err := decodeParams(params, &request); err != nil {
			return result, err
		}
		if request.Metadata == nil {
			return result, errors.New("profile metadata is required")
		}
		var id string
		_ = json.Unmarshal(request.Metadata["id"], &id)
		if id == "" {
			id = newID("profile")
			request.Metadata["id"] = jsonValue(id)
		}
		defaultProfileMetadata(request.Metadata)
		record, err := a.subscriptions.Import(ctx, request.Metadata, a.deviceHeadersRequested(request.DeviceHeaders))
		result.ProfileID = id
		result.Revision = record.Revision
		if err != nil {
			return result, err
		}
		if err = a.customizeForProfile(ctx, record.Metadata, true, request.Select); err != nil {
			return result, err
		}
		if request.Select {
			if err = a.patchSettings(ctx, profiles.Object{"currentProfileId": jsonValue(id)}, 0); err != nil {
				return result, err
			}
			apply = true
		}
	}
	if err := ctx.Err(); err != nil {
		return result, err
	}
	a.publish()
	if apply {
		if err := a.ensureCurrentSource(ctx); err != nil {
			return result, err
		}
		receipt, err := a.applyCurrent(runtimeID(operationID), false)
		result.RuntimeOperationID = receipt.OperationID
		if err != nil {
			return result, err
		}
	}
	if result.Revision == 0 {
		result.Revision = a.profiles.Snapshot().Revision
	}
	return result, nil
}
func (a *App) patchSettings(ctx context.Context, patch profiles.Object, expected uint64) error {
	_, err := a.patchSettingsWithOwnershipChange(ctx, patch, expected)
	return err
}

func (a *App) patchSettingsWithOwnershipChange(ctx context.Context, patch profiles.Object, expected uint64) (bool, error) {
	a.dataMu.Lock()
	defer a.dataMu.Unlock()
	for range 8 {
		if err := ctx.Err(); err != nil {
			return false, err
		}
		snapshot := a.profiles.Snapshot()
		revision := snapshot.Revision
		if expected != 0 && revision != expected {
			return false, profiles.ErrConflict
		}
		err := a.profiles.UpdateSettings(patch, revision)
		if err == nil {
			raw, writesApp := patch["appSetting"]
			if !writesApp {
				return false, nil
			}
			before := snapshot.Settings["appSetting"]
			after := a.profiles.Snapshot().Settings["appSetting"]
			if runtimeOwnershipDiffers(before, after) {
				return true, nil
			}
			// A retry must reconcile both the committed configuration and
			// the input that an accepted operation can still commit.
			var fields profiles.Object
			_ = json.Unmarshal(raw, &fields)
			if _, writesOwnership := fields["ownedSettings"]; fields != nil && !writesOwnership {
				return false, nil
			}
			applied, pending := a.runtime.RuntimeInputs()
			for _, raw := range []backend.Input{applied, pending} {
				if len(raw) == 0 {
					continue
				}
				var input struct {
					Settings profiles.Object `json:"settings"`
				}
				if err := json.Unmarshal(raw, &input); err != nil {
					return false, err
				}
				if runtimeOwnershipDiffers(input.Settings["appSetting"], after) {
					return true, nil
				}
			}
			return false, nil
		}
		if !errors.Is(err, profiles.ErrConflict) || expected != 0 {
			return false, err
		}
	}
	return false, profiles.ErrConflict
}

func runtimeOwnershipDiffers(before, after json.RawMessage) bool {
	return settingOwned(before, compile.AccessControlSettingKey) != settingOwned(after, compile.AccessControlSettingKey) ||
		settingOwned(before, compile.AppIsolationSettingKey) != settingOwned(after, compile.AppIsolationSettingKey) ||
		settingOwned(before, "clash.mixed-port") != settingOwned(after, "clash.mixed-port")
}

func settingOwned(raw json.RawMessage, key string) bool {
	var settings struct {
		OwnedSettings []string `json:"ownedSettings"`
	}
	_ = json.Unmarshal(raw, &settings)
	return slices.Contains(settings.OwnedSettings, key)
}

func (a *App) isCurrent(id string) bool {
	var current string
	_ = json.Unmarshal(a.profiles.Snapshot().Settings["currentProfileId"], &current)
	return id != "" && id == current
}
func jsonValue(value any) json.RawMessage { raw, _ := json.Marshal(value); return raw }

// appCloseConnections reads the switch that makes a settings change need the
// runtime.
func appCloseConnections(raw json.RawMessage) bool {
	var settings struct {
		CloseConnections bool `json:"closeConnections"`
	}
	_ = json.Unmarshal(raw, &settings)
	return settings.CloseConnections
}
func defaultProfileMetadata(metadata profiles.Object) {
	defaults := map[string]any{"url": "", "autoUpdate": true, "autoUpdateDuration": int64(24 * time.Hour / time.Microsecond), "selectedMap": map[string]any{}, "unfoldSet": []any{}, "providerHeaders": map[string]any{}, "overrideData": map[string]any{"enable": false}}
	for key, value := range defaults {
		if _, ok := metadata[key]; !ok {
			metadata[key] = jsonValue(value)
		}
	}
}

func runtimeID(id string) string {
	sum := sha256.Sum256([]byte(id))
	return "runtime-" + hex.EncodeToString(sum[:])
}
