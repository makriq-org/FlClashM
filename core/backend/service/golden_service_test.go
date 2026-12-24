package service

import (
	"archive/zip"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"core/backend"
	"core/backend/authoring"
)

type goldenAPICatalog struct {
	SchemaVersion       int      `json:"schemaVersion"`
	ID                  string   `json:"id"`
	APIVersion          int      `json:"apiVersion"`
	StorageVersion      int      `json:"storageVersion"`
	PlanVersion         int      `json:"planVersion"`
	MaxRequestBytes     int      `json:"maxRequestBytes"`
	MaxOperationIDBytes int      `json:"maxOperationIdBytes"`
	BuiltinTransports   []string `json:"builtinTransports"`
	Queries             []string `json:"queries"`
	RuntimeCommands     []string `json:"runtimeCommands"`
	ApplicationCommands []string `json:"applicationCommands"`
	TransportErrorCodes []string `json:"transportErrorCodes"`
	ErrorCodes          []string `json:"errorCodes"`
	ReceiptStatuses     []string `json:"receiptStatuses"`
	PlatformEventKinds  []string `json:"platformEventKinds"`
	BackendEventKinds   []string `json:"backendEventKinds"`
}

type goldenEnvelopesFile struct {
	SchemaVersion int                  `json:"schemaVersion"`
	ID            string               `json:"id"`
	Cases         []goldenEnvelopeCase `json:"cases"`
}

type goldenEnvelopeCase struct {
	Name           string `json:"name"`
	Raw            string `json:"raw"`
	OversizedBytes int    `json:"oversizedBytes"`
	CloseBefore    bool   `json:"closeBefore"`
	Expect         struct {
		APIVersion     int    `json:"apiVersion"`
		OperationID    string `json:"operationId"`
		ErrorCode      string `json:"errorCode"`
		InnerErrorCode string `json:"innerErrorCode"`
		Message        string `json:"message"`
	} `json:"expect"`
}

type goldenLifecycleFile struct {
	SchemaVersion int                   `json:"schemaVersion"`
	ID            string                `json:"id"`
	Steps         []goldenLifecycleStep `json:"steps"`
}

type goldenLifecycleStep struct {
	Name        string          `json:"name"`
	Request     json.RawMessage `json:"request"`
	ExpectOk    *goldenOkCheck  `json:"expectOk,omitempty"`
	ExpectError *goldenErrCheck `json:"expectError,omitempty"`
}

type goldenOkCheck struct {
	Exact           any            `json:"exact,omitempty"`
	RequiredKeys    []string       `json:"requiredKeys,omitempty"`
	FieldEquals     map[string]any `json:"fieldEquals,omitempty"`
	PathEquals      map[string]any `json:"pathEquals,omitempty"`
	StatusOneOf     []string       `json:"statusOneOf,omitempty"`
	ErrorContains   string         `json:"errorContains,omitempty"`
	IsObject        bool           `json:"isObject,omitempty"`
	CollectionCount int            `json:"collectionCount,omitempty"`
}

type goldenErrCheck struct {
	Code            string `json:"code"`
	ErrorCode       string `json:"errorCode,omitempty"`
	MessageContains string `json:"messageContains,omitempty"`
}

type goldenServiceFixture struct {
	SchemaVersion int                   `json:"schemaVersion"`
	ID            string                `json:"id"`
	Description   string                `json:"description"`
	Seed          *goldenServiceSeed    `json:"seed,omitempty"`
	Steps         []goldenServiceAction `json:"steps"`
}

type goldenServiceSeed struct {
	NowRFC3339        string            `json:"nowRfc3339,omitempty"`
	ProfilesJSON      json.RawMessage   `json:"profilesJson,omitempty"`
	Sources           map[string]string `json:"sources,omitempty"`
	ApplicationV1JSON json.RawMessage   `json:"applicationV1Json,omitempty"`
	BackendV1JSON     json.RawMessage   `json:"backendV1Json,omitempty"`
	LegacySettings    json.RawMessage   `json:"legacySettings,omitempty"`
	LegacySources     map[string]string `json:"legacySources,omitempty"`
	HTTPStub          *goldenHTTPStub   `json:"httpStub,omitempty"`
}

type goldenHTTPStub struct {
	Status int    `json:"status"`
	Body   string `json:"body"`
}

type goldenServiceAction struct {
	Action                string                 `json:"action"`
	OperationID           string                 `json:"operationId,omitempty"`
	Method                string                 `json:"method,omitempty"`
	Params                map[string]any         `json:"params,omitempty"`
	AwaitDomain           bool                   `json:"awaitDomain,omitempty"`
	AwaitRuntime          bool                   `json:"awaitRuntime,omitempty"`
	AwaitLinkedRuntime    bool                   `json:"awaitLinkedRuntime,omitempty"`
	CaptureRevisionAs     string                 `json:"captureRevisionAs,omitempty"`
	CaptureBlobAs         string                 `json:"captureBlobAs,omitempty"`
	ExpectOk              *goldenOkCheck         `json:"expectOk,omitempty"`
	ExpectError           *goldenErrCheck        `json:"expectError,omitempty"`
	ExpectReceipt         *goldenReceiptCheck    `json:"expectReceipt,omitempty"`
	Expect                map[string]any         `json:"expect,omitempty"`
	ExpectCount           *int                   `json:"expectCount,omitempty"`
	FirstNotice           map[string]any         `json:"firstNotice,omitempty"`
	Seconds               int64                  `json:"seconds,omitempty"`
	AtRFC3339             string                 `json:"atRfc3339,omitempty"`
	BlobRef               string                 `json:"blobRef,omitempty"`
	ExpectEntries         []string               `json:"expectEntries,omitempty"`
	Replace               bool                   `json:"replace,omitempty"`
	ExpectProfileSource   *goldenProfileSource   `json:"expectProfileSource,omitempty"`
	ExpectSettingContains *goldenSettingContains `json:"expectSettingContains,omitempty"`
	Entries               map[string]string      `json:"entries,omitempty"`
	ExpectStatus          string                 `json:"expectStatus,omitempty"`
}

type goldenReceiptCheck struct {
	Status                string `json:"status,omitempty"`
	ErrorCode             string `json:"errorCode,omitempty"`
	ProfileID             string `json:"profileId,omitempty"`
	HasRuntimeOperationID *bool  `json:"hasRuntimeOperationId,omitempty"`
	HasBlob               *bool  `json:"hasBlob,omitempty"`
}

type goldenProfileSource struct {
	ProfileID string `json:"profileId"`
	Source    string `json:"source"`
}

type goldenSettingContains struct {
	Key       string `json:"key"`
	Substring string `json:"substring"`
}

type goldenStubHTTPClient struct {
	status int
	body   string
	calls  atomic.Int64
}

func (c *goldenStubHTTPClient) Do(_ *http.Request) (*http.Response, error) {
	c.calls.Add(1)
	return &http.Response{
		StatusCode: c.status,
		Body:       io.NopCloser(strings.NewReader(c.body)),
	}, nil
}

func TestGoldenAPIv1Suite(t *testing.T) {
	apiDir := filepath.Join("..", "..", "..", "spec", "golden", "api_v1")

	t.Run("methods_catalog", func(t *testing.T) {
		raw, err := os.ReadFile(filepath.Join(apiDir, "methods_catalog.json"))
		if err != nil {
			t.Fatalf("read methods_catalog.json: %v", err)
		}
		var catalog goldenAPICatalog
		if err := json.Unmarshal(raw, &catalog); err != nil {
			t.Fatalf("decode methods_catalog.json: %v", err)
		}
		if catalog.APIVersion != backend.APIVersion || catalog.StorageVersion != dataVersion || catalog.PlanVersion != backend.PlanVersion {
			t.Fatalf("version mismatch: %+v", catalog)
		}
		if catalog.MaxRequestBytes != backend.MaxRequestBytes {
			t.Fatalf("maxRequestBytes = %d, want %d", catalog.MaxRequestBytes, backend.MaxRequestBytes)
		}
		if len(catalog.Queries) != 25 || len(catalog.RuntimeCommands) != 6 || len(catalog.ApplicationCommands) != 32 {
			t.Fatalf("method counts: q=%d rt=%d app=%d", len(catalog.Queries), len(catalog.RuntimeCommands), len(catalog.ApplicationCommands))
		}
		// Verify exact parity with api_v1_contract.json.
		local := loadAPIContract(t)
		if !reflect.DeepEqual(catalog.Queries, local.Queries) ||
			!reflect.DeepEqual(catalog.RuntimeCommands, local.RuntimeCommands) ||
			!reflect.DeepEqual(catalog.ApplicationCommands, local.ApplicationCommands) {
			t.Fatal("spec/golden/api_v1/methods_catalog.json drifted from api_v1_contract.json")
		}
		// Verify Go App.Handle recognizes every declared method.
		app := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
		all := append(append(append([]string{}, catalog.Queries...), catalog.RuntimeCommands...), catalog.ApplicationCommands...)
		for i, method := range all {
			req, _ := json.Marshal(map[string]any{
				"apiVersion":  1,
				"operationId": "g-method-" + method + "-" + string(rune('a'+(i%26))),
				"method":      method,
				"params":      map[string]any{},
			})
			respRaw := app.Handle(req)
			var resp backend.Response
			if err := json.Unmarshal(respRaw, &resp); err != nil {
				t.Fatalf("method %s decode response: %v", method, err)
			}
			if resp.Error != nil && (resp.Error.Message == "unsupported application command" || resp.Error.Message == "unsupported runtime command") {
				t.Fatalf("method %s rejected as unsupported: %+v", method, resp.Error)
			}
		}
	})

	t.Run("envelopes_and_errors", func(t *testing.T) {
		raw, err := os.ReadFile(filepath.Join(apiDir, "envelopes_and_errors.json"))
		if err != nil {
			t.Fatalf("read envelopes_and_errors.json: %v", err)
		}
		var file goldenEnvelopesFile
		if err := json.Unmarshal(raw, &file); err != nil {
			t.Fatalf("decode envelopes_and_errors.json: %v", err)
		}
		for _, tc := range file.Cases {
			t.Run(tc.Name, func(t *testing.T) {
				app := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
				if tc.CloseBefore {
					_ = app.Close()
				}
				var payload []byte
				if tc.OversizedBytes > 0 {
					payload = bytes.Repeat([]byte("a"), tc.OversizedBytes)
				} else {
					payload = []byte(tc.Raw)
				}
				respRaw := app.Handle(payload)
				var resp backend.Response
				if err := json.Unmarshal(respRaw, &resp); err != nil {
					t.Fatalf("decode response: %v (%s)", err, string(respRaw))
				}
				if resp.APIVersion != tc.Expect.APIVersion {
					t.Fatalf("apiVersion = %d, want %d", resp.APIVersion, tc.Expect.APIVersion)
				}
				if resp.OperationID != tc.Expect.OperationID {
					t.Fatalf("operationId = %q, want %q", resp.OperationID, tc.Expect.OperationID)
				}
				if resp.Error == nil {
					t.Fatalf("expected error response, got %s", string(respRaw))
				}
				if resp.Error.Code != tc.Expect.ErrorCode {
					t.Fatalf("error.code = %q, want %q", resp.Error.Code, tc.Expect.ErrorCode)
				}
				if resp.Error.ErrorCode != tc.Expect.InnerErrorCode {
					t.Fatalf("error.errorCode = %q, want %q", resp.Error.ErrorCode, tc.Expect.InnerErrorCode)
				}
				if resp.Error.Message != tc.Expect.Message {
					t.Fatalf("error.message = %q, want %q", resp.Error.Message, tc.Expect.Message)
				}
			})
		}
	})

	t.Run("payloads_roundtrip", func(t *testing.T) {
		raw, err := os.ReadFile(filepath.Join(apiDir, "payloads_roundtrip.json"))
		if err != nil {
			t.Fatalf("read payloads_roundtrip.json: %v", err)
		}
		var doc map[string]json.RawMessage
		if err := json.Unmarshal(raw, &doc); err != nil {
			t.Fatalf("decode payloads_roundtrip.json: %v", err)
		}
		var snap Snapshot
		if err := json.Unmarshal(doc["snapshot"], &snap); err != nil || snap.APIVersion != 1 || snap.Runtime.InstanceID != "inst-golden-1" {
			t.Fatalf("snapshot decode failed: %+v %v", snap, err)
		}
		var pres Presentation
		if err := json.Unmarshal(doc["presentation"], &pres); err != nil || pres.Mode != "rule" || !pres.PureBlack {
			t.Fatalf("presentation decode failed: %+v %v", pres, err)
		}
		var receipts map[string]Receipt
		if err := json.Unmarshal(doc["receipts"], &receipts); err != nil || len(receipts) != 5 {
			t.Fatalf("receipts decode failed: len=%d err=%v", len(receipts), err)
		}
		var events map[string]Event
		if err := json.Unmarshal(doc["backendEvents"], &events); err != nil || !events["resyncRequired"].ResyncRequired {
			t.Fatalf("backendEvents decode failed: %+v %v", events, err)
		}
		var platformEvents []backend.PlatformEvent
		if err := json.Unmarshal(doc["platformEvents"], &platformEvents); err != nil || len(platformEvents) != 4 {
			t.Fatalf("platformEvents decode failed: len=%d err=%v", len(platformEvents), err)
		}
	})

	t.Run("receipt_lifecycle_and_conflicts", func(t *testing.T) {
		raw, err := os.ReadFile(filepath.Join(apiDir, "receipt_lifecycle_and_conflicts.json"))
		if err != nil {
			t.Fatalf("read receipt_lifecycle_and_conflicts.json: %v", err)
		}
		var file goldenLifecycleFile
		if err := decodeJSONUseNumber(raw, &file); err != nil {
			t.Fatalf("decode receipt_lifecycle_and_conflicts.json: %v", err)
		}
		app := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
		for _, step := range file.Steps {
			t.Run(step.Name, func(t *testing.T) {
				respRaw := app.Handle(step.Request)
				assertGoldenAPIResponse(t, respRaw, step.ExpectOk, step.ExpectError)
			})
		}
	})
}

func TestGoldenServiceSuite(t *testing.T) {
	serviceDir := filepath.Join("..", "..", "..", "spec", "golden", "service")
	entries, err := filepath.Glob(filepath.Join(serviceDir, "*.json"))
	if err != nil {
		t.Fatalf("glob golden service fixtures: %v", err)
	}
	sort.Strings(entries)
	if len(entries) < 7 {
		t.Fatalf("expected at least 7 golden service fixtures, got %d", len(entries))
	}

	seenIDs := map[string]bool{}
	for _, path := range entries {
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatalf("read %s: %v", path, err)
		}
		var fixture goldenServiceFixture
		if err := decodeJSONUseNumber(raw, &fixture); err != nil {
			t.Fatalf("decode %s: %v", path, err)
		}
		if fixture.SchemaVersion != 1 {
			t.Fatalf("%s: unsupported schemaVersion %d", path, fixture.SchemaVersion)
		}
		if fixture.ID == "" || seenIDs[fixture.ID] {
			t.Fatalf("%s: missing or duplicate fixture id %q", path, fixture.ID)
		}
		seenIDs[fixture.ID] = true

		t.Run(fixture.ID, func(t *testing.T) {
			runGoldenServiceFixture(t, fixture)
		})
	}
}

func runGoldenServiceFixture(t *testing.T, fixture goldenServiceFixture) {
	t.Helper()
	dir := t.TempDir()
	backendDir := filepath.Join(dir, "backend")
	if err := os.MkdirAll(backendDir, 0700); err != nil {
		t.Fatal(err)
	}

	var clock atomic.Int64
	clock.Store(time.Date(2026, 11, 1, 0, 0, 0, 0, time.UTC).UnixNano())
	var httpStub *goldenStubHTTPClient
	platform := &notificationPlatform{}

	buildOpts := func() Options {
		opts := options(t, dir, &testEngine{}, make(chan time.Time))
		opts.Platform = platform
		opts.Now = func() time.Time { return time.Unix(0, clock.Load()).UTC() }
		if httpStub != nil {
			opts.HTTPClient = httpStub
		}
		if fixture.Seed != nil && len(fixture.Seed.LegacySettings) > 0 {
			opts.LegacySettings = fixture.Seed.LegacySettings
			legacySources := fixture.Seed.LegacySources
			opts.ReadLegacySource = func(id string) (string, error) {
				return legacySources[id], nil
			}
		}
		return opts
	}

	if fixture.Seed != nil {
		if fixture.Seed.NowRFC3339 != "" {
			parsed, err := time.Parse(time.RFC3339, fixture.Seed.NowRFC3339)
			if err != nil {
				t.Fatalf("parse seed.nowRfc3339: %v", err)
			}
			clock.Store(parsed.UnixNano())
		}
		if fixture.Seed.HTTPStub != nil {
			httpStub = &goldenStubHTTPClient{status: fixture.Seed.HTTPStub.Status, body: fixture.Seed.HTTPStub.Body}
		}
		if len(fixture.Seed.ProfilesJSON) > 0 {
			if err := os.WriteFile(filepath.Join(backendDir, "profiles.json"), fixture.Seed.ProfilesJSON, 0600); err != nil {
				t.Fatal(err)
			}
		}
		if len(fixture.Seed.Sources) > 0 {
			sourcesDir := filepath.Join(backendDir, "sources")
			if err := os.MkdirAll(sourcesDir, 0700); err != nil {
				t.Fatal(err)
			}
			for hash, content := range fixture.Seed.Sources {
				if err := os.WriteFile(filepath.Join(sourcesDir, hash+".yaml"), []byte(content), 0600); err != nil {
					t.Fatal(err)
				}
			}
		}
		if len(fixture.Seed.ApplicationV1JSON) > 0 {
			if err := os.WriteFile(filepath.Join(backendDir, "application-v1.json"), fixture.Seed.ApplicationV1JSON, 0600); err != nil {
				t.Fatal(err)
			}
		}
		if len(fixture.Seed.BackendV1JSON) > 0 {
			if err := os.WriteFile(filepath.Join(backendDir, "backend-v1.json"), fixture.Seed.BackendV1JSON, 0600); err != nil {
				t.Fatal(err)
			}
		}
	}

	app, err := Open(buildOpts())
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() {
		if app != nil {
			_ = app.Close()
		}
	}()

	revisions := map[string]uint64{}
	blobs := map[string][]byte{}

	for idx, step := range fixture.Steps {
		switch step.Action {
		case "request":
			params := cloneMap(step.Params)
			if ref, ok := params["expectedRevisionRef"].(string); ok {
				delete(params, "expectedRevisionRef")
				params["expectedRevision"] = revisions[ref]
			}
			if step.Method == "authoring.replace" {
				if rawCols, ok := params["collections"].(map[string]any); ok {
					full := authoring.Empty()
					for k, v := range rawCols {
						encoded, _ := json.Marshal(v)
						var rows []authoring.Object
						_ = json.Unmarshal(encoded, &rows)
						full[k] = rows
					}
					params["collections"] = full
				}
			}
			wire := map[string]any{
				"apiVersion":  1,
				"operationId": step.OperationID,
				"method":      step.Method,
			}
			if params != nil {
				wire["params"] = params
			}
			rawReq, _ := json.Marshal(wire)
			respRaw := app.Handle(rawReq)
			if step.ExpectError != nil {
				assertGoldenAPIResponse(t, respRaw, nil, step.ExpectError)
				continue
			}
			if step.ExpectOk != nil {
				assertGoldenAPIResponse(t, respRaw, step.ExpectOk, nil)
			}
			if step.CaptureRevisionAs != "" {
				var env struct {
					Result struct {
						Revision uint64 `json:"revision"`
					} `json:"result"`
				}
				if err := json.Unmarshal(respRaw, &env); err != nil {
					t.Fatalf("step %d capture revision: %v", idx, err)
				}
				revisions[step.CaptureRevisionAs] = env.Result.Revision
			}
			if step.AwaitDomain {
				ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
				receipt, err := app.Await(ctx, step.OperationID)
				cancel()
				if err != nil {
					t.Fatalf("step %d Await(%s): %v", idx, step.OperationID, err)
				}
				assertGoldenReceipt(t, idx, receipt, step.ExpectReceipt)
				if step.CaptureRevisionAs != "" {
					revisions[step.CaptureRevisionAs] = receipt.Revision
				}
				if step.CaptureBlobAs != "" {
					if receipt.Blob == nil {
						t.Fatalf("step %d expected blob on receipt", idx)
					}
					name, err := app.blobPath(receipt.Blob.Token)
					if err != nil {
						t.Fatalf("step %d blobPath: %v", idx, err)
					}
					data, err := os.ReadFile(name)
					if err != nil {
						t.Fatalf("step %d read blob: %v", idx, err)
					}
					blobs[step.CaptureBlobAs] = data
				}
				if step.AwaitLinkedRuntime && receipt.RuntimeOperationID != "" {
					waitRuntime(t, app, receipt.RuntimeOperationID)
				}
			}
			if step.AwaitRuntime {
				ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
				receipt, err := app.AwaitRuntime(ctx, step.OperationID)
				cancel()
				if err != nil {
					t.Fatalf("step %d AwaitRuntime(%s): %v", idx, step.OperationID, err)
				}
				if step.ExpectReceipt != nil && step.ExpectReceipt.Status != "" && receipt.Status != step.ExpectReceipt.Status {
					t.Fatalf("step %d runtime status = %q, want %q", idx, receipt.Status, step.ExpectReceipt.Status)
				}
			}

		case "assertSnapshot":
			snap := app.Snapshot()
			if rev, ok := jsonUint64(step.Expect["catalogRevision"]); ok && snap.Catalog.Revision != rev {
				t.Fatalf("step %d catalogRevision = %d, want %d", idx, snap.Catalog.Revision, rev)
			}
			if ag, ok := jsonUint64(step.Expect["appliedGeneration"]); ok && snap.Runtime.AppliedGeneration != ag {
				t.Fatalf("step %d appliedGeneration = %d, want %d", idx, snap.Runtime.AppliedGeneration, ag)
			}
			if ar, ok := step.Expect["appliedRunning"].(bool); ok && snap.Runtime.AppliedRunning != ar {
				t.Fatalf("step %d appliedRunning = %v, want %v", idx, snap.Runtime.AppliedRunning, ar)
			}
			if dr, ok := step.Expect["desiredRunning"].(bool); ok && snap.Runtime.DesiredRunning != dr {
				t.Fatalf("step %d desiredRunning = %v, want %v", idx, snap.Runtime.DesiredRunning, dr)
			}
			if wantIDs, ok := step.Expect["profileIds"].([]any); ok {
				gotIDs := make([]any, 0, len(snap.Catalog.Profiles))
				for _, p := range snap.Catalog.Profiles {
					var id string
					_ = json.Unmarshal(p.Metadata["id"], &id)
					gotIDs = append(gotIDs, id)
				}
				if !reflect.DeepEqual(gotIDs, wantIDs) {
					t.Fatalf("step %d profileIds = %v, want %v", idx, gotIDs, wantIDs)
				}
			}
			if wantCur, ok := step.Expect["currentProfileId"].(string); ok {
				var gotCur string
				_ = json.Unmarshal(snap.Catalog.Settings["currentProfileId"], &gotCur)
				if gotCur != wantCur {
					t.Fatalf("step %d currentProfileId = %q, want %q", idx, gotCur, wantCur)
				}
			}

		case "assertPresentation":
			app.retainAppliedSettings(context.Background())
			got := app.Presentation()
			if v, ok := step.Expect["hasActiveProfile"].(bool); ok && got.HasActiveProfile != v {
				t.Fatalf("step %d hasActiveProfile = %v, want %v", idx, got.HasActiveProfile, v)
			}
			if v, ok := step.Expect["mode"].(string); ok && got.Mode != v {
				t.Fatalf("step %d mode = %q, want %q", idx, got.Mode, v)
			}
			if v, ok := step.Expect["globalModeEnabled"].(bool); ok && got.GlobalModeEnabled != v {
				t.Fatalf("step %d globalModeEnabled = %v, want %v", idx, got.GlobalModeEnabled, v)
			}
			if v, ok := step.Expect["themeMode"].(string); ok && got.ThemeMode != v {
				t.Fatalf("step %d themeMode = %q, want %q", idx, got.ThemeMode, v)
			}
			if v, ok := step.Expect["pureBlack"].(bool); ok && got.PureBlack != v {
				t.Fatalf("step %d pureBlack = %v, want %v", idx, got.PureBlack, v)
			}
			if v, ok := step.Expect["notificationTitle"].(string); ok && got.NotificationTitle != v {
				t.Fatalf("step %d notificationTitle = %q, want %q", idx, got.NotificationTitle, v)
			}

		case "assertHttpCalls":
			if step.ExpectCount != nil && int(httpStub.calls.Load()) != *step.ExpectCount {
				t.Fatalf("step %d HTTP calls = %d, want %d", idx, httpStub.calls.Load(), *step.ExpectCount)
			}

		case "advanceSeconds":
			clock.Add(int64(time.Duration(step.Seconds) * time.Second))

		case "checkNotices":
			at, err := time.Parse(time.RFC3339, step.AtRFC3339)
			if err != nil {
				t.Fatalf("step %d parse atRfc3339: %v", idx, err)
			}
			app.checkNotices(context.Background(), at)

		case "assertNotices":
			if step.ExpectCount != nil && platform.count() != *step.ExpectCount {
				t.Fatalf("step %d notices count = %d, want %d", idx, platform.count(), *step.ExpectCount)
			}
			if step.FirstNotice != nil {
				platform.noticeMu.Lock()
				first := platform.notices[0]
				platform.noticeMu.Unlock()
				if v, ok := step.FirstNotice["title"].(string); ok && first.Title != v {
					t.Fatalf("step %d notice title = %q, want %q", idx, first.Title, v)
				}
				if v, ok := jsonInt(step.FirstNotice["days"]); ok && first.Days != v {
					t.Fatalf("step %d notice days = %d, want %d", idx, first.Days, v)
				}
				if v, ok := step.FirstNotice["locale"].(string); ok && first.Locale != v {
					t.Fatalf("step %d notice locale = %q, want %q", idx, first.Locale, v)
				}
				if v, ok := step.FirstNotice["supportUrl"].(string); ok && first.SupportURL != v {
					t.Fatalf("step %d notice supportUrl = %q, want %q", idx, first.SupportURL, v)
				}
			}

		case "reopen":
			if err := app.Close(); err != nil {
				t.Fatalf("step %d close: %v", idx, err)
			}
			app, err = Open(buildOpts())
			if err != nil {
				t.Fatalf("step %d reopen: %v", idx, err)
			}

		case "inspectBlobZip":
			data := blobs[step.BlobRef]
			archive, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
			if err != nil {
				t.Fatalf("step %d open zip: %v", idx, err)
			}
			names := map[string]bool{}
			for _, f := range archive.File {
				names[f.Name] = true
			}
			for _, want := range step.ExpectEntries {
				if !names[want] {
					t.Fatalf("step %d zip missing %q (have: %v)", idx, want, names)
				}
			}

		case "restoreBackupIntoFreshApp":
			fresh := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
			blob := upload(t, fresh, blobs[step.BlobRef])
			request(t, fresh, "restore-fresh", "backup.restore", map[string]any{"token": blob.Token, "replace": step.Replace})
			waitDomain(t, fresh, "restore-fresh")
			if step.ExpectProfileSource != nil {
				rec, err := fresh.ProfileSource(step.ExpectProfileSource.ProfileID)
				if err != nil || rec.Source != step.ExpectProfileSource.Source {
					t.Fatalf("step %d restored source mismatch: rec=%+v err=%v", idx, rec, err)
				}
			}
			if step.ExpectSettingContains != nil {
				rawSetting := fresh.Snapshot().Catalog.Settings[step.ExpectSettingContains.Key]
				if !bytes.Contains(rawSetting, []byte(step.ExpectSettingContains.Substring)) {
					t.Fatalf("step %d restored setting %s = %s missing %q", idx, step.ExpectSettingContains.Key, string(rawSetting), step.ExpectSettingContains.Substring)
				}
			}

		case "rejectUnsafeZipRestore":
			var buf bytes.Buffer
			zw := zip.NewWriter(&buf)
			for name, body := range step.Entries {
				w, err := zw.Create(name)
				if err != nil {
					t.Fatal(err)
				}
				_, _ = w.Write([]byte(body))
			}
			_ = zw.Close()
			target := openTestApp(t, options(t, t.TempDir(), &testEngine{}, make(chan time.Time)))
			waitCondition(t, func() bool { return target.Snapshot().Runtime.AppliedGeneration > 0 })
			target.retainAppliedSettings(context.Background())
			bad := upload(t, target, buf.Bytes())
			revBefore := target.Snapshot().Catalog.Revision
			request(t, target, "unsafe-restore", "backup.restore", map[string]any{"token": bad.Token, "replace": true})
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			res, err := target.Await(ctx, "unsafe-restore")
			cancel()
			if err != nil || res.Status != step.ExpectStatus || target.Snapshot().Catalog.Revision != revBefore {
				t.Fatalf("step %d unsafe zip restore: res=%+v err=%v rev=%d/%d", idx, res, err, target.Snapshot().Catalog.Revision, revBefore)
			}

		default:
			t.Fatalf("step %d: unknown action %q", idx, step.Action)
		}
	}
}

func assertGoldenAPIResponse(t *testing.T, raw []byte, expectOk *goldenOkCheck, expectErr *goldenErrCheck) {
	t.Helper()
	var env struct {
		APIVersion  int               `json:"apiVersion"`
		OperationID string            `json:"operationId"`
		Result      json.RawMessage   `json:"result"`
		Error       *backend.APIError `json:"error"`
	}
	if err := json.Unmarshal(raw, &env); err != nil {
		t.Fatalf("decode response: %v (%s)", err, string(raw))
	}
	if expectErr != nil {
		if env.Error == nil {
			t.Fatalf("expected error, got ok response: %s", string(raw))
		}
		if expectErr.Code != "" && env.Error.Code != expectErr.Code {
			t.Fatalf("error.code = %q, want %q", env.Error.Code, expectErr.Code)
		}
		if expectErr.ErrorCode != "" && env.Error.ErrorCode != expectErr.ErrorCode {
			t.Fatalf("error.errorCode = %q, want %q", env.Error.ErrorCode, expectErr.ErrorCode)
		}
		if expectErr.MessageContains != "" && !strings.Contains(env.Error.Message, expectErr.MessageContains) {
			t.Fatalf("error.message = %q does not contain %q", env.Error.Message, expectErr.MessageContains)
		}
		return
	}
	if env.Error != nil {
		t.Fatalf("unexpected API error: %+v", env.Error)
	}
	if expectOk == nil {
		return
	}
	var decoded any
	if err := decodeJSONUseNumber(env.Result, &decoded); err != nil {
		t.Fatalf("decode result: %v", err)
	}
	if expectOk.Exact != nil && !reflect.DeepEqual(decoded, expectOk.Exact) {
		t.Fatalf("result = %#v, want %#v", decoded, expectOk.Exact)
	}
	if expectOk.IsObject {
		if _, ok := decoded.(map[string]any); !ok {
			t.Fatalf("expected JSON object result, got %T", decoded)
		}
	}
	if obj, ok := decoded.(map[string]any); ok {
		for _, k := range expectOk.RequiredKeys {
			if _, exists := obj[k]; !exists {
				t.Fatalf("result missing required key %q", k)
			}
		}
		for k, want := range expectOk.FieldEquals {
			if !reflect.DeepEqual(obj[k], want) {
				t.Fatalf("result[%q] = %#v, want %#v", k, obj[k], want)
			}
		}
		for dotPath, want := range expectOk.PathEquals {
			got := walkDotPath(obj, dotPath)
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("result.%s = %#v, want %#v", dotPath, got, want)
			}
		}
		if len(expectOk.StatusOneOf) > 0 {
			status, _ := obj["status"].(string)
			matched := false
			for _, allowed := range expectOk.StatusOneOf {
				if status == allowed {
					matched = true
					break
				}
			}
			if !matched {
				t.Fatalf("status = %q, want one of %v", status, expectOk.StatusOneOf)
			}
		}
		if expectOk.ErrorContains != "" {
			errText, _ := obj["error"].(string)
			if !strings.Contains(errText, expectOk.ErrorContains) {
				t.Fatalf("result.error = %q does not contain %q", errText, expectOk.ErrorContains)
			}
		}
		if expectOk.CollectionCount > 0 {
			cols, _ := obj["collections"].(map[string]any)
			if len(cols) != expectOk.CollectionCount {
				t.Fatalf("collections count = %d, want %d", len(cols), expectOk.CollectionCount)
			}
		}
	}
}

func assertGoldenReceipt(t *testing.T, idx int, receipt Receipt, check *goldenReceiptCheck) {
	t.Helper()
	if check == nil {
		return
	}
	if check.Status != "" && receipt.Status != check.Status {
		t.Fatalf("step %d receipt.status = %q, want %q (receipt=%+v)", idx, receipt.Status, check.Status, receipt)
	}
	if check.ErrorCode != "" && receipt.ErrorCode != check.ErrorCode {
		t.Fatalf("step %d receipt.errorCode = %q, want %q (receipt=%+v)", idx, receipt.ErrorCode, check.ErrorCode, receipt)
	}
	if check.ProfileID != "" && receipt.ProfileID != check.ProfileID {
		t.Fatalf("step %d receipt.profileId = %q, want %q", idx, receipt.ProfileID, check.ProfileID)
	}
	if check.HasRuntimeOperationID != nil && (receipt.RuntimeOperationID != "") != *check.HasRuntimeOperationID {
		t.Fatalf("step %d hasRuntimeOperationId = %v, want %v (id=%q)", idx, receipt.RuntimeOperationID != "", *check.HasRuntimeOperationID, receipt.RuntimeOperationID)
	}
	if check.HasBlob != nil && (receipt.Blob != nil) != *check.HasBlob {
		t.Fatalf("step %d hasBlob = %v, want %v", idx, receipt.Blob != nil, *check.HasBlob)
	}
}

func walkDotPath(obj map[string]any, dotPath string) any {
	var cur any = obj
	for _, seg := range strings.Split(dotPath, ".") {
		m, ok := cur.(map[string]any)
		if !ok {
			return nil
		}
		cur = m[seg]
	}
	return cur
}

func decodeJSONUseNumber(raw []byte, dst any) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	return dec.Decode(dst)
}

func jsonUint64(v any) (uint64, bool) {
	switch n := v.(type) {
	case json.Number:
		u, err := strconv.ParseUint(n.String(), 10, 64)
		return u, err == nil
	case float64:
		return uint64(n), true
	default:
		return 0, false
	}
}

func jsonInt(v any) (int, bool) {
	switch n := v.(type) {
	case json.Number:
		i, err := strconv.Atoi(n.String())
		return i, err == nil
	case float64:
		return int(n), true
	default:
		return 0, false
	}
}

func cloneMap(in map[string]any) map[string]any {
	if in == nil {
		return nil
	}
	raw, _ := json.Marshal(in)
	var out map[string]any
	_ = decodeJSONUseNumber(raw, &out)
	return out
}

func TestGoldenServicePreservesLargeNumericIDs(t *testing.T) {
	raw := []byte(`{"id":9007199254740993,"nested":{"id":9007199254740993}}`)
	var decoded map[string]any
	if err := decodeJSONUseNumber(raw, &decoded); err != nil {
		t.Fatalf("decodeJSONUseNumber: %v", err)
	}
	cloned := cloneMap(decoded)
	reencoded, err := json.Marshal(cloned)
	if err != nil {
		t.Fatalf("marshal cloned: %v", err)
	}
	if !bytes.Contains(reencoded, []byte(`9007199254740993`)) {
		t.Fatalf("expected exact large integer 9007199254740993 after cloneMap, got %s", string(reencoded))
	}
}
