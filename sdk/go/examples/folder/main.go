// Command folder is a Buckle plugin that keeps folders of text files on disk. It
// is a whole plugin in little: read it to see how one is written.
//
// Its target is a folder that holds the others:
//
//	targets:
//	  notes: { driver: folder, served_by: 'plugin.host == "folder"', spec: { path: /srv/notes } }
//
// Each of its units, `folder/NAME/unit.yaml`, is a folder in it, with the files
// that are in its `spec` or beside it:
//
//	spec: { files: { motd: "Hello, {{ target.id }}" } }
package main

import (
	"context"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"slices"

	buckle "github.com/SierraSoftworks/buckle/sdk/go"
)

func main() {
	buckle.Main(buckle.Plugin{
		Name:    "folder",
		Version: "1.0.0",
		Drivers: []buckle.Driver{{
			Name:         "folder",
			TargetSchema: `{"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"], "additionalProperties": false}`,
			UnitSchema:   `{"type": "object", "properties": {"files": {"type": "object", "additionalProperties": {"type": "string"}}}, "additionalProperties": false}`,
			Plan:         plan,
			Check:        check,
			Ready:        ready,
		}},
	})
}

type target struct {
	Path string `json:"path"`
}

type unit struct {
	Files map[string]string `json:"files"`
}

// ready says whether the target can take work.
func ready(_ context.Context, t *buckle.Target) error {
	var to target
	if err := t.Decode(&to); err != nil {
		return err
	}
	if info, err := os.Stat(to.Path); err != nil || !info.IsDir() {
		return buckle.NeedsUser(to.Path+" is not a folder.", "Make it, or set another `path`.")
	}
	return nil
}

// desired is where the unit's folder is, and what should be in it.
func desired(u *buckle.Unit) (string, map[string]string, error) {
	var to target
	if err := u.Target.Decode(&to); err != nil {
		return "", nil, err
	}
	var spec unit
	if err := u.Decode(&spec); err != nil {
		return "", nil, err
	}
	files := map[string]string{}
	for path, data := range u.Files {
		files[path] = string(data)
	}
	for path, text := range spec.Files {
		files[path] = text
	}
	for path := range files {
		if !filepath.IsLocal(path) {
			return "", nil, buckle.NeedsUser(path + " is outside of the unit's folder.")
		}
	}
	return filepath.Join(to.Path, u.Name), files, nil
}

// existing is what is in the folder now.
func existing(folder string) (map[string]string, error) {
	files := map[string]string{}
	err := filepath.WalkDir(folder, func(path string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() {
			return err
		}
		data, err := os.ReadFile(path)
		name, _ := filepath.Rel(folder, path)
		files[filepath.ToSlash(name)] = string(data)
		return err
	})
	if errors.Is(err, fs.ErrNotExist) {
		err = nil
	}
	return files, err
}

// plan says what has to be done. It changes nothing: each step does its part when
// it is asked to.
func plan(_ context.Context, u *buckle.Unit) ([]buckle.Step, error) {
	folder, want, err := desired(u)
	if err != nil {
		return nil, err
	}
	have, err := existing(folder)
	if err != nil {
		return nil, err
	}
	if u.Removed {
		if len(have) == 0 {
			return nil, nil
		}
		return []buckle.Step{{
			ID: "folder", Kind: buckle.Delete, Summary: "Delete " + folder,
			Do: func(context.Context) error { return os.RemoveAll(folder) },
		}}, nil
	}
	var steps []buckle.Step
	for _, name := range names(want, have) {
		path := filepath.Join(folder, name)
		text, wanted := want[name]
		before, there := have[name]
		step := buckle.Step{ID: "file[" + name + "]", Diff: buckle.Diff(before, text)}
		switch {
		case !wanted:
			step.Kind, step.Summary = buckle.Delete, "Delete "+path
			step.Do = func(context.Context) error { return os.Remove(path) }
		case there && before == text:
			continue
		default:
			step.Kind, step.Summary = buckle.Create, "Create "+path
			if there {
				step.Kind, step.Summary = buckle.Update, "Change "+path
			}
			step.Do = func(context.Context) error {
				if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
					return err
				}
				return os.WriteFile(path, []byte(text), 0o644)
			}
		}
		steps = append(steps, step)
	}
	return steps, nil
}

// names are those of both, in order, so that a plan always reads the same.
func names(maps ...map[string]string) []string {
	var all []string
	for _, files := range maps {
		for name := range files {
			all = append(all, name)
		}
	}
	slices.Sort(all)
	return slices.Compact(all)
}

// check says whether the unit works: here, whether its files can be read.
func check(_ context.Context, u *buckle.Unit) ([]buckle.Reading, error) {
	folder, want, err := desired(u)
	if err != nil {
		return nil, err
	}
	var readings []buckle.Reading
	for _, name := range names(want) {
		_, err := os.ReadFile(filepath.Join(folder, name))
		reading := buckle.Reading{Check: name, Passed: err == nil, Reason: "It can be read."}
		if err != nil {
			reading.Reason = err.Error()
		}
		readings = append(readings, reading)
	}
	return readings, nil
}
