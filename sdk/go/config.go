package buckle

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/credentials/insecure"
)

// Config says which server to serve, and who the plugin is to it.
type Config struct {
	// Server is its address, such as `https://buckle.example.net:7700`.
	Server string
	// Name overrides the Plugin's.
	Name string

	// IdentityFile holds the token that says who the plugin is: a Nomad workload
	// identity or a Kubernetes service account token. It is read again before the
	// one in use expires.
	IdentityFile string
	// IdentityKeysURL has the keys that the identity is signed with, for a server
	// that can't fetch them itself.
	IdentityKeysURL string
	// Token is what a plugin without an identity enrols with. The server then
	// gives it one of its own, which StateDir keeps.
	Token string

	// CAFingerprint is the one certificate to accept, `sha256:…`.
	CAFingerprint string
	// CAFile has the authorities to trust instead of the system's.
	CAFile string
	// InsecurePlaintext allows an http:// server that is not on this machine.
	InsecurePlaintext bool

	// StateDir keeps the outcome of a run that the server does not have yet
	// through a restart. Without one, a run that the plugin does not live to
	// report is started again, or if it was not safe to, waits for somebody to
	// look.
	StateDir string
	// Grace is how long a run in progress may take to finish once the plugin is
	// told to end. 30 seconds if zero.
	Grace time.Duration

	Log *slog.Logger
}

// FromEnv reads the configuration from BUCKLE_SERVER, BUCKLE_NAME,
// BUCKLE_IDENTITY_FILE, BUCKLE_IDENTITY_KEYS_URL, BUCKLE_TOKEN,
// BUCKLE_CA_FINGERPRINT, BUCKLE_CA_FILE, BUCKLE_INSECURE_PLAINTEXT (`true`) and
// BUCKLE_STATE_DIR.
func FromEnv() Config {
	return Config{
		Server:            os.Getenv("BUCKLE_SERVER"),
		Name:              os.Getenv("BUCKLE_NAME"),
		IdentityFile:      os.Getenv("BUCKLE_IDENTITY_FILE"),
		IdentityKeysURL:   os.Getenv("BUCKLE_IDENTITY_KEYS_URL"),
		Token:             os.Getenv("BUCKLE_TOKEN"),
		CAFingerprint:     os.Getenv("BUCKLE_CA_FINGERPRINT"),
		CAFile:            os.Getenv("BUCKLE_CA_FILE"),
		InsecurePlaintext: os.Getenv("BUCKLE_INSECURE_PLAINTEXT") == "true",
		StateDir:          os.Getenv("BUCKLE_STATE_DIR"),
	}
}

// Main runs the plugin as the environment configures it until the program is
// interrupted or terminated. A run that is in progress then may finish first.
func Main(p Plugin) {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := Serve(ctx, p, FromEnv()); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

// address is what to dial, and how.
func (c *Config) address() (string, credentials.TransportCredentials, error) {
	if c.Server == "" {
		return "", nil, errors.New("no server to connect to: set BUCKLE_SERVER, such as https://buckle.example.net:7700")
	}
	u, err := url.Parse(c.Server)
	if err != nil || u.Hostname() == "" {
		return "", nil, fmt.Errorf("the server %q is not an address such as https://buckle.example.net:7700", c.Server)
	}
	host := u.Host
	if u.Port() == "" {
		host = net.JoinHostPort(u.Hostname(), map[string]string{"http": "80"}[u.Scheme])
		if u.Scheme == "https" {
			host = net.JoinHostPort(u.Hostname(), "443")
		}
	}
	switch u.Scheme {
	case "http":
		ip := net.ParseIP(u.Hostname())
		here := u.Hostname() == "localhost" || ip != nil && ip.IsLoopback()
		if !here && !c.InsecurePlaintext {
			return "", nil, fmt.Errorf("%s is plaintext: use https://, or set BUCKLE_INSECURE_PLAINTEXT=true where the connection is protected another way", c.Server)
		}
		return host, insecure.NewCredentials(), nil
	case "https":
		conf, err := c.tls()
		return host, credentials.NewTLS(conf), err
	}
	return "", nil, fmt.Errorf("the server %q is neither https:// nor http://", c.Server)
}

func (c *Config) tls() (*tls.Config, error) {
	conf := &tls.Config{MinVersion: tls.VersionTLS12}
	if c.CAFile != "" {
		pem, err := os.ReadFile(c.CAFile)
		if err != nil {
			return nil, err
		}
		conf.RootCAs = x509.NewCertPool()
		if !conf.RootCAs.AppendCertsFromPEM(pem) {
			return nil, fmt.Errorf("%s holds no certificate", c.CAFile)
		}
	}
	if c.CAFingerprint != "" {
		text := strings.TrimPrefix(strings.ToLower(strings.TrimSpace(c.CAFingerprint)), "sha256:")
		pinned, err := hex.DecodeString(strings.ReplaceAll(text, ":", ""))
		if err != nil || len(pinned) != sha256.Size {
			return nil, fmt.Errorf("the certificate fingerprint %q is not sha256: and 64 hex characters", c.CAFingerprint)
		}
		// The very certificate is known, so its names and issuer don't matter. The
		// handshake still proves that the server has its key.
		conf.InsecureSkipVerify = true
		conf.VerifyConnection = func(s tls.ConnectionState) error {
			if got := sha256.Sum256(s.PeerCertificates[0].Raw); string(got[:]) != string(pinned) {
				return fmt.Errorf("the server's certificate is sha256:%x, which is not the one to accept", got)
			}
			return nil
		}
	}
	return conf, nil
}

// identity is the plugin's token and the keys to check it with.
func (c *Config) identity(ctx context.Context) (token, keys string, err error) {
	if c.IdentityFile == "" {
		return "", "", nil
	}
	data, err := os.ReadFile(c.IdentityFile)
	if err != nil {
		return "", "", fmt.Errorf("the plugin's identity can't be read: %w", err)
	}
	if c.IdentityKeysURL != "" {
		// The server may have them already, and says so if it does not.
		if keys, err = fetch(ctx, c.IdentityKeysURL); err != nil {
			c.Log.Warn("the keys of the plugin's identity can't be fetched", "error", err)
		}
	}
	return strings.TrimSpace(string(data)), keys, nil
}

func fetch(ctx context.Context, from string) (string, error) {
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, from, nil)
	if err != nil {
		return "", err
	}
	res, err := http.DefaultClient.Do(req)
	if err != nil {
		return "", err
	}
	defer res.Body.Close()
	data, err := io.ReadAll(io.LimitReader(res.Body, 1<<20))
	if err == nil && res.StatusCode != http.StatusOK {
		err = fmt.Errorf("%s answered %s", from, res.Status)
	}
	return string(data), err
}
