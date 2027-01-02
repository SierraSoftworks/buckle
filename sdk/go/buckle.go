// Package buckle makes a program a Buckle plugin: it offers drivers, each the
// code that knows one kind of system, to a Buckle server.
//
// A driver says what it would do to a unit as a list of steps, and each step
// knows how to do itself:
//
//	func main() {
//		buckle.Main(buckle.Plugin{
//			Name: "unifi", Version: "1.0.0",
//			Drivers: []buckle.Driver{{Name: "unifi", Plan: plan}},
//		})
//	}
//
// The rest of the protocol is this package's: it connects and identifies
// itself, plans again before it applies and refuses a plan that nobody
// approved, looks for drift, and repeats the outcome of a run until the server
// has it.
package buckle

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"time"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

// Plugin is what a program offers the server.
type Plugin struct {
	// Name tells this plugin from every other. Config.Name overrides it.
	Name    string
	Version string
	Drivers []Driver
}

// Driver knows one kind of system. Only Name and Plan are needed.
//
// Its functions may be called at the same time, but never while a step is being
// done on the same target. The context of Plan ends after five minutes, and that
// of Check and Ready after one. A step has as long as it takes.
type Driver struct {
	// Name is the folder of its units in the repository, and what a target names
	// as its `driver`.
	Name string

	// UnitSchema and TargetSchema are JSON Schemas of the `spec` of its units and
	// of its targets. The server checks every commit with them.
	UnitSchema, TargetSchema string

	// Plan says what has to be done for the system to be as the unit has it, in
	// order. It changes nothing. No steps mean that all is as it should be.
	//
	// Of a unit that is Removed, they take away what the unit made.
	Plan func(context.Context, *Unit) ([]Step, error)

	// Check says whether the unit works. It is called before and after a
	// change, and from time to time in between.
	Check func(context.Context, *Unit) ([]Reading, error)

	// Ready says whether the target can take work. Without it, every target is.
	Ready func(context.Context, *Target) error

	// KeepsState is set when steps call Unit.SaveState.
	KeepsState bool

	// NotTwice is set when a run that was cut short must not be started again
	// before somebody has looked at what it did. It always holds for a driver
	// that KeepsState.
	NotTwice bool

	// LooseApproval lets an approval also hold for a later plan that has the same
	// steps, whatever their summaries and diffs say then. Without it, an approval
	// is for the very plan that was shown.
	LooseApproval bool
}

// Target is one system that a driver reaches: an entry of `fleet.targets`.
type Target struct {
	Name   string
	Labels map[string]string
	// Spec is its `spec` as JSON, with secrets filled in.
	Spec json.RawMessage
}

// Decode reads the target's spec into v, and refuses keys that v lacks.
func (t *Target) Decode(v any) error {
	return decode(t.Spec, v, "the target "+t.Name)
}

// Unit is one of the driver's units on one target.
type Unit struct {
	Target *Target
	// Name is that of its folder. Path has the driver before it: `unifi/home`.
	Name, Path string
	// Spec is its `spec` as JSON, with templates and secrets filled in.
	Spec json.RawMessage
	// Files are those beside its unit.yaml, by path. What was a template has lost
	// its `.j2`.
	Files map[string][]byte
	// Revision is the commit it is from. Empty: as it was applied last.
	// It can change while all else stays as it is.
	Revision string
	// Removed units go away. They are as they were applied last.
	Removed bool

	driver string
	keeps  bool
	// The run that is applying it, once its steps are being done.
	run    string
	states states
	before func(context.Context) (*Unit, error)
}

// Applied is the unit as it was applied last, or nil where it never was. Until an
// apply of it succeeds, it is as the first one had it.
//
// A Plan needs it where a unit makes several things: what the unit had then and
// has no more is to be deleted, and the system can't tell that the unit made it.
// What only a later run that failed had is not in it: a driver that is not to lose
// sight of that keeps a state, and saves it as it makes each thing.
func (u *Unit) Applied(ctx context.Context) (*Unit, error) {
	if u.before == nil {
		return nil, nil
	}
	return u.before(ctx)
}

// SetApplied makes before what Applied says, for the tests of a driver.
func (u *Unit) SetApplied(before *Unit) {
	u.before = func(context.Context) (*Unit, error) { return before, nil }
}

// states is where the state of a unit is kept.
type states interface {
	state(context.Context, *Unit) ([]byte, uint64, error)
	saveState(context.Context, *Unit, []byte) error
}

// KeepInMemory gives the unit a state of its own, which begins as data, for the
// tests of a driver: they can make a Unit, call Plan, and do its steps.
func (u *Unit) KeepInMemory(data []byte) {
	u.states, u.run, u.keeps = &inMemory{data: data}, "test", true
}

type inMemory struct {
	mu   sync.Mutex
	data []byte
}

func (m *inMemory) state(context.Context, *Unit) ([]byte, uint64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.data, 1, nil
}

func (m *inMemory) saveState(_ context.Context, _ *Unit, data []byte) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.data = data
	return nil
}

// Decode reads the unit's spec into v, and refuses keys that v lacks.
func (u *Unit) Decode(v any) error {
	return decode(u.Spec, v, u.Path)
}

func decode(spec json.RawMessage, v any, of string) error {
	if len(bytes.TrimSpace(spec)) == 0 {
		return nil
	}
	d := json.NewDecoder(bytes.NewReader(spec))
	d.DisallowUnknownFields()
	if err := d.Decode(v); err != nil {
		return NeedsUser(fmt.Sprintf("The spec of %s can't be read: %v", of, err))
	}
	return nil
}

// State is what SaveState kept last for the unit on this target, or nil.
func (u *Unit) State(ctx context.Context) ([]byte, error) {
	if u.states == nil {
		return nil, nil
	}
	data, _, err := u.states.state(ctx, u)
	return data, err
}

// SaveState keeps what the driver has to know of the unit and the system can't
// tell, encrypted, on the server. Only a step may call it, in a driver that
// KeepsState. Save what was made as soon as it was: a step that comes later may
// fail.
func (u *Unit) SaveState(ctx context.Context, data []byte) error {
	if u.run == "" {
		return errors.New("only a step that is being done can save state")
	}
	if !u.keeps {
		return errors.New("the driver " + u.driver + " saves a state, and does not set KeepsState")
	}
	// What was made has to be known of, also where the run is stopped now.
	return u.states.saveState(context.WithoutCancel(ctx), u, data)
}

// Kind is what a Step does.
type Kind int32

const (
	Create = Kind(pluginpb.Change_KIND_CREATE)
	Update = Kind(pluginpb.Change_KIND_UPDATE)
	// Replace deletes and makes anew.
	Replace = Kind(pluginpb.Change_KIND_REPLACE)
	Delete  = Kind(pluginpb.Change_KIND_DELETE)
	// Run is anything else, such as a restart.
	Run = Kind(pluginpb.Change_KIND_RUN)
)

// Step is one thing that a plan would do.
type Step struct {
	// ID is what it is done to, by kind and name: `network[iot]`. It is the same
	// in the next plan, and no other step of this one has it.
	ID   string
	Kind Kind
	// Summary is one line.
	Summary string
	// Diff is what would be different. See Diff. People approve what they read
	// here and in Summary, so all that Do changes has to be in one of them. Secret
	// values may be: the server takes them out before anybody sees them. What a
	// Run or a Delete does has to be in Summary: nobody is shown its diff. What is known only
	// once an earlier step is done, such as an id, is best said in words.
	Diff string
	// Do does it. An error stops the run. No step begins once ctx has ended.
	Do func(context.Context) error
}

// Reading is the result of one check.
type Reading struct {
	// Check names it, the same each time.
	Check  string
	Passed bool
	// Unknown is set when it could not be told.
	Unknown bool
	// Optional checks are shown, and hold nothing up.
	Optional bool
	// Reason is one sentence on what was seen.
	Reason string
	Took   time.Duration
}

// UserError is one that somebody has to do something about, and not a fault of
// the system or of the plugin.
type UserError struct {
	Message string
	Advice  []string
}

func (e *UserError) Error() string { return e.Message }

// NeedsUser is an error for the person who runs the system, with what they can
// do about it.
func NeedsUser(message string, advice ...string) error {
	return &UserError{message, advice}
}
