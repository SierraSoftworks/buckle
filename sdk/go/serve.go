package buckle

import (
	"context"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	mathrand "math/rand/v2"
	"slices"
	"strings"
	"sync"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/keepalive"
	"google.golang.org/grpc/status"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

// plugin is one that runs. It outlives its sessions.
type plugin struct {
	Plugin
	Config
	conn
	// The token that it was started with.
	enrolment string
	// Ends when the plugin does, which is after the runs in progress have.
	life    context.Context
	drivers map[string]*Driver
	reports *reports

	mu       sync.Mutex
	session  *session
	targets  map[string]*lane
	draining bool
	// Refusals that no session was there to take.
	refused []*refusal
}

// lane keeps to one thing at a time that changes a target.
type lane struct {
	sync.RWMutex
	// Limits what is asked of the system at once.
	looking chan struct{}

	mu     sync.Mutex
	labels map[string]string
	// Makes the digests of what is on the target. Until the server has said which,
	// it is one that nobody else has.
	key []byte
	// Stops the runs on it, by unit.
	runs map[string]running
}

// Serve runs the plugin until ctx is done: it connects, does what the server
// asks, and connects again when it has to. It returns an error only for what
// trying again can't help, such as a token that the server refuses.
func Serve(ctx context.Context, p Plugin, c Config) error {
	if c.Name == "" {
		c.Name = p.Name
	}
	if c.Log == nil {
		c.Log = slog.Default()
	}
	if c.Grace == 0 {
		c.Grace = 30 * time.Second
	}
	run := &plugin{Plugin: p, Config: c, drivers: map[string]*Driver{}, targets: map[string]*lane{}}
	if c.Name == "" {
		return errors.New("the plugin has no name")
	}
	for i := range p.Drivers {
		d := &p.Drivers[i]
		if d.Name == "" || d.Plan == nil {
			return fmt.Errorf("driver %d of %s needs a Name and a Plan", i+1, c.Name)
		}
		for _, schema := range []string{d.UnitSchema, d.TargetSchema} {
			if schema != "" && !json.Valid([]byte(schema)) {
				return fmt.Errorf("a schema of the driver %s is not JSON", d.Name)
			}
		}
		run.drivers[d.Name] = d
	}
	address, creds, err := c.address()
	if err != nil {
		return err
	}
	channel, err := grpc.NewClient(address,
		grpc.WithTransportCredentials(creds),
		grpc.WithKeepaliveParams(keepalive.ClientParameters{
			Time: 30 * time.Second, Timeout: 20 * time.Second, PermitWithoutStream: true,
		}),
	)
	if err != nil {
		return err
	}
	defer channel.Close()
	run.client = pluginpb.NewPluginsClient(channel)
	run.token, run.enrolment = c.Token, c.Token
	if c.StateDir != "" {
		unlock, err := lock(c.StateDir)
		if err != nil {
			return err
		}
		defer unlock()
	}
	if run.reports, err = openReports(c.StateDir, c.Log); err != nil {
		return err
	}
	if token := savedToken(c.StateDir, c.Token); token != "" && c.IdentityFile == "" {
		run.token = token
		run.Config.Token = token
	}

	// Runs that are in progress may end, and be reported, after ctx has.
	work, stop := context.WithCancel(context.WithoutCancel(ctx))
	defer stop()
	run.life = work
	go func() {
		<-ctx.Done()
		run.mu.Lock()
		run.draining = true
		run.mu.Unlock()
		select {
		case <-run.reports.settled():
		case <-time.After(c.Grace):
			c.Log.Warn("ending before the runs in progress were done or reported")
		}
		stop()
	}()
	return run.serve(work)
}

func (p *plugin) serve(ctx context.Context) error {
	wait := time.Second
	for ctx.Err() == nil {
		began := time.Now()
		err := newSession(p).run(ctx)
		if ctx.Err() != nil {
			return nil
		}
		// A file brings another identity in time. A token stays as it is.
		if ids, _ := p.reports.pending(); status.Code(err) == codes.PermissionDenied && p.IdentityFile == "" && len(ids) == 0 {
			return fmt.Errorf("the server refuses this plugin: %s", reason(err))
		}
		if time.Since(began) > time.Minute {
			wait = time.Second
		}
		if p.isDraining() {
			wait = min(wait, time.Second)
		}
		p.Log.Warn("the session with the server ended", "error", reason(err), "again_in", wait.String())
		select {
		case <-ctx.Done():
		case <-time.After(wait/2 + mathrand.N(wait)):
		}
		wait = min(2*wait, time.Minute)
	}
	return nil
}

func (p *plugin) isDraining() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.draining
}

func reason(err error) string {
	if s, ok := status.FromError(err); ok && err != nil {
		if s.Code() == codes.Unavailable {
			return "the server is not reachable: " + s.Message()
		}
		return s.Message()
	}
	return fmt.Sprint(err)
}

func (p *plugin) lane(target string) *lane {
	p.mu.Lock()
	defer p.mu.Unlock()
	l := p.targets[target]
	if l == nil {
		key := make([]byte, 32)
		_, _ = rand.Read(key)
		l = &lane{key: key, looking: make(chan struct{}, 4), runs: map[string]running{}}
		p.targets[target] = l
	}
	return l
}

// A driver has this long to plan, and to check: nothing is applied to the target
// meanwhile.
const (
	patience     = 5 * time.Minute
	checkingTime = time.Minute
)

// running is a run that can still be stopped.
type running struct {
	unit string
	stop context.CancelCauseFunc
}

// look calls do while nothing changes the target.
func (l *lane) look(ctx context.Context, do func(context.Context)) {
	select {
	case l.looking <- struct{}{}:
	case <-ctx.Done():
		return
	}
	defer func() { <-l.looking }()
	l.RLock()
	defer l.RUnlock()
	ctx, cancel := context.WithTimeout(ctx, patience)
	defer cancel()
	do(ctx)
}

// saw keeps what work says of the target for whatever comes without any.
func (l *lane) saw(work *pluginpb.Work) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if work.GetTarget() != nil {
		l.labels = work.Target.Labels
	}
	if key := work.GetTarget().GetFingerprintKey(); len(key) > 0 {
		l.key = key
	}
}

func (l *lane) last() (labels map[string]string, key []byte) {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.labels, l.key
}

// tell says something in whichever session there is, or not at all.
func (p *plugin) tell(m *pluginpb.FromPlugin) {
	p.mu.Lock()
	s := p.session
	p.mu.Unlock()
	if s != nil {
		s.tell(m)
	}
}

// refusal is the answer to an Apply that was not carried out. Nobody acknowledges
// one, and the server waits for it.
type refusal struct {
	*pluginpb.Planned
	// When it was told, which a connection that was about to end may have lost.
	told time.Time
}

func (p *plugin) refuse(m *pluginpb.Planned) {
	of := &refusal{Planned: m}
	p.mu.Lock()
	p.refused = append(p.refused, of)
	if p.session != nil {
		of.told = time.Now()
	}
	p.mu.Unlock()
	p.tellPlanned(m)
}

// refusals are those that the server may not have.
func (p *plugin) refusals() []*refusal {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.refused = slices.DeleteFunc(p.refused, func(r *refusal) bool {
		return !r.told.IsZero() && time.Since(r.told) > time.Minute
	})
	return slices.Clone(p.refused)
}

// What was asked for in a session is answered in it: in the next one, it would
// pass for the answer to another question.
func (s *session) tellPlanned(m *pluginpb.Planned) {
	s.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Planned{Planned: m}})
}

func (s *session) tellStatus(m *pluginpb.Status) {
	s.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Status{Status: m}})
}

func (s *session) tellObserved(m *pluginpb.Observed) {
	s.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Observed{Observed: m}})
}

func (p *plugin) tellPlanned(m *pluginpb.Planned) {
	p.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Planned{Planned: m}})
}

func (p *plugin) tellStatus(m *pluginpb.Status) {
	p.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Status{Status: m}})
}

func (p *plugin) tellFinished(m *pluginpb.Finished) {
	p.tell(&pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Finished{Finished: m}})
}

// session is one connection to the server.
type session struct {
	*plugin
	ctx context.Context
	out chan *pluginpb.FromPlugin
	// Closed once nothing is taken from out any more.
	over   chan struct{}
	leases map[string]*watch
}

func newSession(p *plugin) *session {
	return &session{plugin: p, out: make(chan *pluginpb.FromPlugin, 16), over: make(chan struct{}), leases: map[string]*watch{}}
}

func (s *session) tell(m *pluginpb.FromPlugin) {
	select {
	case s.out <- m:
	case <-s.over:
	}
}

func (s *session) run(ctx context.Context) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	s.ctx = ctx
	identity, keys, err := s.identity(ctx)
	if err != nil {
		return err
	}
	stream, err := s.client.Connect(ctx)
	if err != nil {
		return err
	}
	hello := &pluginpb.Register{
		Name: s.Config.Name, Version: s.Version,
		Token: s.Config.Token, Identity: identity, IdentityKeys: keys,
	}
	hello.UnreportedRuns, _ = s.reports.pending()
	for _, r := range s.refusals() {
		hello.UnreportedRuns = append(hello.UnreportedRuns, r.Run)
	}
	for _, d := range s.drivers {
		hello.Drivers = append(hello.Drivers, &pluginpb.Driver{
			Name: d.Name, Version: s.Version,
			UnitSchema: d.UnitSchema, TargetSchema: d.TargetSchema,
			Traits: &pluginpb.Traits{State: d.KeepsState, Lock: d.NotTwice, ExactApproval: !d.LooseApproval},
		})
	}
	register := func(r *pluginpb.Register) *pluginpb.FromPlugin {
		return &pluginpb.FromPlugin{Message: &pluginpb.FromPlugin_Register{Register: r}}
	}
	if err := stream.Send(register(hello)); err != nil {
		_, err = stream.Recv()
		return err
	}
	go func() {
		defer close(s.over)
		for {
			select {
			case <-ctx.Done():
				return
			case m := <-s.out:
				err := stream.Send(m)
				if errors.Is(err, io.EOF) {
					return // Recv says why.
				}
				if err != nil {
					s.Log.Error("something could not be told to the server", "error", err)
					cancel()
					return
				}
			}
		}
	}()
	go s.renew(ctx, identity, func(identity, keys string) {
		s.tell(register(&pluginpb.Register{Name: s.Config.Name, Identity: identity, IdentityKeys: keys}))
	})
	for {
		m, err := stream.Recv()
		if err != nil {
			return err
		}
		s.hear(m)
	}
}

// renew presents a fresh identity before the one in use expires.
func (s *session) renew(ctx context.Context, used string, present func(identity, keys string)) {
	for {
		until, ok := expires(used)
		if !ok {
			return
		}
		// Whoever keeps the file writes the next one well ahead.
		wait := max(time.Until(until)/3, 5*time.Second)
		select {
		case <-ctx.Done():
			return
		case <-time.After(wait):
		}
		identity, keys, err := s.identity(ctx)
		if err != nil {
			s.Log.Warn("no fresh identity", "error", err)
			continue
		}
		if identity != used {
			present(identity, keys)
			used = identity
		}
	}
}

// expires is when a token does. The server checks it; this only has to know
// when to look for another.
func expires(token string) (time.Time, bool) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return time.Time{}, false
	}
	data, err := base64.RawURLEncoding.DecodeString(parts[1])
	var claims struct {
		Exp float64 `json:"exp"`
	}
	if err != nil || json.Unmarshal(data, &claims) != nil || claims.Exp == 0 {
		return time.Time{}, false
	}
	return time.Unix(int64(claims.Exp), 0), true
}

func (s *session) welcome(w *pluginpb.Welcome) {
	if w.Token != "" {
		s.use(w.Token)
		if s.IdentityFile == "" {
			enrolled := s.enrolment
			s.Config.Token = w.Token
			if s.StateDir == "" {
				s.Log.Warn("the server gave this plugin a token of its own, which is lost when it ends: set BUCKLE_STATE_DIR")
			} else if err := saveToken(s.StateDir, enrolled, w.Token); err != nil {
				s.Log.Error("the token that the server gave out can't be kept", "error", err)
			}
		}
	}
	if w.Session == "" {
		return
	}
	s.Log.Info("connected", "server", s.Server, "version", w.ServerVersion, "standing", w.Standing)
	s.mu.Lock()
	s.plugin.session = s
	s.mu.Unlock()
	context.AfterFunc(s.ctx, func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		if s.plugin.session == s {
			s.plugin.session = nil
		}
	})
	// What the server does not have yet, and again until it says that it has.
	go func() {
		for _, r := range s.refusals() {
			s.mu.Lock()
			r.told = time.Now()
			s.mu.Unlock()
			s.tellPlanned(r.Planned)
		}
		for {
			_, done := s.reports.pending()
			for _, report := range done {
				s.tellFinished(report)
			}
			select {
			case <-s.ctx.Done():
				return
			case <-time.After(30 * time.Second):
			}
		}
	}()
}

func (s *session) hear(m *pluginpb.ToPlugin) {
	switch m := m.Message.(type) {
	case *pluginpb.ToPlugin_Welcome:
		s.welcome(m.Welcome)
	case *pluginpb.ToPlugin_Lease:
		s.lease(m.Lease)
	case *pluginpb.ToPlugin_Plan:
		go s.plan(s.ctx, m.Plan)
	case *pluginpb.ToPlugin_Apply:
		s.apply(m.Apply)
	case *pluginpb.ToPlugin_Check:
		go s.check(s.ctx, m.Check)
	case *pluginpb.ToPlugin_Act:
		a := m.Act
		s.tellFinished(&pluginpb.Finished{
			Scope: a.Scope, Run: a.Run, Revision: a.Work.GetRevision(),
			Error: fmt.Sprintf("The driver %s has no action %q.", a.Scope.GetDriver(), a.Action),
			What:  &pluginpb.Finished_Acted{Acted: &pluginpb.Acted{Action: a.Action}},
		})
	case *pluginpb.ToPlugin_Cancel:
		s.cancel(m.Cancel)
	case *pluginpb.ToPlugin_Ack:
		s.reports.acknowledge(m.Ack.Reports)
	}
}

func (s *session) cancel(c *pluginpb.Cancel) {
	l := s.lane(c.Scope.GetTarget())
	l.mu.Lock()
	defer l.mu.Unlock()
	named := map[string]bool{}
	for _, unit := range c.Scope.GetUnits() {
		named[unit] = true
	}
	for _, run := range l.runs {
		if len(named) == 0 || named[run.unit] {
			run.stop(fmt.Errorf("stopped: %s", c.Reason))
		}
	}
}
