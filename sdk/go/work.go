package buckle

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"runtime/debug"
	"slices"
	"strings"
	"time"

	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/durationpb"
	"google.golang.org/protobuf/types/known/timestamppb"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

// guard calls the driver to do what. A panic of it becomes an error, and that it
// takes long is logged.
func guard[T any](log *slog.Logger, what string, do func() (T, error)) (result T, err error) {
	began := time.Now()
	slow := time.AfterFunc(time.Minute, func() {
		log.Warn("the driver takes long to " + what)
	})
	defer func() {
		if !slow.Stop() {
			log.Info("the driver is done", "with", what, "after", time.Since(began).Round(time.Second).String())
		}
		if r := recover(); r != nil {
			log.Error("the driver panicked", "panic", r, "stack", string(debug.Stack()))
			err = fmt.Errorf("the driver panicked: %v", r)
		}
	}()
	return do()
}

// clean is text as a message can carry it.
func clean(text string) string { return strings.ToValidUTF8(text, "\uFFFD") }

// explain is err as the server shows it.
func explain(err error) *pluginpb.Error {
	said := &pluginpb.Error{Kind: "system", Message: clean(err.Error())}
	if s, ok := status.FromError(err); ok {
		said.Message = clean(s.Message())
	}
	var user *UserError
	if errors.As(err, &user) {
		said.Kind = "user"
		for _, advice := range user.Advice {
			said.Advice = append(said.Advice, clean(advice))
		}
	}
	return said
}

// inOneLine is for where there is room for a text only.
func inOneLine(err error) string {
	said := explain(err)
	return strings.Join(append([]string{said.Message}, said.Advice...), " ")
}

// planned is a unit with what has to be done to it.
type planned struct {
	unit   *Unit
	steps  []Step
	digest string
	// What an approval is for, where it is for less than all of it.
	approval string
}

func (p *plugin) unitOn(ctx context.Context, scope *pluginpb.Scope, path, revision string, removed bool) (*Unit, error) {
	given, err := p.rendered(ctx, scope.Target, path, revision)
	if err != nil {
		return nil, err
	}
	labels, _ := p.lane(scope.Target).last()
	unit := &Unit{
		Target:   &Target{Name: scope.Target, Labels: labels, Spec: []byte(given.Target)},
		Name:     strings.TrimPrefix(path, scope.Driver+"/"),
		Path:     path,
		Spec:     []byte(given.Spec),
		Files:    map[string][]byte{},
		Revision: revision,
		Removed:  removed,
		driver:   scope.Driver,
		states:   &p.conn,
		keeps:    p.drivers[scope.Driver].KeepsState,
	}
	for _, file := range given.Files {
		unit.Files[file.Path] = file.Data
	}
	unit.before = func(ctx context.Context) (*Unit, error) {
		if revision == "" || removed {
			return unit, nil
		}
		before, err := p.unitOn(ctx, scope, path, "", false)
		if status.Code(err) == codes.NotFound {
			return nil, nil
		}
		return before, err
	}
	return unit, nil
}

// How much text a plan may have: a message holds 4 MB.
const longest = 3 << 20

func (p *plugin) planUnit(ctx context.Context, scope *pluginpb.Scope, work *pluginpb.Work) (*planned, error) {
	d := p.drivers[scope.GetDriver()]
	if d == nil {
		return nil, fmt.Errorf("this plugin has no driver %q", scope.GetDriver())
	}
	if len(scope.Units) != 1 {
		return nil, fmt.Errorf("the driver %s plans one unit at a time, and was asked for %d", d.Name, len(scope.Units))
	}
	p.lane(scope.Target).saw(work)
	unit, err := p.unitOn(ctx, scope, scope.Units[0], work.GetRevision(), work.GetRemove())
	if err != nil {
		return nil, err
	}
	steps, err := guard(p.Log, "plan "+unit.Path, func() ([]Step, error) { return d.Plan(ctx, unit) })
	if err != nil {
		return nil, err
	}
	seen, size := map[string]bool{}, 0
	for i, step := range steps {
		switch {
		case step.ID == "":
			return nil, fmt.Errorf("the driver %s gave step %d of its plan no ID", d.Name, i+1)
		case seen[step.ID]:
			return nil, fmt.Errorf("the driver %s gave two steps of its plan the ID %s", d.Name, step.ID)
		case step.Kind == 0 || step.Do == nil:
			return nil, fmt.Errorf("the step %s of the driver %s needs a Kind and a Do", step.ID, d.Name)
		case step.Kind == Run && step.Diff != "":
			return nil, fmt.Errorf("the step %s of the driver %s is a Run with a Diff, which nobody is shown", step.ID, d.Name)
		}
		seen[step.ID] = true
		size += len(step.ID) + len(step.Summary) + len(step.Diff)
	}
	if size > longest {
		return nil, fmt.Errorf("the plan of %s has %d MB of text, and the server takes %d", unit.Path, size>>20, longest>>20)
	}
	_, key := p.lane(scope.Target).last()
	plan := &planned{unit: unit, steps: steps, digest: digest(unit, steps, key)}
	if d.LooseApproval {
		var same []Step
		for _, step := range steps {
			same = append(same, Step{ID: step.ID, Kind: step.Kind})
		}
		plan.approval = digest(unit, same, key)
	}
	return plan, nil
}

// digest is the same for the same plan alone. What a plan says may hold secrets
// that are then taken out of it, so the digest is made with a key that only this
// target has: nobody can try out values until one fits.
func digest(u *Unit, steps []Step, key []byte) string {
	sum := hmac.New(sha256.New, key)
	all := json.NewEncoder(sum)
	_ = all.Encode([]any{u.driver, u.Target.Name, u.Path, u.Removed})
	for _, s := range steps {
		_ = all.Encode([]any{s.ID, s.Kind, s.Summary, s.Diff})
	}
	return hex.EncodeToString(sum.Sum(nil))
}

func (p *planned) changes() []*pluginpb.Change {
	var changes []*pluginpb.Change
	for _, s := range p.steps {
		changes = append(changes, &pluginpb.Change{
			Id: clean(s.ID), Kind: pluginpb.Change_Kind(s.Kind), Summary: clean(s.Summary), Diff: clean(s.Diff),
		})
	}
	return changes
}

func (s *session) plan(ctx context.Context, m *pluginpb.Plan) {
	s.lane(m.Scope.GetTarget()).look(ctx, func(ctx context.Context) {
		if m.Work == nil {
			s.drift(ctx, m.Scope)
			return
		}
		said := &pluginpb.Planned{Scope: m.Scope, Revision: m.Work.Revision}
		if plan, err := s.planUnit(ctx, m.Scope, m.Work); s.ctx.Err() != nil {
			return
		} else if err != nil {
			s.failed("no plan", m.Scope, err)
			said.Error = inOneLine(err)
		} else {
			said.Digest, said.ApprovalDigest, said.Steps = plan.digest, plan.approval, plan.changes()
		}
		s.tellPlanned(said)
	})
}

// failed logs that there was an error, which the server has and shows. It may
// have a secret in it, that the server takes out and a log would keep.
func (p *plugin) failed(what string, scope *pluginpb.Scope, err error) {
	p.Log.Warn(what+"; the server shows why", "target", scope.GetTarget(), "units", scope.GetUnits())
	p.Log.Debug(what, "error", err)
}

// drift compares a unit with what was applied to it last.
func (s *session) drift(ctx context.Context, scope *pluginpb.Scope) {
	plan, err := s.planUnit(ctx, scope, nil)
	said := &pluginpb.Planned{Scope: scope, Drift: true}
	if err != nil {
		if s.ctx.Err() == nil && status.Code(err) != codes.NotFound {
			s.failed("could not look for drift", scope, err)
			said.Error = inOneLine(err)
			s.tellPlanned(said)
		}
		return
	}
	if len(plan.steps) > 0 {
		said.Digest, said.Steps = plan.digest, plan.changes()
	}
	s.tellPlanned(said)
}

// apply starts the run that m asks for, unless it is known.
func (p *plugin) apply(m *pluginpb.Apply) {
	if p.isDraining() {
		// Whoever serves the target next is asked again.
		return
	}
	if done, begun := p.reports.begin(m.Run); !begun {
		if done != nil {
			p.tellFinished(done)
		}
		return
	}
	p.mu.Lock()
	// It is asked for again, so another answer comes.
	p.refused = slices.DeleteFunc(p.refused, func(r *refusal) bool { return r.Run == m.Run })
	p.mu.Unlock()
	// From here on it can be stopped, also while it waits for its turn.
	l := p.lane(m.Scope.GetTarget())
	unit := strings.Join(m.Scope.GetUnits(), " ")
	ctx, stop := context.WithCancelCause(p.life)
	l.mu.Lock()
	l.runs[m.Run] = running{unit, stop}
	l.mu.Unlock()
	go func() {
		defer stop(nil)
		l.Lock()
		defer l.Unlock()
		began := time.Now()
		done := p.carryOut(ctx, m)
		l.mu.Lock()
		delete(l.runs, m.Run)
		l.mu.Unlock()
		if done == nil {
			return
		}
		done.Duration = durationpb.New(time.Since(began))
		p.Log.Info("applied", "units", m.Scope.GetUnits(), "succeeded", done.Succeeded)
		if err := p.reports.finish(done); err != nil {
			p.Log.Error("the report of a run can't be kept through a restart", "error", err)
		}
		p.tellFinished(done)
	}()
}

// carryOut does what was approved, or refuses to and returns nil.
func (p *plugin) carryOut(ctx context.Context, m *pluginpb.Apply) *pluginpb.Finished {
	revision := m.Work.GetRevision()
	looking, cancel := context.WithTimeout(ctx, patience)
	plan, err := p.planUnit(looking, m.Scope, m.Work)
	cancel()
	if ctx.Err() != nil {
		err = context.Cause(ctx)
	}
	approved := err == nil && (plan.digest == m.Digest || m.AnyPlan || m.Back != nil ||
		plan.approval != "" && plan.approval == m.ApprovalDigest)
	if !approved {
		said := &pluginpb.Planned{Scope: m.Scope, Run: m.Run, Revision: revision}
		if err != nil {
			said.Error = inOneLine(err)
		} else {
			said.Digest, said.ApprovalDigest, said.Steps = plan.digest, plan.approval, plan.changes()
		}
		p.Log.Info("not applied: the server shows why", "units", m.Scope.GetUnits())
		p.reports.drop(m.Run)
		p.refuse(said)
		return nil
	}
	plan.unit.run = m.Run
	done := &pluginpb.Finished{
		Scope: m.Scope, Run: m.Run, Revision: revision, PlanDigest: m.Digest, Succeeded: true,
	}
	tell := func(step Step, state string, err error) *pluginpb.Step {
		said := &pluginpb.Step{Revision: revision, PlanDigest: m.Digest, Id: clean(step.ID), State: state}
		if err != nil {
			said.Error = explain(err)
		}
		p.tellStatus(&pluginpb.Status{
			Scope: m.Scope, At: timestamppb.Now(), State: pluginpb.State_STATE_WORKING,
			Message: clean(step.Summary), Step: said,
		})
		return said
	}
	for _, step := range plan.steps {
		if done.Succeeded && ctx.Err() != nil {
			err := context.Cause(ctx)
			done.Succeeded, done.Error, done.ErrorDetail = false, clean(err.Error()), explain(err)
		}
		if !done.Succeeded {
			done.Steps = append(done.Steps, &pluginpb.Step{Id: clean(step.ID), State: "skipped"})
			continue
		}
		tell(step, "running", nil)
		_, err := guard(p.Log, "do "+step.ID+" of "+plan.unit.Path, func() (struct{}, error) {
			return struct{}{}, step.Do(ctx)
		})
		if ctx.Err() != nil && err != nil {
			err = context.Cause(ctx)
		}
		if err == nil {
			done.Steps = append(done.Steps, tell(step, "changed", nil))
			continue
		}
		done.Succeeded, done.Error, done.ErrorDetail = false, clean(err.Error()), explain(err)
		done.Steps = append(done.Steps, tell(step, "failed", err))
	}
	return done
}

// check answers once, or again and again until the time that m has.
func (s *session) check(ctx context.Context, m *pluginpb.Check) {
	for {
		for _, unit := range m.Scope.GetUnits() {
			s.lane(m.Scope.GetTarget()).look(ctx, func(ctx context.Context) {
				s.health(ctx, m.Scope, unit, m.Work, m.Occasion, m.Run)
			})
		}
		if m.Until == nil {
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(10 * time.Second):
		}
		if time.Now().After(m.Until.AsTime()) {
			return
		}
	}
}

// health says how unit does on the target of scope.
func (s *session) health(ctx context.Context, scope *pluginpb.Scope, path string, work *pluginpb.Work, occasion pluginpb.Occasion, run string) {
	d := s.drivers[scope.GetDriver()]
	if d == nil {
		return
	}
	health := &pluginpb.Health{Run: run, Occasion: occasion}
	if d.Check != nil {
		revision := work.GetRevision()
		if occasion == pluginpb.Occasion_OCCASION_BASELINE {
			// What is there before the change is what was applied last.
			revision = ""
		}
		began := time.Now()
		unit, err := s.unitOn(ctx, scope, path, revision, work.GetRemove())
		var readings []Reading
		if err == nil {
			readings, err = guard(s.Log, "check "+path, func() ([]Reading, error) {
				ctx, cancel := context.WithTimeout(ctx, checkingTime)
				defer cancel()
				return d.Check(ctx, unit)
			})
		} else if occasion == pluginpb.Occasion_OCCASION_BASELINE {
			// It is new here.
			err = nil
		}
		if s.ctx.Err() != nil {
			return
		}
		if err != nil {
			readings = append(readings, Reading{
				Check: "check", Unknown: true, Reason: inOneLine(err), Took: time.Since(began),
			})
		}
		for _, r := range readings {
			health.Readings = append(health.Readings, &pluginpb.Reading{
				Unit: path, Check: clean(r.Check), Kind: d.Name, Required: !r.Optional, Passed: r.Passed && !r.Unknown,
				Unknown: r.Unknown, Reason: clean(r.Reason), At: timestamppb.Now(),
				DurationMs: uint32(r.Took.Milliseconds()),
			})
		}
	}
	s.tellObserved(&pluginpb.Observed{
		Scope: &pluginpb.Scope{Driver: scope.Driver, Target: scope.Target, Units: []string{path}},
		At:    timestamppb.Now(), Revision: work.GetRevision(), Health: health,
	})
}

// watch is what a lease asks for, for as long as it lasts.
type watch struct {
	lease chan *pluginpb.Lease
	stop  context.CancelFunc
}

func (s *session) lease(m *pluginpb.Lease) {
	target := m.Scope.GetTarget()
	w := s.leases[target]
	if m.Ended {
		s.Log.Info("no longer serving", "target", target, "reason", m.Reason)
		if w != nil {
			w.stop()
			delete(s.leases, target)
		}
		return
	}
	if s.drivers[m.Scope.GetDriver()] == nil {
		return
	}
	s.lane(target).saw(m.Work)
	if w == nil {
		s.Log.Info("serving", "target", target, "units", len(m.Units))
		ctx, stop := context.WithCancel(s.ctx)
		w = &watch{make(chan *pluginpb.Lease), stop}
		s.leases[target] = w
		go s.watch(ctx, m, w.lease)
		return
	}
	select {
	case w.lease <- m:
	case <-s.ctx.Done():
	}
}

// Where the lease does not say how often.
const (
	healthEvery = time.Minute
	driftEvery  = 10 * time.Minute
)

func every(d *durationpb.Duration, otherwise time.Duration) <-chan time.Time {
	if d.AsDuration() <= 0 {
		return time.After(otherwise)
	}
	return time.After(d.AsDuration())
}

// done is a look at all units that is over: at their health, or for drift.
type done struct{ health bool }

func (s *session) watch(ctx context.Context, lease *pluginpb.Lease, news <-chan *pluginpb.Lease) {
	ready := time.After(0)
	health := every(lease.HealthEvery, healthEvery)
	firstDrift := func() <-chan time.Time {
		if lease.DriftIn != nil {
			return every(lease.DriftIn, time.Millisecond)
		}
		return every(lease.DriftEvery, driftEvery)
	}
	drift := firstDrift()
	looking := map[done]bool{}
	said := ""
	// Each look runs by itself, so that a slow system does not keep the next lease
	// waiting, and none begins before the last one of its kind is done.
	over := make(chan done, 2)
	type standing struct {
		state   pluginpb.State
		message string
	}
	stands := make(chan standing, 1)
	units := func(look func(context.Context, *pluginpb.Lease, string), of done) {
		lease := lease
		paused := map[string]bool{}
		for _, unit := range lease.Work.GetTarget().GetPaused() {
			paused[unit] = true
		}
		looking[of] = true
		go func() {
			for _, unit := range lease.Units {
				if !paused[unit] {
					s.lane(lease.Scope.Target).look(ctx, func(ctx context.Context) { look(ctx, lease, unit) })
				}
			}
			over <- of
		}()
	}
	for {
		select {
		case <-ctx.Done():
			return
		case next := <-news:
			before := lease
			lease, said = next, ""
			if ready != nil {
				ready = time.After(0)
			}
			// It comes again when units change, which is no reason to begin anew. A
			// look that is not over begins the next wait itself.
			if !proto.Equal(before.HealthEvery, next.HealthEvery) && !looking[done{health: true}] {
				health = every(next.HealthEvery, healthEvery)
			}
			sooner := next.DriftIn != nil || !proto.Equal(before.DriftEvery, next.DriftEvery)
			if sooner && !looking[done{}] {
				drift = firstDrift()
			}
		case <-ready:
			ready = nil
			go func() {
				state, message := s.ready(ctx, lease)
				if ctx.Err() != nil {
					return
				}
				stands <- standing{state, message}
			}()
		case now := <-stands:
			state, message := now.state, now.message
			if now := state.String() + message; now != said {
				s.tellStatus(&pluginpb.Status{
					Scope: &pluginpb.Scope{Driver: lease.Scope.Driver, Target: lease.Scope.Target},
					At:    timestamppb.Now(), State: state, Message: message,
				})
				said = now
			}
			wait := time.Minute
			if state != pluginpb.State_STATE_OK {
				wait = 15 * time.Second
			}
			ready = time.After(wait)
		case <-health:
			health = nil
			units(func(ctx context.Context, lease *pluginpb.Lease, unit string) {
				s.health(ctx, lease.Scope, unit, nil, pluginpb.Occasion_OCCASION_WATCH, "")
			}, done{health: true})
		case <-drift:
			drift = nil
			units(func(ctx context.Context, lease *pluginpb.Lease, unit string) {
				s.drift(ctx, &pluginpb.Scope{
					Driver: lease.Scope.Driver, Target: lease.Scope.Target, Units: []string{unit},
				})
			}, done{})
		case which := <-over:
			looking[which] = false
			if which.health {
				health = every(lease.HealthEvery, healthEvery)
			} else {
				drift = every(lease.DriftEvery, driftEvery)
			}
		}
	}
}

// ready is how the target of a lease is.
func (s *session) ready(ctx context.Context, lease *pluginpb.Lease) (pluginpb.State, string) {
	d := s.drivers[lease.Scope.GetDriver()]
	if d.Ready == nil {
		return pluginpb.State_STATE_OK, ""
	}
	name := lease.Scope.Target
	var err error
	s.lane(name).look(ctx, func(ctx context.Context) {
		ctx, cancel := context.WithTimeout(ctx, checkingTime)
		defer cancel()
		// As the newest commit in force has it, which the target may not be on.
		given, wrong := s.rendered(ctx, name, "", "")
		if err = wrong; err != nil {
			return
		}
		labels, _ := s.lane(name).last()
		target := &Target{Name: name, Labels: labels, Spec: []byte(given.Target)}
		_, err = guard(s.Log, "look at "+name, func() (struct{}, error) { return struct{}{}, d.Ready(ctx, target) })
	})
	var user *UserError
	switch {
	case err == nil:
		return pluginpb.State_STATE_OK, ""
	case errors.As(err, &user):
		return pluginpb.State_STATE_NEEDS_YOU, inOneLine(err)
	}
	return pluginpb.State_STATE_UNKNOWN, inOneLine(err)
}
