package buckle

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
)

// standIn is a server that hears all and decides nothing.
type standIn struct {
	pluginpb.UnimplementedPluginsServer
	address  string
	refuses  error
	sessions chan *peer
	kept     chan []byte
	// The spec of the unit by revision, where it matters.
	specs map[string]string
}

// peer is one session of the plugin, as the server sees it.
type peer struct {
	hello  *pluginpb.Register
	stream grpc.BidiStreamingServer[pluginpb.FromPlugin, pluginpb.ToPlugin]
	said   chan *pluginpb.FromPlugin
	end    chan error
}

func newServer(t *testing.T) *standIn {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	s := &standIn{
		address:  "http://" + listener.Addr().String(),
		sessions: make(chan *peer, 10),
		kept:     make(chan []byte, 10),
	}
	server := grpc.NewServer()
	pluginpb.RegisterPluginsServer(server, s)
	go func() { _ = server.Serve(listener) }()
	t.Cleanup(server.Stop)
	return s
}

func (s *standIn) Connect(stream grpc.BidiStreamingServer[pluginpb.FromPlugin, pluginpb.ToPlugin]) error {
	first, err := stream.Recv()
	if err != nil || s.refuses != nil {
		return errors.Join(err, s.refuses)
	}
	welcome := &pluginpb.Welcome{Session: "s", Token: "issued"}
	if err := stream.Send(&pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Welcome{Welcome: welcome}}); err != nil {
		return err
	}
	on := &peer{
		hello: first.GetRegister(), stream: stream,
		said: make(chan *pluginpb.FromPlugin, 100), end: make(chan error, 2),
	}
	s.sessions <- on
	go func() {
		for {
			m, err := stream.Recv()
			if err != nil {
				on.end <- err
				return
			}
			on.said <- m
		}
	}()
	return <-on.end
}

func (s *standIn) Read(ref *pluginpb.Ref, stream grpc.ServerStreamingServer[pluginpb.Chunk]) error {
	spec := "{}"
	if s.specs != nil {
		var known bool
		if spec, known = s.specs[ref.Revision]; !known {
			return status.Error(codes.NotFound, "it has not been applied yet")
		}
	}
	data, err := proto.Marshal(&pluginpb.RenderedUnit{Target: "{}", Spec: spec})
	if err != nil {
		return err
	}
	return stream.Send(&pluginpb.Chunk{Data: data})
}

func (s *standIn) Write(stream grpc.ClientStreamingServer[pluginpb.Part, pluginpb.Kept]) error {
	part, err := stream.Recv()
	if err != nil {
		return err
	}
	s.kept <- part.GetState().GetData()
	return stream.SendAndClose(&pluginpb.Kept{Version: 1})
}

// serve runs a plugin with one driver until the test ends. What Serve returns is
// in the channel.
func serve(t *testing.T, s *standIn, d Driver, c Config) <-chan error {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	d.Name, c.Server, c.Grace = "net", s.address, time.Second
	c.Log = slog.New(slog.NewTextHandler(t.Output(), nil))
	ended := make(chan error, 1)
	over := make(chan struct{})
	go func() {
		defer close(over)
		ended <- Serve(ctx, Plugin{Name: "p", Version: "1", Drivers: []Driver{d}}, c)
	}()
	t.Cleanup(func() {
		cancel()
		<-over
	})
	return ended
}

func (s *standIn) session(t *testing.T) *peer {
	t.Helper()
	return within(t, s.sessions, "a session")
}

func within[T any](t *testing.T, from <-chan T, what string) T {
	t.Helper()
	select {
	case got := <-from:
		return got
	case <-time.After(20 * time.Second):
		t.Fatalf("there was not %s in time", what)
		panic("unreachable")
	}
}

func (s *peer) tell(t *testing.T, m *pluginpb.ToPlugin) {
	t.Helper()
	if err := s.stream.Send(m); err != nil {
		t.Fatal(err)
	}
}

func scope() *pluginpb.Scope {
	return &pluginpb.Scope{Driver: "net", Target: "home", Units: []string{"net/lan"}}
}

func (s *peer) plan(t *testing.T) *pluginpb.Planned {
	t.Helper()
	plan := &pluginpb.Plan{Scope: scope(), Work: &pluginpb.Work{Revision: "r"}}
	s.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Plan{Plan: plan}})
	return s.answer(t).GetPlanned()
}

func (s *peer) apply(t *testing.T, run, digest string) {
	t.Helper()
	s.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Apply{Apply: &pluginpb.Apply{
		Scope: scope(), Work: &pluginpb.Work{Revision: "r"}, Run: run, Digest: digest,
	}}})
}

// answer is the next Planned or Finished.
func (s *peer) answer(t *testing.T) *pluginpb.FromPlugin {
	t.Helper()
	for {
		m := within(t, s.said, "an answer")
		if m.GetPlanned() != nil || m.GetFinished() != nil {
			return m
		}
	}
}

func steps(do ...func(context.Context) error) func(context.Context, *Unit) ([]Step, error) {
	return func(context.Context, *Unit) ([]Step, error) {
		var all []Step
		for i, do := range do {
			all = append(all, Step{ID: string(rune('a' + i)), Kind: Create, Summary: "Make it", Do: do})
		}
		return all, nil
	}
}

func nothing(context.Context) error { return nil }

// What a driver does wrong is an answer that says so, and ends no session.
func TestFaultsOfADriverAreAnswers(t *testing.T) {
	plan := func(steps []Step, err error) func() ([]Step, error) {
		return func() ([]Step, error) { return steps, err }
	}
	for name, c := range map[string]struct {
		plan func() ([]Step, error)
		want string
	}{
		"an error":          {plan(nil, errors.New("HTTP 500: \xe2\x82")), "HTTP 500"},
		"a panic":           {func() ([]Step, error) { panic("oh\nno") }, "oh"},
		"no ID":             {plan([]Step{{Kind: Create, Do: nothing}}, nil), "ID"},
		"a diff of a run":   {plan([]Step{{ID: "a", Kind: Run, Diff: "+a", Do: nothing}}, nil), "Diff"},
		"nothing to do it":  {plan([]Step{{ID: "a", Kind: Create}}, nil), "Do"},
		"too much to read ": {plan([]Step{{ID: "a", Kind: Create, Do: nothing, Diff: strings.Repeat("+a\n", 2<<20)}}, nil), "MB"},
	} {
		t.Run(name, func(t *testing.T) {
			server := newServer(t)
			serve(t, server, Driver{Plan: func(context.Context, *Unit) ([]Step, error) { return c.plan() }}, Config{})
			planned := server.session(t).plan(t)
			if !strings.Contains(planned.GetError(), c.want) {
				t.Errorf("got %q", planned.GetError())
			}
		})
	}
}

func TestBytesThatAreNoTextArrive(t *testing.T) {
	server := newServer(t)
	serve(t, server, Driver{Plan: func(context.Context, *Unit) ([]Step, error) {
		return []Step{{ID: "a", Kind: Create, Summary: "Make it", Diff: Diff("", "\xff"), Do: nothing}}, nil
	}}, Config{})
	if planned := server.session(t).plan(t); len(planned.GetSteps()) != 1 {
		t.Errorf("got %v", planned)
	}
}

func TestAStoppedRunBeginsNoOtherStep(t *testing.T) {
	server := newServer(t)
	began, stopped := make(chan struct{}), make(chan struct{})
	var second bool
	serve(t, server, Driver{KeepsState: true, Plan: func(_ context.Context, u *Unit) ([]Step, error) {
		return steps(func(ctx context.Context) error {
			close(began)
			<-ctx.Done()
			close(stopped)
			// It was made all the same, and has to be known of.
			return u.SaveState(ctx, []byte("id-42"))
		}, func(context.Context) error {
			second = true
			return nil
		})(nil, nil)
	}}, Config{})
	on := server.session(t)
	on.apply(t, "run", on.plan(t).GetDigest())
	within(t, began, "a step")
	cancel := &pluginpb.Cancel{Scope: scope(), Reason: "Somebody stopped it."}
	on.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Cancel{Cancel: cancel}})
	within(t, stopped, "an end of the context")
	done := on.answer(t).GetFinished()
	if done == nil || done.Succeeded || !strings.Contains(done.Error, "Somebody stopped it") || second {
		t.Errorf("got %v; the second step ran: %v", done, second)
	}
	if kept := within(t, server.kept, "a state"); string(kept) != "id-42" {
		t.Errorf("kept %q", kept)
	}
}

// Whatever came of an Apply, the server hears it, also where the session that it
// came in is gone by then.
func TestAnAnswerOutlivesItsSession(t *testing.T) {
	for name, approved := range map[string]bool{"a refusal": false, "a result": true} {
		t.Run(name, func(t *testing.T) {
			server := newServer(t)
			gate := make(chan struct{}, 2)
			gate <- struct{}{}
			serve(t, server, Driver{Plan: func(context.Context, *Unit) ([]Step, error) {
				<-gate
				return steps(nothing)(nil, nil)
			}}, Config{StateDir: t.TempDir()})
			on := server.session(t)
			digest := on.plan(t).GetDigest()
			if !approved {
				digest = "of another plan"
			}
			on.apply(t, "run", digest)
			time.Sleep(100 * time.Millisecond)
			on.end <- status.Error(codes.Unavailable, "it restarts")
			gate <- struct{}{}
			answer := server.session(t).answer(t)
			if answer.GetFinished().GetSucceeded() != approved || (answer.GetPlanned().GetRun() == "run") == approved {
				t.Errorf("got %v", answer)
			}
		})
	}
}

// A plan is of no use to the next session, which asks for one itself.
func TestAPlanEndsWithItsSession(t *testing.T) {
	server := newServer(t)
	began, first := make(chan struct{}), true
	serve(t, server, Driver{Plan: func(ctx context.Context, _ *Unit) ([]Step, error) {
		if first {
			first = false
			close(began)
			<-ctx.Done()
			time.Sleep(3 * time.Second) // until the next session is there
			return nil, ctx.Err()
		}
		return steps(nothing)(nil, nil)
	}}, Config{})
	on := server.session(t)
	plan := &pluginpb.Plan{Scope: scope(), Work: &pluginpb.Work{Revision: "r"}}
	on.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Plan{Plan: plan}})
	within(t, began, "a plan")
	on.end <- status.Error(codes.Unavailable, "it restarts")
	on = server.session(t)
	time.Sleep(3 * time.Second)
	if planned := on.plan(t); planned.GetError() != "" || len(planned.GetSteps()) != 1 {
		t.Errorf("got %v", planned)
	}
}

func TestApprovals(t *testing.T) {
	for name, c := range map[string]struct{ loose, applied bool }{
		"of the very plan":  {false, false},
		"of the same steps": {true, true},
	} {
		t.Run(name, func(t *testing.T) {
			server := newServer(t)
			looks := 0
			serve(t, server, Driver{LooseApproval: c.loose, Plan: func(context.Context, *Unit) ([]Step, error) {
				looks++
				return []Step{{ID: "a", Kind: Update, Summary: fmt.Sprintf("Look %d", looks), Do: nothing}}, nil
			}}, Config{})
			on := server.session(t)
			plan := on.plan(t)
			approval := plan.GetApprovalDigest()
			if approval == "" {
				approval = plan.GetDigest() // as the server does
			}
			on.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Apply{Apply: &pluginpb.Apply{
				Scope: scope(), Work: &pluginpb.Work{Revision: "r"}, Run: "run", Digest: plan.Digest, ApprovalDigest: approval,
			}}})
			if answer := on.answer(t); answer.GetFinished().GetSucceeded() != c.applied {
				t.Errorf("got %v", answer)
			}
		})
	}
}

func TestARefusedTokenEndsIt(t *testing.T) {
	server := newServer(t)
	server.refuses = status.Error(codes.PermissionDenied, "This token was used.")
	ended := serve(t, server, Driver{Plan: steps()}, Config{Token: "used", StateDir: t.TempDir()})
	if err := within(t, ended, "an end"); err == nil || !strings.Contains(err.Error(), "This token was used.") {
		t.Errorf("got %v", err)
	}
}

// The token that the server issued is used from then on, until somebody gives
// another to enrol with.
func TestTokens(t *testing.T) {
	dir := t.TempDir()
	for _, c := range []struct{ name, given, want string }{
		{"at first", "first", "first"},
		{"again", "first", "issued"},
		{"after a new one", "second", "second"},
	} {
		// Each ends before the next one takes its directory.
		t.Run(c.name, func(t *testing.T) {
			server := newServer(t)
			serve(t, server, Driver{Plan: steps(nothing)}, Config{Token: c.given, StateDir: dir})
			on := server.session(t)
			if on.hello.Token != c.want {
				t.Errorf("it registers with %s, and not with %s", on.hello.Token, c.want)
			}
			// It has read Welcome once it answers.
			on.plan(t)
		})
	}
}

func TestAReportThatCannotBeReadIsSetAside(t *testing.T) {
	dir := t.TempDir()
	if err := os.MkdirAll(filepath.Join(dir, "reports"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "reports", "x.pb"), []byte{0xff, 1}, 0o600); err != nil {
		t.Fatal(err)
	}
	server := newServer(t)
	serve(t, server, Driver{Plan: steps(nothing)}, Config{StateDir: dir})
	if on := server.session(t); len(on.hello.UnreportedRuns) != 0 || len(on.plan(t).GetSteps()) != 1 {
		t.Errorf("it registered with %v", on.hello.UnreportedRuns)
	}
}

func TestWhatAUnitHasNoMoreCanBeTold(t *testing.T) {
	tests := map[string]struct {
		revision string
		removed  bool
		applied  map[string]string
		want     string
	}{
		"changed":     {revision: "r2", applied: map[string]string{"r2": "new", "": "old"}, want: "old"},
		"never there": {revision: "r2", applied: map[string]string{"r2": "new"}, want: "nothing"},
		"drift":       {applied: map[string]string{"": "old"}, want: "old"},
		"removed":     {revision: "r2", removed: true, applied: map[string]string{"r2": "old"}, want: "old"},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			s := newServer(t)
			s.specs = test.applied
			serve(t, s, Driver{Plan: func(ctx context.Context, u *Unit) ([]Step, error) {
				before, err := u.Applied(ctx)
				if err != nil {
					return nil, err
				}
				had := "nothing"
				if before != nil {
					had = string(before.Spec)
				}
				return []Step{{ID: "it", Kind: Run, Summary: had, Do: nothing}}, nil
			}}, Config{Token: "t"})
			on := s.session(t)
			m := &pluginpb.Plan{Scope: scope()}
			if test.revision != "" {
				m.Work = &pluginpb.Work{Revision: test.revision, Remove: test.removed}
			}
			on.tell(t, &pluginpb.ToPlugin{Message: &pluginpb.ToPlugin_Plan{Plan: m}})
			planned := on.answer(t).GetPlanned()
			if len(planned.GetSteps()) != 1 || planned.Steps[0].Summary != test.want {
				t.Fatalf("it had %q, and the plan is %v", test.want, planned)
			}
		})
	}
}
