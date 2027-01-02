package buckle

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"sync"
	"time"

	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"

	"github.com/SierraSoftworks/buckle/sdk/go/pluginpb"
)

// conn is what the plugin may ask the server beside its session.
type conn struct {
	client pluginpb.PluginsClient
	mu     sync.Mutex
	token  string
}

func (c *conn) as(ctx context.Context) context.Context {
	c.mu.Lock()
	defer c.mu.Unlock()
	return metadata.AppendToOutgoingContext(ctx, "x-buckle-token", c.token)
}

func (c *conn) use(token string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.token = token
}

// again repeats what the server was not there to answer, for two minutes.
func again(ctx context.Context, do func() error) error {
	until := time.Now().Add(2 * time.Minute)
	for wait := 500 * time.Millisecond; ; wait = min(2*wait, 10*time.Second) {
		err := do()
		// A token is of a session: a new one brings another.
		code := status.Code(err)
		if code != codes.Unavailable && code != codes.Unauthenticated || time.Now().After(until) {
			return err
		}
		select {
		case <-ctx.Done():
			return err
		case <-time.After(wait):
		}
	}
}

// read is everything that the server says of ref, and the version of a state.
func (c *conn) read(ctx context.Context, ref *pluginpb.Ref) (data []byte, version uint64, err error) {
	err = again(ctx, func() error {
		ctx, cancel := context.WithCancel(ctx)
		defer cancel()
		data, version = nil, 0
		chunks, err := c.client.Read(c.as(ctx), ref)
		if err != nil {
			return err
		}
		digest := ""
		for {
			chunk, err := chunks.Recv()
			if errors.Is(err, io.EOF) {
				break
			}
			if err != nil {
				return err
			}
			data = append(data, chunk.Data...)
			digest = chunk.Digest
			version = max(version, chunk.Version)
		}
		if digest != "" && digest != sha(data) {
			return status.Error(codes.Unavailable, "what the server sent arrived damaged")
		}
		return nil
	})
	return data, version, err
}

func sha(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

// rendered is the target and, unless unit is empty, a unit on it. Without a
// revision, both are as they were applied last.
func (c *conn) rendered(ctx context.Context, target, unit, revision string) (*pluginpb.RenderedUnit, error) {
	data, _, err := c.read(ctx, &pluginpb.Ref{
		Revision: revision, Target: target, Unit: unit,
		What: &pluginpb.Ref_Rendered{Rendered: &pluginpb.Rendered{}},
	})
	if err != nil {
		return nil, err
	}
	given := &pluginpb.RenderedUnit{}
	return given, proto.Unmarshal(data, given)
}

func (c *conn) state(ctx context.Context, u *Unit) ([]byte, uint64, error) {
	return c.read(ctx, &pluginpb.Ref{
		Revision: u.Revision, Target: u.Target.Name, Unit: u.Path,
		What: &pluginpb.Ref_State{State: &pluginpb.Newest{}},
	})
}

// A message may hold 4 MB.
const partSize = 1 << 20

func (c *conn) saveState(ctx context.Context, u *Unit, data []byte) error {
	_, version, err := c.state(ctx, u)
	if err != nil {
		return fmt.Errorf("the newest state of %s can't be read, so nothing was saved: %w", u.Path, err)
	}
	// The server takes the same state twice, so this can be repeated.
	return again(ctx, func() error {
		ctx, cancel := context.WithCancel(ctx)
		defer cancel()
		parts, err := c.client.Write(c.as(ctx))
		if err != nil {
			return err
		}
		for at := 0; at == 0 || at < len(data); at += partSize {
			part := &pluginpb.Version{Data: data[at:min(at+partSize, len(data))]}
			if at == 0 {
				part.Replaces = version
			}
			if at+partSize >= len(data) {
				part.Digest = sha(data)
			}
			err := parts.Send(&pluginpb.Part{
				Run: u.run, Target: u.Target.Name, Unit: u.Path,
				What: &pluginpb.Part_State{State: part},
			})
			if err != nil {
				break // CloseAndRecv says why.
			}
		}
		_, err = parts.CloseAndRecv()
		return err
	})
}
