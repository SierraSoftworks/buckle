// Command stateful is a plugin for the tests of this SDK: a driver whose units
// are files, and which keeps with the server where it put each.
package main

import (
	"context"
	"os"
	"path/filepath"

	buckle "github.com/SierraSoftworks/buckle/sdk/go"
)

func main() {
	buckle.Main(buckle.Plugin{
		Name: "stateful", Version: "1.0.0",
		Drivers: []buckle.Driver{{Name: "stateful", Plan: plan, KeepsState: true}},
	})
}

func plan(ctx context.Context, u *buckle.Unit) ([]buckle.Step, error) {
	var spec struct {
		Text string `json:"text"`
	}
	if err := u.Decode(&spec); err != nil {
		return nil, err
	}
	kept, err := u.State(ctx)
	if err != nil {
		return nil, err
	}
	// Only the state says where the file is.
	path := string(kept)
	there, err := os.ReadFile(path)
	if u.Removed {
		if err != nil {
			return nil, nil
		}
		return []buckle.Step{{
			ID: "file", Kind: buckle.Delete, Summary: "Delete the file",
			Do: func(ctx context.Context) error {
				if err := os.Remove(path); err != nil {
					return err
				}
				return u.SaveState(ctx, nil)
			},
		}}, nil
	}
	if err == nil && string(there) == spec.Text {
		return nil, nil
	}
	return []buckle.Step{{
		ID: "file", Kind: buckle.Create, Summary: "Write the file",
		Diff: buckle.Diff(string(there), spec.Text),
		Do: func(ctx context.Context) error {
			if path == "" {
				path = filepath.Join(os.Getenv("FOLDER_PATH"), u.Name)
			}
			if err := u.SaveState(ctx, []byte(path)); err != nil {
				return err
			}
			return os.WriteFile(path, []byte(spec.Text), 0o600)
		},
	}}, nil
}
