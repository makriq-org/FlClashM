package compile

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"testing"

	"core/backend"
)

type goldenCompileFile struct {
	SchemaVersion int                 `json:"schemaVersion"`
	ID            string              `json:"id"`
	Description   string              `json:"description"`
	Cases         []goldenCompileCase `json:"cases"`
}

type goldenCompileCase struct {
	Name         string                  `json:"name"`
	Capabilities goldenCapabilities      `json:"capabilities"`
	Generation   uint64                  `json:"generation"`
	Input        goldenCompileInputWire  `json:"input"`
	Expect       goldenCompileExpectWire `json:"expect"`
}

type goldenCapabilities struct {
	Platform          string   `json:"platform"`
	HomeDir           string   `json:"homeDir"`
	ProfilesDir       string   `json:"profilesDir"`
	SelfPackages      []string `json:"selfPackages"`
	InstalledPackages []string `json:"installedPackages"`
	PortOffset        int      `json:"portOffset"`
	ServiceKeyHex     string   `json:"serviceKeyHex"`
}

type goldenCompileInputWire struct {
	Version         int                   `json:"version"`
	CatalogRevision uint64                `json:"catalogRevision,omitempty"`
	Profile         *goldenRawProfileWire `json:"profile,omitempty"`
	Profiles        map[string]RawProfile `json:"profiles,omitempty"`
	Settings        map[string]any        `json:"settings"`
	Authoring       map[string]any        `json:"authoring,omitempty"`
}

type goldenRawProfileWire struct {
	SourceMissing bool           `json:"sourceMissing,omitempty"`
	ID            string         `json:"id"`
	Revision      uint64         `json:"revision,omitempty"`
	Text          string         `json:"text,omitempty"`
	TextFile      string         `json:"textFile,omitempty"`
	Metadata      map[string]any `json:"metadata,omitempty"`
}

type goldenCompileExpectWire struct {
	Ok    *goldenCompileOk    `json:"ok,omitempty"`
	Error *goldenCompileError `json:"error,omitempty"`
}

type goldenCompileError struct {
	ErrorCode       string `json:"errorCode"`
	MessageContains string `json:"messageContains"`
}

type goldenCompileOk struct {
	PlanVersion              int                `json:"planVersion"`
	Generation               uint64             `json:"generation"`
	SecurityVersion          int                `json:"securityVersion"`
	ProfileID                string             `json:"profileId"`
	TestURL                  *string            `json:"testUrl,omitempty"`
	CloseConnectionsOnSelect *bool              `json:"closeConnectionsOnSelect,omitempty"`
	Diagnostics              []string           `json:"diagnostics,omitempty"`
	SelectedMap              map[string]any     `json:"selectedMap,omitempty"`
	ExcludeSSIDs             []string           `json:"excludeSsids,omitempty"`
	SuspendRules             []SuspendRule      `json:"suspendRules,omitempty"`
	ConfigChecks             []goldenPathCheck  `json:"configChecks,omitempty"`
	PatchChecks              []goldenPathCheck  `json:"patchChecks,omitempty"`
	CoreStateChecks          []goldenPathCheck  `json:"coreStateChecks,omitempty"`
	ProxyChecks              []goldenNamedCheck `json:"proxyChecks,omitempty"`
	GroupChecks              []goldenNamedCheck `json:"groupChecks,omitempty"`
	NodeChecks               []goldenNodeCheck  `json:"nodeChecks,omitempty"`
}

type goldenPathCheck struct {
	Path     []string `json:"path"`
	Equals   any      `json:"equals,omitempty"`
	HasEq    bool     `json:"-"`
	Contains any      `json:"contains,omitempty"`
	Absent   bool     `json:"absent,omitempty"`
	KeyOrder []string `json:"keyOrder,omitempty"`
	Len      *int     `json:"len,omitempty"`
}

func (c *goldenPathCheck) UnmarshalJSON(data []byte) error {
	type alias goldenPathCheck
	var aux alias
	if err := json.Unmarshal(data, &aux); err != nil {
		return err
	}
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	_, aux.HasEq = raw["equals"]
	*c = goldenPathCheck(aux)
	return nil
}

type goldenNamedCheck struct {
	Name         string         `json:"name"`
	FieldEquals  map[string]any `json:"fieldEquals,omitempty"`
	AbsentFields []string       `json:"absentFields,omitempty"`
}

type goldenNodeCheck struct {
	Type                string            `json:"type"`
	Name                string            `json:"name"`
	Host                string            `json:"host"`
	PortRange           []int             `json:"portRange,omitempty"`
	UDP                 bool              `json:"udp"`
	AlwaysOn            bool              `json:"alwaysOn"`
	RequireAuthMetadata bool              `json:"requireAuthMetadata"`
	MetadataEquals      map[string]string `json:"metadataEquals,omitempty"`
	FileChecks          []goldenFileCheck `json:"fileChecks,omitempty"`
}

type goldenFileCheck struct {
	Suffix      string   `json:"suffix"`
	Contains    []string `json:"contains,omitempty"`
	NotContains []string `json:"notContains,omitempty"`
}

func TestGoldenCompileSuite(t *testing.T) {
	goldenDir := filepath.Join("..", "..", "..", "spec", "golden", "compile")
	entries, err := filepath.Glob(filepath.Join(goldenDir, "*.json"))
	if err != nil {
		t.Fatalf("glob golden compile fixtures: %v", err)
	}
	sort.Strings(entries)
	if len(entries) < 10 {
		t.Fatalf("expected at least 10 golden compile fixtures, got %d", len(entries))
	}

	seenIDs := map[string]bool{}
	seenTransports := map[string]bool{}
	totalCases := 0

	for _, path := range entries {
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatalf("read %s: %v", path, err)
		}
		var file goldenCompileFile
		if err := json.Unmarshal(raw, &file); err != nil {
			t.Fatalf("decode %s: %v", path, err)
		}
		if file.SchemaVersion != 1 {
			t.Fatalf("%s: unsupported schemaVersion %d", path, file.SchemaVersion)
		}
		if file.ID == "" || seenIDs[file.ID] {
			t.Fatalf("%s: missing or duplicate fixture id %q", path, file.ID)
		}
		seenIDs[file.ID] = true

		t.Run(file.ID, func(t *testing.T) {
			for _, tc := range file.Cases {
				totalCases++
				t.Run(tc.Name, func(t *testing.T) {
					runGoldenCompileCase(t, goldenDir, tc, seenTransports)
				})
			}
		})
	}

	for _, transport := range []string{"naiveproxy", "byedpi", "olcrtc", "stormdns", "qwdtt", "soar"} {
		if !seenTransports[transport] {
			t.Fatalf("golden compile suite did not cover external transport %q", transport)
		}
	}
	if totalCases < 25 {
		t.Fatalf("expected at least 25 compile cases, ran %d", totalCases)
	}
}

func runGoldenCompileCase(t *testing.T, baseDir string, tc goldenCompileCase, seenTransports map[string]bool) {
	t.Helper()
	if (tc.Expect.Ok == nil) == (tc.Expect.Error == nil) {
		t.Fatalf("case %s must specify exactly one of expect.ok or expect.error", tc.Name)
	}

	ext := &ExternalCompiler{PortOffset: tc.Capabilities.PortOffset}
	if tc.Capabilities.ServiceKeyHex != "" {
		decoded, err := hex.DecodeString(tc.Capabilities.ServiceKeyHex)
		if err != nil || len(decoded) != 32 {
			t.Fatalf("invalid serviceKeyHex: %v (len=%d)", err, len(decoded))
		}
		copy(ext.ServiceKey[:], decoded)
	}

	caps := Capabilities{
		Platform:     tc.Capabilities.Platform,
		HomeDir:      tc.Capabilities.HomeDir,
		ProfilesDir:  tc.Capabilities.ProfilesDir,
		SelfPackages: append([]string(nil), tc.Capabilities.SelfPackages...),
	}
	if len(tc.Capabilities.InstalledPackages) > 0 {
		installed := append([]string(nil), tc.Capabilities.InstalledPackages...)
		caps.InstalledPackages = func(context.Context) ([]string, error) {
			return append([]string(nil), installed...), nil
		}
	}

	compiler := Compiler{
		Capabilities: caps,
		Scripts:      JavaScript{},
		Nodes:        ext,
		Validate:     func(ctx context.Context, _ Object) error { return ctx.Err() },
	}

	wireMap := map[string]any{
		"version":  tc.Input.Version,
		"settings": tc.Input.Settings,
	}
	if tc.Input.CatalogRevision > 0 {
		wireMap["catalogRevision"] = tc.Input.CatalogRevision
	}
	if tc.Input.Profiles != nil {
		wireMap["profiles"] = tc.Input.Profiles
	}
	if tc.Input.Authoring != nil {
		wireMap["authoring"] = tc.Input.Authoring
	}
	if tc.Input.Profile != nil {
		profileText := tc.Input.Profile.Text
		if tc.Input.Profile.TextFile != "" {
			data, err := os.ReadFile(filepath.Join(baseDir, tc.Input.Profile.TextFile))
			if err != nil {
				t.Fatalf("read textFile %s: %v", tc.Input.Profile.TextFile, err)
			}
			profileText = string(data)
		}
		meta := tc.Input.Profile.Metadata
		if meta == nil {
			meta = map[string]any{}
		}
		wireMap["profile"] = map[string]any{
			"sourceMissing": tc.Input.Profile.SourceMissing,
			"id":            tc.Input.Profile.ID,
			"revision":      tc.Input.Profile.Revision,
			"text":          profileText,
			"metadata":      meta,
		}
	}

	inputRaw, err := json.Marshal(wireMap)
	if err != nil {
		t.Fatalf("marshal compile input: %v", err)
	}
	before := bytes.Clone(inputRaw)

	plan, compileErr := compiler.Compile(context.Background(), backend.Input(inputRaw), tc.Generation)
	if !bytes.Equal(before, inputRaw) {
		t.Fatal("compiler mutated input bytes")
	}

	if tc.Expect.Error != nil {
		if compileErr == nil {
			t.Fatalf("expected compile error (%s), got nil", tc.Expect.Error.MessageContains)
		}
		if tc.Expect.Error.ErrorCode != "" && backend.ErrorCode(compileErr) != tc.Expect.Error.ErrorCode {
			t.Fatalf("errorCode = %q, want %q (err=%v)", backend.ErrorCode(compileErr), tc.Expect.Error.ErrorCode, compileErr)
		}
		if tc.Expect.Error.MessageContains != "" && !strings.Contains(compileErr.Error(), tc.Expect.Error.MessageContains) {
			t.Fatalf("error %q does not contain %q", compileErr.Error(), tc.Expect.Error.MessageContains)
		}
		return
	}

	if compileErr != nil {
		t.Fatalf("unexpected compile error: %v", compileErr)
	}
	ok := tc.Expect.Ok
	if plan.Data().Version != ok.PlanVersion {
		t.Fatalf("plan version = %d, want %d", plan.Data().Version, ok.PlanVersion)
	}
	if plan.Generation() != ok.Generation {
		t.Fatalf("generation = %d, want %d", plan.Generation(), ok.Generation)
	}
	// Verify RestorePlan round-trip and deterministic recompilation.
	if restored, err := backend.RestorePlan(plan.Data()); err != nil || restored.Digest() != plan.Digest() {
		t.Fatalf("RestorePlan mismatch: err=%v", err)
	}
	planAgain, err := compiler.Compile(context.Background(), backend.Input(inputRaw), tc.Generation)
	if err != nil || planAgain.Digest() != plan.Digest() {
		t.Fatalf("non-deterministic compile digest: first=%s second=%s err=%v", plan.Digest(), planAgain.Digest(), err)
	}

	var prepared Prepared
	if err := json.Unmarshal(plan.Payload(), &prepared); err != nil {
		t.Fatalf("unmarshal prepared payload: %v", err)
	}
	if prepared.SecurityVersion != ok.SecurityVersion {
		t.Fatalf("securityVersion = %d, want %d", prepared.SecurityVersion, ok.SecurityVersion)
	}
	if prepared.ProfileID != ok.ProfileID {
		t.Fatalf("profileId = %q, want %q", prepared.ProfileID, ok.ProfileID)
	}
	if ok.TestURL != nil && prepared.TestURL != *ok.TestURL {
		t.Fatalf("testUrl = %q, want %q", prepared.TestURL, *ok.TestURL)
	}
	if ok.CloseConnectionsOnSelect != nil && prepared.CloseConnectionsOnSelect != *ok.CloseConnectionsOnSelect {
		t.Fatalf("closeConnectionsOnSelect = %v, want %v", prepared.CloseConnectionsOnSelect, *ok.CloseConnectionsOnSelect)
	}
	if ok.Diagnostics != nil && !reflect.DeepEqual(prepared.Diagnostics, ok.Diagnostics) {
		t.Fatalf("diagnostics = %#v, want %#v", prepared.Diagnostics, ok.Diagnostics)
	}
	if ok.SelectedMap != nil && !jsonDeepEqual(prepared.Selected, ok.SelectedMap) {
		t.Fatalf("selectedMap = %#v, want %#v", prepared.Selected, ok.SelectedMap)
	}
	if ok.ExcludeSSIDs != nil && !reflect.DeepEqual(prepared.ExcludeSSIDs, ok.ExcludeSSIDs) {
		t.Fatalf("excludeSSIDs = %#v, want %#v", prepared.ExcludeSSIDs, ok.ExcludeSSIDs)
	}
	if ok.SuspendRules != nil && !reflect.DeepEqual(prepared.SuspendRules, ok.SuspendRules) {
		t.Fatalf("suspendRules = %#v, want %#v", prepared.SuspendRules, ok.SuspendRules)
	}

	for _, check := range ok.ConfigChecks {
		assertGoldenPathCheck(t, "config", prepared.Config, plan.Payload(), append([]string{"config"}, check.Path...), check)
	}
	for _, check := range ok.PatchChecks {
		assertGoldenPathCheck(t, "patch", prepared.Patch, plan.Payload(), append([]string{"patch"}, check.Path...), check)
	}
	for _, check := range ok.CoreStateChecks {
		assertGoldenPathCheck(t, "coreState", prepared.CoreState, plan.Payload(), append([]string{"coreState"}, check.Path...), check)
	}
	for _, check := range ok.ProxyChecks {
		assertGoldenNamedEntry(t, prepared.Config, "proxies", check)
	}
	for _, check := range ok.GroupChecks {
		assertGoldenNamedEntry(t, prepared.Config, "proxy-groups", check)
	}
	if len(ok.NodeChecks) > 0 {
		if len(prepared.Nodes) != len(ok.NodeChecks) {
			t.Fatalf("nodes count = %d, want %d (%+v)", len(prepared.Nodes), len(ok.NodeChecks), prepared.Nodes)
		}
		for i, want := range ok.NodeChecks {
			got := prepared.Nodes[i]
			seenTransports[got.Type] = true
			if got.Type != want.Type || got.Name != want.Name || got.Host != want.Host || got.UDP != want.UDP || got.AlwaysOn != want.AlwaysOn {
				t.Fatalf("node[%d] = %+v, want %+v", i, got, want)
			}
			wantID := want.Type + "-" + md5Text(want.Name)
			if got.ID != wantID {
				t.Fatalf("node[%d].ID = %q, want %q", i, got.ID, wantID)
			}
			if len(want.PortRange) == 2 && (got.Port < want.PortRange[0] || got.Port > want.PortRange[1]) {
				t.Fatalf("node[%d].Port = %d outside [%d, %d]", i, got.Port, want.PortRange[0], want.PortRange[1])
			}
			if want.RequireAuthMetadata {
				if got.Metadata["service-auth-user"] == "" || got.Metadata["service-auth-password"] == "" {
					t.Fatalf("node[%d] missing auth metadata: %+v", i, got.Metadata)
				}
			}
			for k, v := range want.MetadataEquals {
				if got.Metadata[k] != v {
					t.Fatalf("node[%d].Metadata[%q] = %q, want %q", i, k, got.Metadata[k], v)
				}
			}
			for _, fc := range want.FileChecks {
				key := "built-in-proxies/" + got.Type + "/" + got.ID + "/" + fc.Suffix
				content, exists := got.Files[key]
				if !exists {
					t.Fatalf("node[%d] missing artifact file %q (have: %v)", i, key, mapKeys(got.Files))
				}
				for _, sub := range fc.Contains {
					if !strings.Contains(content, sub) {
						t.Fatalf("artifact %s missing %q:\n%s", key, sub, content)
					}
				}
				for _, sub := range fc.NotContains {
					if strings.Contains(content, sub) {
						t.Fatalf("artifact %s unexpectedly contains %q:\n%s", key, sub, content)
					}
				}
			}
		}
	}
}

func assertGoldenPathCheck(t *testing.T, label string, root Object, rawPayload []byte, fullPath []string, check goldenPathCheck) {
	t.Helper()
	val, found := walkPath(root, check.Path)
	if check.Absent {
		if found {
			t.Fatalf("%s.%s expected absent, got %#v", label, strings.Join(check.Path, "."), val)
		}
		return
	}
	if !found {
		t.Fatalf("%s.%s not found", label, strings.Join(check.Path, "."))
	}
	if check.HasEq && !jsonDeepEqual(val, check.Equals) {
		t.Fatalf("%s.%s = %#v, want %#v", label, strings.Join(check.Path, "."), val, check.Equals)
	}
	if check.Contains != nil {
		arr, ok := val.([]any)
		if !ok {
			t.Fatalf("%s.%s expected list for contains check, got %T", label, strings.Join(check.Path, "."), val)
		}
		if !containsAny(arr, check.Contains) {
			t.Fatalf("%s.%s = %#v does not contain %#v", label, strings.Join(check.Path, "."), arr, check.Contains)
		}
	}
	if check.Len != nil {
		arr, ok := val.([]any)
		if !ok {
			t.Fatalf("%s.%s expected list for len check, got %T", label, strings.Join(check.Path, "."), val)
		}
		if len(arr) != *check.Len {
			t.Fatalf("%s.%s len = %d, want %d", label, strings.Join(check.Path, "."), len(arr), *check.Len)
		}
	}
	if len(check.KeyOrder) > 0 {
		gotOrder, err := extractJSONKeyOrder(rawPayload, fullPath)
		if err != nil {
			t.Fatalf("%s.%s keyOrder extract error: %v", label, strings.Join(check.Path, "."), err)
		}
		if !reflect.DeepEqual(gotOrder, check.KeyOrder) {
			t.Fatalf("%s.%s keyOrder = %v, want %v", label, strings.Join(check.Path, "."), gotOrder, check.KeyOrder)
		}
	}
}

func assertGoldenNamedEntry(t *testing.T, cfg Object, section string, check goldenNamedCheck) {
	t.Helper()
	var found Object
	for _, item := range list(cfg[section]) {
		obj := object(item)
		if text(obj["name"]) == check.Name {
			found = obj
			break
		}
	}
	if found == nil {
		t.Fatalf("%s entry %q not found in %#v", section, check.Name, cfg[section])
	}
	for k, want := range check.FieldEquals {
		if !jsonDeepEqual(found[k], want) {
			t.Fatalf("%s[%q].%s = %#v, want %#v", section, check.Name, k, found[k], want)
		}
	}
	for _, k := range check.AbsentFields {
		if _, exists := found[k]; exists {
			t.Fatalf("%s[%q].%s expected absent, got %#v", section, check.Name, k, found[k])
		}
	}
}

func walkPath(root any, path []string) (any, bool) {
	cur := root
	for _, seg := range path {
		switch node := cur.(type) {
		case Object:
			next, ok := node[seg]
			if !ok {
				return nil, false
			}
			cur = next
		case map[string]any:
			next, ok := node[seg]
			if !ok {
				return nil, false
			}
			cur = next
		case []any:
			idx, err := strconv.Atoi(seg)
			if err != nil || idx < 0 || idx >= len(node) {
				return nil, false
			}
			cur = node[idx]
		default:
			return nil, false
		}
	}
	return cur, true
}

func jsonDeepEqual(a, b any) bool {
	ja, errA := json.Marshal(a)
	jb, errB := json.Marshal(b)
	if errA != nil || errB != nil {
		return false
	}
	var va, vb any
	if json.Unmarshal(ja, &va) != nil || json.Unmarshal(jb, &vb) != nil {
		return false
	}
	return reflect.DeepEqual(va, vb)
}

func extractJSONKeyOrder(raw []byte, path []string) ([]string, error) {
	cur := raw
	for _, seg := range path {
		var obj map[string]json.RawMessage
		if err := json.Unmarshal(cur, &obj); err != nil {
			return nil, fmt.Errorf("at %s: %w", seg, err)
		}
		next, ok := obj[seg]
		if !ok {
			return nil, fmt.Errorf("missing key %q", seg)
		}
		cur = next
	}
	dec := json.NewDecoder(bytes.NewReader(cur))
	tok, err := dec.Token()
	if err != nil {
		return nil, err
	}
	if d, ok := tok.(json.Delim); !ok || d != '{' {
		return nil, errors.New("expected JSON object")
	}
	var keys []string
	for dec.More() {
		keyTok, err := dec.Token()
		if err != nil {
			return nil, err
		}
		key, ok := keyTok.(string)
		if !ok {
			return nil, errors.New("expected object key string")
		}
		keys = append(keys, key)
		var discard json.RawMessage
		if err := dec.Decode(&discard); err != nil && !errors.Is(err, io.EOF) {
			return nil, err
		}
	}
	return keys, nil
}

func mapKeys(m map[string]string) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}
