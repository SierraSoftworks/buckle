package buckle

import (
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"google.golang.org/protobuf/proto"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

// reports are the runs that the server has not acknowledged, by id: nil while
// one is in progress.
type reports struct {
	dir   string
	mu    sync.Mutex
	runs  map[string]*pluginpb.Finished
	last  uint64
	empty chan struct{}
}

func openReports(stateDir string, log *slog.Logger) (*reports, error) {
	// Numbers go on from those of an earlier start.
	r := &reports{runs: map[string]*pluginpb.Finished{}, last: uint64(time.Now().UnixMicro())}
	if stateDir == "" {
		return r, nil
	}
	r.dir = filepath.Join(stateDir, "reports")
	if err := os.MkdirAll(r.dir, 0o700); err != nil {
		return nil, err
	}
	files, err := filepath.Glob(filepath.Join(r.dir, "*.pb"))
	if err != nil {
		return nil, err
	}
	for _, file := range files {
		data, err := os.ReadFile(file)
		if err != nil {
			return nil, err
		}
		done := &pluginpb.Finished{}
		if err := proto.Unmarshal(data, done); err != nil || done.Run == "" {
			// The server takes the run for lost. The rest is good.
			log.Error("the report of a run can't be read, and is set aside", "file", file+".unreadable", "error", err)
			if err := os.Rename(file, file+".unreadable"); err != nil {
				return nil, err
			}
			continue
		}
		r.runs[done.Run] = done
	}
	return r, nil
}

func (r *reports) file(run string) string {
	return filepath.Join(r.dir, sha([]byte(run))+".pb")
}

// begin is false for a run that is known already, and then has its report if it
// is over.
func (r *reports) begin(run string) (done *pluginpb.Finished, begun bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	done, known := r.runs[run]
	if !known {
		r.runs[run] = nil
	}
	return done, !known
}

// drop forgets a run that was refused.
func (r *reports) drop(run string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.remove(run)
}

func (r *reports) remove(run string) {
	delete(r.runs, run)
	if len(r.runs) == 0 && r.empty != nil {
		close(r.empty)
		r.empty = nil
	}
}

// finish keeps done until it is acknowledged, and numbers it.
func (r *reports) finish(done *pluginpb.Finished) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.last++
	done.Report = r.last
	r.runs[done.Run] = done
	if r.dir == "" {
		return nil
	}
	data, err := proto.Marshal(done)
	if err != nil {
		return err
	}
	return replaceFile(r.file(done.Run), data)
}

// replaceFile writes all of a file or nothing, also if the power fails.
func replaceFile(path string, data []byte) error {
	file, err := os.OpenFile(path+".new", os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	_, err = file.Write(data)
	if err == nil {
		err = file.Sync()
	}
	if err := errors.Join(err, file.Close()); err != nil {
		return err
	}
	if err := os.Rename(path+".new", path); err != nil {
		return err
	}
	// Not every system can do this to a folder.
	if dir, err := os.Open(filepath.Dir(path)); err == nil {
		_ = dir.Sync()
		_ = dir.Close()
	}
	return nil
}

func (r *reports) acknowledge(numbers []uint64) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for _, number := range numbers {
		for run, done := range r.runs {
			if done != nil && done.Report == number {
				if r.dir != "" {
					_ = os.Remove(r.file(run))
				}
				r.remove(run)
			}
		}
	}
}

// pending are the ids of all runs, and the reports of those that are over.
func (r *reports) pending() (ids []string, done []*pluginpb.Finished) {
	r.mu.Lock()
	defer r.mu.Unlock()
	for id, report := range r.runs {
		ids = append(ids, id)
		if report != nil {
			done = append(done, report)
		}
	}
	return ids, done
}

// settled is closed once no run is left.
func (r *reports) settled() <-chan struct{} {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.empty == nil {
		r.empty = make(chan struct{})
	}
	settled := r.empty
	if len(r.runs) == 0 {
		close(r.empty)
		r.empty = nil
	}
	return settled
}

// saveToken keeps the token that the server gave out for the one that the plugin
// enrolled with.
func saveToken(stateDir, enrolment, token string) error {
	return replaceFile(filepath.Join(stateDir, "token"), []byte(token+"\n"+sha([]byte(enrolment))+"\n"))
}

// savedToken is the one that the server gave out in an earlier session, unless
// the plugin has been given another to enrol with since.
func savedToken(stateDir, enrolment string) string {
	if stateDir == "" {
		return ""
	}
	data, _ := os.ReadFile(filepath.Join(stateDir, "token"))
	token, of, _ := strings.Cut(strings.TrimSpace(string(data)), "\n")
	if enrolment != "" && of != sha([]byte(enrolment)) {
		return ""
	}
	return token
}
