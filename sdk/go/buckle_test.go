package buckle

import (
	"encoding/base64"
	"fmt"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

func TestDiff(t *testing.T) {
	for name, c := range map[string]struct{ before, after, want string }{
		"the same":  {"a\nb\n", "a\nb\n", ""},
		"new":       {"", "a\nb", "+a\n+b\n"},
		"gone":      {"a", "", "-a\n"},
		"a line":    {"a\nb\nc", "a\nx\nc", " a\n-b\n+x\n c\n"},
		"two apart": {"a\nb\nc", "b\nc\nd", "-a\n b\n c\n+d\n"},
		"far apart": {
			"a\n1\n2\n3\n4\n5\n6\n7\nb", "x\n1\n2\n3\n4\n5\n6\n7\ny",
			"-a\n+x\n 1\n 2\n 3\n …\n 5\n 6\n 7\n-b\n+y\n",
		},
	} {
		t.Run(name, func(t *testing.T) {
			if got := Diff(c.before, c.after); got != c.want {
				t.Errorf("got:\n%swant:\n%s", got, c.want)
			}
		})
	}
	long := strings.Repeat("a\n", 5000)
	if got := Diff(long, long+"b"); strings.Count(got, "\n") < 5001 {
		t.Error("a long text lost some of its lines")
	}
}

// An approval is for one plan: whatever else it is about has another digest.
func TestDigest(t *testing.T) {
	unit := func(name string) *Unit {
		return &Unit{Path: "net/" + name, driver: "net", Target: &Target{Name: "home"}}
	}
	step := Step{ID: "lan", Kind: Update, Summary: "Change it", Diff: "-a\n+b\n"}
	first := digest(unit("a"), []Step{step}, []byte("key"))
	if first != digest(unit("a"), []Step{step}, []byte("key")) {
		t.Error("the same plan has two digests")
	}
	other := step
	other.Diff = "-a\n+c\n"
	away := unit("a")
	away.Removed = true
	for name, found := range map[string]string{
		"another unit":    digest(unit("b"), []Step{step}, []byte("key")),
		"another change":  digest(unit("a"), []Step{other}, []byte("key")),
		"one that goes":   digest(away, []Step{step}, []byte("key")),
		"another system":  digest(unit("a"), []Step{step}, []byte("other")),
		"one step more":   digest(unit("a"), []Step{step, other}, []byte("key")),
		"nothing at all ": digest(unit("a"), nil, []byte("key")),
	} {
		if found == first {
			t.Errorf("%s has the same digest", name)
		}
	}
}

func TestReportsLastUntilTheyAreAcknowledged(t *testing.T) {
	dir := t.TempDir()
	first, err := openReports(dir, slog.Default())
	if err != nil {
		t.Fatal(err)
	}
	for _, run := range []string{"a", "b"} {
		if _, begun := first.begin(run); !begun {
			t.Fatalf("%s was known", run)
		}
	}
	if _, begun := first.begin("a"); begun {
		t.Error("a run began twice")
	}
	if err := first.finish(&pluginpb.Finished{Run: "a", Succeeded: true}); err != nil {
		t.Fatal(err)
	}
	// Only what is over can be told of after a restart.
	second, err := openReports(dir, slog.Default())
	if err != nil {
		t.Fatal(err)
	}
	ids, done := second.pending()
	if len(ids) != 1 || len(done) != 1 || done[0].Run != "a" || !done[0].Succeeded {
		t.Fatalf("after a restart there is %v, %v", ids, done)
	}
	second.acknowledge([]uint64{done[0].Report})
	select {
	case <-second.settled():
	default:
		t.Error("it is not settled")
	}
	third, err := openReports(dir, slog.Default())
	if err != nil {
		t.Fatal(err)
	}
	if ids, _ := third.pending(); len(ids) != 0 {
		t.Errorf("%v came back", ids)
	}
}

func TestAddress(t *testing.T) {
	pin := "sha256:" + strings.Repeat("ab", 32)
	for name, c := range map[string]struct {
		config Config
		want   string
		wrong  string
	}{
		"none":                 {config: Config{}, wrong: "BUCKLE_SERVER"},
		"tls":                  {config: Config{Server: "https://buckle.example"}, want: "buckle.example:443"},
		"a pin":                {config: Config{Server: "https://b.example:7700", CAFingerprint: pin}, want: "b.example:7700"},
		"no pin":               {config: Config{Server: "https://b.example", CAFingerprint: "abc"}, wrong: "fingerprint"},
		"plaintext":            {config: Config{Server: "http://buckle.example:80"}, wrong: "plaintext"},
		"plaintext, on demand": {config: Config{Server: "http://b.example", InsecurePlaintext: true}, want: "b.example:80"},
		"this machine":         {config: Config{Server: "http://[::1]:7700"}, want: "[::1]:7700"},
		"another scheme":       {config: Config{Server: "ftp://b.example"}, wrong: "https://"},
	} {
		t.Run(name, func(t *testing.T) {
			got, _, err := c.config.address()
			if c.wrong == "" && (err != nil || got != c.want) {
				t.Errorf("got %q, %v", got, err)
			}
			if c.wrong != "" && (err == nil || !strings.Contains(err.Error(), c.wrong)) {
				t.Errorf("got %q, %v", got, err)
			}
		})
	}
}

func TestExpires(t *testing.T) {
	token := func(claims string) string {
		return "e30." + base64.RawURLEncoding.EncodeToString([]byte(claims)) + ".c2ln"
	}
	at := time.Unix(1_900_000_000, 0)
	if got, ok := expires(token(fmt.Sprintf(`{"exp": %d}`, at.Unix()))); !ok || !got.Equal(at) {
		t.Errorf("got %v, %v", got, ok)
	}
	for _, other := range []string{"", "opaque", token("{}"), "a.b.c"} {
		if _, ok := expires(other); ok {
			t.Errorf("%q is said to expire", other)
		}
	}
}
