package main

import (
	"errors"
	"net/netip"
	"testing"

	"core/isolation"
	"core/state"
)

type runtimeStubResolver struct {
	owner isolation.Owner
	err   error
}

func (r runtimeStubResolver) Resolve(string, netip.AddrPort, netip.AddrPort) (isolation.Owner, error) {
	return r.owner, r.err
}

func TestParseOwnerAnswerRejectsBrokenPayloads(t *testing.T) {
	if _, err := parseOwnerAnswer(`{}`); err == nil {
		t.Fatal("missing uid must error, not parse as root")
	}
	if _, err := parseOwnerAnswer(`{"uid":0}`); err == nil {
		t.Fatal("missing packages must error")
	}
	if _, err := parseOwnerAnswer(`{"error":"denied"}`); err == nil {
		t.Fatal("error field must return an error")
	}
	owner, err := parseOwnerAnswer(`{"unknown":true}`)
	if err != nil || owner.Known {
		t.Fatalf("unknown answer = (%+v, %v)", owner, err)
	}
	owner, err = parseOwnerAnswer(`{"uid":0,"packages":[]}`)
	if err != nil || !owner.Known || owner.UID != 0 {
		t.Fatalf("root answer = (%+v, %v)", owner, err)
	}
	owner, err = parseOwnerAnswer(`{"uid":10123,"packages":["com.example.a","com.example.b"]}`)
	if err != nil || !owner.Known || owner.UID != 10123 || len(owner.Packages) != 2 {
		t.Fatalf("app answer = (%+v, %v)", owner, err)
	}
}

func TestHandleSetStatePreservesPolicyOnMalformedPayloadAndRefreshesGuard(t *testing.T) {
	savedState := *state.CurrentState
	defer func() {
		*state.CurrentState = savedState
		activeIsolationGuard.Store(nil)
	}()

	guard := isolation.NewGuard(isolation.Policy{Mode: isolation.Balanced}, runtimeStubResolver{
		owner: isolation.Owner{Known: true, UID: 10200, Packages: []string{"com.bank"}},
	})
	activeIsolationGuard.Store(guard)

	handleSetState(`{"vpn-props":{"accessControl":{"enable":true,"mode":"rejectSelected","rejectList":["com.bank"]}},"app-isolation":{"mode":"strict","source":"profile","hasAppRules":true}}`)
	if guard.Check("tcp", netip.MustParseAddrPort("172.19.0.1:12345"), netip.MustParseAddrPort("1.1.1.1:443")) {
		t.Fatal("live guard should enforce updated reject list")
	}

	// Malformed payload must not wipe active AccessControl or AppIsolation.
	handleSetState(`{"vpn-props":{"accessControl":{"enable":false}},"app-isolation":{"mode":123}}`)
	if state.CurrentState.AppIsolation.Mode != "strict" {
		t.Fatalf("mode after malformed payload = %q, want strict", state.CurrentState.AppIsolation.Mode)
	}
	if !state.CurrentState.VpnProps.AccessControl.Enable || len(state.CurrentState.VpnProps.AccessControl.RejectList) != 1 {
		t.Fatalf("access control corrupted after malformed payload: %+v", state.CurrentState.VpnProps.AccessControl)
	}
}

func TestIsolationOptionsReportsRuntimeStatus(t *testing.T) {
	savedState := *state.CurrentState
	defer func() {
		*state.CurrentState = savedState
		activeIsolationGuard.Store(nil)
	}()

	*state.CurrentState = state.State{
		AppIsolation: state.AppIsolationOptions{
			ProfileID:   "p1",
			Mode:        "balanced",
			Source:      "profile",
			HasAppRules: true,
		},
	}

	activeIsolationGuard.Store(nil)
	if got := isolationOptions("android"); got.Status != "inactive" || got.Mode != "balanced" || got.Source != "profile" {
		t.Fatalf("inactive options = %+v", got)
	}
	if got := isolationOptions("none"); got.Status != "unavailable" {
		t.Fatalf("unavailable options = %+v", got)
	}

	guard := isolation.NewGuard(isolation.Policy{
		Mode:   isolation.Balanced,
		Access: isolation.Access{Enabled: true, HasAppRules: true},
	}, runtimeStubResolver{err: errors.New("lookup timeout")})
	guard.SetCapability("procfs")
	activeIsolationGuard.Store(guard)
	if got := isolationOptions("procfs"); got.Status != "limited" {
		t.Fatalf("procfs options = %+v, want limited", got)
	}

	_ = guard.Check("tcp", netip.MustParseAddrPort("172.19.0.1:1000"), netip.MustParseAddrPort("1.1.1.1:443"))
	if got := isolationOptions("procfs"); got.Status != "degraded" || got.Detail != "lookup timeout" {
		t.Fatalf("degraded options = %+v", got)
	}
}
