package service

import (
	"encoding/json"
	"os"
	"testing"
	"time"
)

type apiV1Contract struct {
	APIVersion          int                        `json:"apiVersion"`
	Queries             []string                   `json:"queries"`
	RuntimeCommands     []string                   `json:"runtimeCommands"`
	ApplicationCommands []string                   `json:"applicationCommands"`
	GoldenPayloads      map[string]json.RawMessage `json:"goldenPayloads"`
}

func loadAPIContract(t *testing.T) apiV1Contract {
	t.Helper()
	raw, err := os.ReadFile("api_v1_contract.json")
	if err != nil {
		t.Fatalf("read api_v1_contract.json: %v", err)
	}
	var contract apiV1Contract
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatalf("decode api_v1_contract.json: %v", err)
	}
	return contract
}

func TestAPIv1ContractMethodParity(t *testing.T) {
	contract := loadAPIContract(t)
	if contract.APIVersion != 1 {
		t.Fatalf("unexpected contract apiVersion %d", contract.APIVersion)
	}

	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))

	seen := map[string]bool{}
	all := append(append([]string{}, contract.Queries...), contract.RuntimeCommands...)
	all = append(all, contract.ApplicationCommands...)
	for i, method := range all {
		if seen[method] {
			t.Fatalf("duplicate method %q in api_v1_contract.json", method)
		}
		seen[method] = true

		payload, err := json.Marshal(map[string]any{
			"apiVersion":  1,
			"operationId": "contract-" + method + "-" + string(rune('a'+(i%26))),
			"method":      method,
			"params":      map[string]any{},
		})
		if err != nil {
			t.Fatalf("marshal %s: %v", method, err)
		}
		raw := app.Handle(payload)
		var resp struct {
			Error *struct {
				Code    string `json:"code"`
				Message string `json:"message"`
			} `json:"error"`
		}
		if err := json.Unmarshal(raw, &resp); err != nil {
			t.Fatalf("decode response for %s: %v", method, err)
		}
		if resp.Error != nil && (resp.Error.Message == "unsupported application command" || resp.Error.Message == "unsupported runtime command") {
			t.Fatalf("method %q declared in api_v1_contract.json is unsupported by Go App.Handle: %s", method, resp.Error.Message)
		}
	}
}

func TestAPIv1ContractCapabilitiesAndSnapshotShape(t *testing.T) {
	contract := loadAPIContract(t)
	engine := &testEngine{}
	app := openTestApp(t, options(t, t.TempDir(), engine, make(chan time.Time)))

	capRaw := app.Handle([]byte(`{"apiVersion":1,"operationId":"cap-1","method":"capabilities","params":{}}`))
	var capResp struct {
		APIVersion int            `json:"apiVersion"`
		Result     map[string]any `json:"result"`
	}
	if err := json.Unmarshal(capRaw, &capResp); err != nil {
		t.Fatalf("decode capabilities: %v", err)
	}
	var goldenCap map[string]any
	if err := json.Unmarshal(contract.GoldenPayloads["capabilities"], &goldenCap); err != nil {
		t.Fatalf("decode golden capabilities: %v", err)
	}
	for key := range goldenCap {
		if _, ok := capResp.Result[key]; !ok {
			t.Fatalf("capabilities response missing contract key %q", key)
		}
	}

	snapRaw := app.Handle([]byte(`{"apiVersion":1,"operationId":"snap-1","method":"snapshot","params":{}}`))
	var snapResp struct {
		APIVersion int            `json:"apiVersion"`
		Result     map[string]any `json:"result"`
	}
	if err := json.Unmarshal(snapRaw, &snapResp); err != nil {
		t.Fatalf("decode snapshot: %v", err)
	}
	var goldenSnap map[string]any
	if err := json.Unmarshal(contract.GoldenPayloads["snapshot"], &goldenSnap); err != nil {
		t.Fatalf("decode golden snapshot: %v", err)
	}
	for key := range goldenSnap {
		if _, ok := snapResp.Result[key]; !ok {
			t.Fatalf("snapshot response missing contract key %q", key)
		}
	}
}
