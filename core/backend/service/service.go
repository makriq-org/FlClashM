// Package service composes the portable application backend: profiles,
// subscriptions, settings, compilation, runtime commands and their API. Android
// supplies mechanisms; neither Flutter nor an Android class owns this lifetime.
package service

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"sync"
	"sync/atomic"
	"time"
	_ "time/tzdata"

	"core/backend"
	"core/backend/authoring"
	"core/backend/compile"
	"core/backend/profiles"
)

type Options struct {
	ReadProxyDefinition func(context.Context, string) (map[string]any, error)
	InspectProxy        func(context.Context, string) (map[string]any, error)
	ReadProxyPins       func(context.Context) (map[string]string, error)
	Directory           string
	LegacySettings      []byte
	ReadLegacySource    func(string) (string, error)
	LegacyRunning       bool
	LegacyTimeZone      string
	LegacyUTCOffset     int
	Compiler            *compile.Compiler
	ValidateSource      profiles.Validator
	Engine              backend.EngineAdapter
	Platform            backend.PlatformAdapter
	Nodes               backend.NodeOptions
	HTTPClient          profiles.HTTPClient
	DeviceHeaders       func(context.Context) (map[string]string, error)
	UserAgent           string
	Ticks               <-chan time.Time
	Now                 func() time.Time

	// ReadProviderResource resolves a runtime provider by name and kind (proxy/rule).
	// The host must enforce the 16 MiB read limit and never interpret names as paths.
	ReadProviderResource func(context.Context, string, string) ([]byte, error)
	RefreshNetwork       func(context.Context) error
}
type App struct {
	readProxyDefinition                 func(context.Context, string) (map[string]any, error)
	inspectProxy                        func(context.Context, string) (map[string]any, error)
	refreshNetwork                      func(context.Context) error
	linkSession                         linkSession
	qualityMu                           sync.Mutex
	readProviderResource                func(context.Context, string, string) ([]byte, error)
	noticeMu                            sync.Mutex
	networkRuleMu                       sync.Mutex
	lastNetworkRuleKey                  string
	now                                 func() time.Time
	runtimeMu                           sync.Mutex
	resetting                           atomic.Bool
	uiSequence                          atomic.Uint64 // API arrival order of ui.attach/ui.detach
	platform                            backend.PlatformAdapter
	presentationMu                      sync.Mutex
	presentationGeneration              uint64
	presentationTitle, presentationMode string
	presentationGroups                  []string
	presentationSelected                map[string]string
	presentationGlobalRule              bool
	pinMu                               sync.Mutex
	pinGeneration                       uint64
	pinProfileID                        string
	pinPreparedSelected                 map[string]any
	pinDialers                          map[string]string
	inspection                          backend.RuntimeInspection
	directory                           string
	transferMu                          sync.Mutex
	validateSource                      profiles.Validator
	runtime                             *backend.Backend
	profiles                            *profiles.Repository
	compiler                            *compile.Compiler
	operations                          *operationStore
	subscriptions                       *profiles.Subscriptions
	ctx                                 context.Context
	cancel                              context.CancelFunc
	workers                             sync.WaitGroup
	dataMu                              sync.Mutex
	eventMu                             sync.Mutex
	eventSequence                       uint64
	subscribers                         map[uint64]chan Event
	subscriberID                        uint64
}

// uiSequenceKey carries the arrival sequence of a UI session command.
type uiSequenceKey struct{}

type Snapshot struct {
	APIVersion int               `json:"apiVersion"`
	Sequence   uint64            `json:"seq"`
	Runtime    backend.Snapshot  `json:"runtime"`
	Catalog    profiles.Document `json:"catalog"`
}
type Event struct {
	APIVersion      int              `json:"apiVersion"`
	Sequence        uint64           `json:"seq"`
	Runtime         backend.Snapshot `json:"runtime"`
	CatalogRevision uint64           `json:"catalogRevision"`
	ResyncRequired  bool             `json:"resyncRequired,omitempty"`
}

func (a *App) NotifyPlatform(event backend.PlatformEvent) error {
	err := a.runtime.NotifyPlatform(event)
	if err == nil && event.Kind == "network" {
		a.evaluateNetworkRules(event)
	}
	return err
}

func Open(options Options) (*App, error) {
	if options.Compiler == nil || options.ValidateSource == nil {
		return nil, errors.New("backend compiler and source validator are required")
	}
	if options.Compiler.DecodeProfile == nil {
		options.Compiler.DecodeProfile = compile.DecodeProfile
	}
	operations, err := openOperations(options.Directory, options.LegacyRunning, options.LegacyTimeZone, options.LegacyUTCOffset)
	if err != nil {
		return nil, err
	}
	if nodes, ok := options.Compiler.Nodes.(*compile.ExternalCompiler); ok {
		key, err := loadNodeServiceKey(options.Directory)
		if err != nil {
			return nil, err
		}
		compiler, external := *options.Compiler, *nodes
		external.ServiceKey = key
		compiler.Nodes = &external
		options.Compiler = &compiler
	}
	repository, err := profiles.Open(options.Directory, options.ValidateSource)
	if err != nil {
		return nil, err
	}
	legacy := options.LegacySettings
	if len(legacy) == 0 {
		legacy = []byte(`{}`)
	}
	reader := options.ReadLegacySource
	if reader == nil {
		reader = func(id string) (string, error) {
			return profiles.ReadLegacySource(options.Compiler.Capabilities.ProfilesDir, id)
		}
	}
	if err = repository.Migrate(context.Background(), legacy, reader); err != nil {
		return nil, err
	}
	store, err := backend.NewFileStore(options.Directory)
	if err != nil {
		return nil, err
	}
	runtime, err := backend.Open(store, options.Compiler, options.Engine, nil, options.Platform, options.Nodes)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithCancel(context.Background())
	app := &App{directory: options.Directory, platform: options.Platform, inspection: options.Nodes.Inspection, runtime: runtime, profiles: repository, compiler: options.Compiler, validateSource: options.ValidateSource, operations: operations, ctx: ctx, cancel: cancel, subscribers: map[uint64]chan Event{}}
	app.readProviderResource = options.ReadProviderResource
	app.refreshNetwork = options.RefreshNetwork
	app.now = options.Now
	if app.now == nil {
		app.now = time.Now
	}
	if err = app.migrateNotices(options.LegacySettings); err != nil {
		cancel()
		_ = runtime.Close()
		return nil, err
	}
	app.workers.Go(func() { app.checkNotices(ctx, app.now()) })
	client := options.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 2 * time.Minute}
	}
	zone, zoneErr := time.LoadLocation(operations.document.LegacyTimeZone)
	if zoneErr != nil {
		zone = time.FixedZone("legacy", operations.document.LegacyUTCOffset)
	}
	app.readProxyDefinition = options.ReadProxyDefinition
	app.inspectProxy = options.InspectProxy
	app.subscriptions = &profiles.Subscriptions{Repository: repository, Client: client, DeviceHeaders: options.DeviceHeaders, UserAgent: options.UserAgent, Now: options.Now, LegacyTimeZone: zone, OnUpdated: app.profileUpdated, DecodeSource: options.Compiler.DecodeProfile}
	if options.ReadProxyPins != nil {
		app.workers.Go(func() { app.watchProxyPins(options.ReadProxyPins) })
	}
	runtimeEvents, detach := runtime.Subscribe(32)
	app.workers.Go(func() {
		defer detach()
		var retainedGeneration uint64
		for {
			select {
			case <-ctx.Done():
				return
			case _, ok := <-runtimeEvents:
				if !ok {
					return
				}
				if runtime.Snapshot().AppliedGeneration > 0 {
					generation := runtime.Snapshot().AppliedGeneration
					if generation != retainedGeneration {
						app.retainAppliedSettings(ctx)
						retainedGeneration = generation
					}
					operations.mu.Lock()
					complete := operations.document.BootstrapComplete
					operations.mu.Unlock()
					if !complete {
						_ = operations.disableBootstrap()
					}
				}
				app.publish()
			}
		}
	})
	ticks := options.Ticks
	var ticker *time.Ticker
	if ticks == nil {
		ticker = time.NewTicker(time.Minute)
		ticks = ticker.C
	}
	app.workers.Go(func() {
		if ticker != nil {
			defer ticker.Stop()
		}
		for {
			select {
			case <-ctx.Done():
				return
			case now, ok := <-ticks:
				if !ok {
					return
				}
				if lists, ok := app.compiler.Lists.(interface{ Refresh(context.Context) }); ok {
					app.workers.Go(func() { lists.Refresh(ctx) })
				}
				app.checkNotices(ctx, now)
				for _, id := range app.subscriptions.Due(now) {
					_, _ = app.submitInternal("subscription.refresh", map[string]any{"profileId": id, "deviceHeaders": true})
				}
			}
		}
	})
	operations.mu.Lock()
	bootstrap := !operations.document.BootstrapComplete && operations.document.LegacyResume
	operations.mu.Unlock()
	plan, _, err := runtime.Applied()
	if err != nil {
		_ = app.Close()
		return nil, err
	}
	if plan == nil && bootstrap && app.currentSourceMissing() {
		// Consume the one-time legacy resume before starting network work. An
		// interrupted download is reported, never replayed as a pending command.
		if err = operations.disableBootstrap(); err != nil {
			_ = app.Close()
			return nil, err
		}
		if _, err = app.deferredRuntime(backend.Request{APIVersion: backend.APIVersion, OperationID: newID("boot"), Method: "runtime.start"}); err != nil {
			_ = app.Close()
			return nil, err
		}
		return app, nil
	}
	method := "recover"
	var input backend.Input
	if plan == nil {
		method = "apply"
		input, err = app.captureInput()
		if bootstrap && err == nil {
			var captured compile.Input
			err = json.Unmarshal(input, &captured)
			if err == nil && captured.Profile == nil {
				// A damaged or skipped legacy selection must never resume using
				// a default plan that omits the user's proxies and routing rules.
				bootstrap = false
				err = operations.disableBootstrap()
			}
		}
		if bootstrap {
			method = "connect"
		} else if err == nil && runtime.Snapshot().DesiredRunning {
			// Without a committed plan, a persisted running intent comes from a
			// first connect that never succeeded. Withdraw it with the common
			// recovery rule before preparing the selected profile stopped; the
			// apply below inherits the durable stopped intent.
			_, err = runtime.Submit(backend.Request{APIVersion: backend.APIVersion, OperationID: newID("boot"), Method: "recover"})
		}
	}
	if err != nil {
		_ = app.Close()
		return nil, err
	}
	if _, err = runtime.Submit(backend.Request{APIVersion: backend.APIVersion, OperationID: newID("boot"), Method: method, Input: input}); err != nil {
		_ = app.Close()
		return nil, err
	}
	return app, nil
}
func newID(prefix string) string {
	nonce := make([]byte, 16)
	if _, err := rand.Read(nonce); err != nil {
		return prefix + "-" + time.Now().UTC().Format("20060102150405.000000000")
	}
	return prefix + "-" + hex.EncodeToString(nonce)
}
func (a *App) captureInput() (backend.Input, error) { return a.captureProfileInput(nil) }
func (a *App) captureProfileInput(profileID *string) (backend.Input, error) {
	for range 8 {
		catalog := a.profiles.Snapshot()
		var id string
		_ = json.Unmarshal(catalog.Settings["currentProfileId"], &id)
		if profileID != nil {
			id = *profileID
		}
		// Raw values keep member order of ordered engine maps such as
		// dns.nameserver-policy; the compiler decodes them as needed.
		settings := compile.Object{}
		for key, value := range catalog.Settings {
			settings[key] = json.RawMessage(value)
		}
		request := compile.Input{Version: 1, Settings: settings, CatalogRevision: catalog.Revision, Authoring: catalog.Authoring}
		custom := false
		if id != "" {
			record, err := a.profiles.Get(id)
			if err != nil {
				if a.profiles.Snapshot().Revision != catalog.Revision {
					continue
				}
				if !errors.Is(err, profiles.ErrNotFound) {
					return nil, err
				}
			} else {
				metadata := compile.Object{}
				for key, raw := range record.Metadata {
					metadata[key] = json.RawMessage(raw)
				}
				custom = string(record.Metadata["type"]) == `"custom"`
				request.Profile = &compile.RawProfile{ID: id, Text: record.Source, Metadata: metadata, Revision: record.Revision, SourceMissing: record.SourceMissing}
			}
		}
		if profileID != nil && request.Profile == nil {
			return nil, profiles.ErrNotFound
		}
		if request.Profile != nil && custom {
			used := map[string]bool{}
			all := false
			for _, row := range authoring.Scoped(catalog.Authoring["proxyGroups"], id) {
				var names []string
				_ = json.Unmarshal(row["use"], &names)
				for _, name := range names {
					used[name] = true
				}
				all = all || string(row["include-all-providers"]) == "true" || string(row["include-all"]) == "true"
			}
			request.Profiles = map[string]compile.RawProfile{}
			for _, entry := range catalog.Profiles {
				var label, kind, key string
				_ = json.Unmarshal(entry.Metadata["type"], &kind)
				_ = json.Unmarshal(entry.Metadata["id"], &key)
				_ = json.Unmarshal(entry.Metadata["label"], &label)
				if label == "" {
					label = key
				}
				if kind == "custom" || !all && !used[label] {
					continue
				}
				record, err := a.profiles.Get(key)
				if err != nil {
					return nil, err
				}
				meta := compile.Object{}
				for key, raw := range record.Metadata {
					meta[key] = json.RawMessage(raw)
				}
				request.Profiles[key] = compile.RawProfile{ID: key, Text: record.Source, Metadata: meta, Revision: record.Revision, SourceMissing: record.SourceMissing}
			}
		}
		if a.profiles.Snapshot().Revision != catalog.Revision {
			continue
		}
		raw, err := json.Marshal(request)
		return backend.Input(raw), err
	}
	return nil, profiles.ErrConflict
}
func (a *App) RuntimeSnapshot() backend.Snapshot {
	return a.runtime.Snapshot()
}
func (a *App) Snapshot() Snapshot {
	a.eventMu.Lock()
	defer a.eventMu.Unlock()
	return Snapshot{APIVersion: backend.APIVersion, Sequence: a.eventSequence, Runtime: a.runtime.Snapshot(), Catalog: a.profiles.Snapshot()}
}
func (a *App) publish() {
	a.eventMu.Lock()
	defer a.eventMu.Unlock()
	a.eventSequence++
	event := Event{APIVersion: backend.APIVersion, Sequence: a.eventSequence, Runtime: a.runtime.Snapshot(), CatalogRevision: a.profiles.Revision()}
	for _, channel := range a.subscribers {
		select {
		case channel <- event:
		default:
		drain:
			for {
				select {
				case <-channel:
				default:
					break drain
				}
			}
			overflow := event
			overflow.ResyncRequired = true
			channel <- overflow
		}
	}
}
func (a *App) Subscribe(capacity int) (Snapshot, <-chan Event, func()) {
	a.eventMu.Lock()
	defer a.eventMu.Unlock()
	if capacity < 1 {
		capacity = 1
	}
	if capacity > 256 {
		capacity = 256
	}
	channel := make(chan Event, capacity)
	a.subscriberID++
	id := a.subscriberID
	a.subscribers[id] = channel
	snapshot := Snapshot{APIVersion: backend.APIVersion, Sequence: a.eventSequence, Runtime: a.runtime.Snapshot(), Catalog: a.profiles.Snapshot()}
	var once sync.Once
	return snapshot, channel, func() {
		once.Do(func() {
			a.eventMu.Lock()
			defer a.eventMu.Unlock()
			if ch := a.subscribers[id]; ch != nil {
				delete(a.subscribers, id)
				close(ch)
			}
		})
	}
}
func (a *App) profileUpdated(ctx context.Context, id string, revision uint64) error {
	a.checkNotices(ctx, a.now())
	if a.isCurrent(id) {
		record, err := a.profiles.Get(id)
		if err != nil {
			return err
		}
		if err = a.customize(ctx, record.Metadata, false); err != nil {
			return err
		}
	}
	a.publish()
	// A download may update another profile, or a desired selection that never
	// committed. Background work only reapplies the profile actually in use.
	_, input, err := a.runtime.Applied()
	if err != nil {
		return err
	}
	var applied compile.Input
	_ = json.Unmarshal(input, &applied)
	if applied.Profile == nil || (applied.Profile.ID != id && !a.currentUsesProfile(id)) {
		return nil
	}
	catalog := a.profiles.Snapshot()
	var current string
	_ = json.Unmarshal(catalog.Settings["currentProfileId"], &current)
	if current != applied.Profile.ID {
		return nil
	}
	receipt, err := a.applyCurrent(newID("subscription"), false)
	if err != nil {
		return err
	}
	// Download completion alone is not a successful active-profile update. Wait
	// for its runtime result so rollback/failure reaches both UI and scheduling.
	_, err = a.runtime.Await(ctx, receipt.OperationID)
	return err
}
func (a *App) applyCurrent(id string, connect bool) (backend.Receipt, error) {
	a.runtimeMu.Lock()
	defer a.runtimeMu.Unlock()
	if a.resetting.Load() {
		return backend.Receipt{}, errors.New("data reset in progress")
	}
	generation := a.runtime.Snapshot().Generation
	input, err := a.captureInput()
	if err != nil {
		return backend.Receipt{}, err
	}
	method := "apply"
	if connect {
		method = "connect"
	}
	var captured compile.Input
	_ = json.Unmarshal(input, &captured)
	if captured.Profile == nil && a.runtime.Snapshot().DesiredRunning {
		if err := a.operations.disableBootstrap(); err != nil {
			return backend.Receipt{}, err
		}
		method = "stop"
		input = nil
	}
	return a.runtime.SubmitAtGeneration(backend.Request{APIVersion: backend.APIVersion, OperationID: id, Method: method, Input: input}, generation)
}
func (a *App) Close() error {
	a.cancel()
	a.linkSession.close()
	a.qualityMu.Lock()
	a.qualityMu.Unlock()
	a.workers.Wait()
	err := a.runtime.Close()
	a.eventMu.Lock()
	for id, channel := range a.subscribers {
		close(channel)
		delete(a.subscribers, id)
	}
	a.eventMu.Unlock()
	return err
}
func (a *App) ProfileSource(id string) (profiles.Record, error) { return a.profiles.Get(id) }
func (a *App) ExportSettings() ([]byte, error)                  { return a.profiles.ExportLegacy() }
