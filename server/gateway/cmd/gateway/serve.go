package main

import (
	"context"
	"crypto/tls"
	"fmt"
	"io/fs"
	"log/slog"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/magickvoice/sentinel/server/gateway/internal/store"
)

// certReloader serves the certificate on disk, noticing when it is replaced.
//
// The public certificate on a VM comes from an ACME client and changes every sixty days
// or so. Loading it once at startup means the gateway goes on presenting the old one
// until somebody restarts it, and on the day it expires every desktop on the floor stops
// connecting at the same moment.
type certReloader struct {
	certPath, keyPath string

	mu      sync.Mutex
	cert    *tls.Certificate
	stamp   string
	checked time.Time
}

// recheck bounds how often the files are examined; handshakes on a busy floor are
// frequent and certificates are not.
const recheck = 30 * time.Second

func (c *certReloader) get(*tls.ClientHelloInfo) (*tls.Certificate, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	now := time.Now()
	if c.cert != nil && now.Sub(c.checked) < recheck {
		return c.cert, nil
	}
	c.checked = now
	stamp, err := fileStamp(c.certPath, c.keyPath)
	if err == nil && stamp == c.stamp {
		return c.cert, nil
	}
	if err == nil {
		var pair tls.Certificate
		if pair, err = tls.LoadX509KeyPair(c.certPath, c.keyPath); err == nil {
			if c.cert != nil {
				slog.Info("TLS certificate reloaded")
			}
			c.cert, c.stamp = &pair, stamp
			return c.cert, nil
		}
	}
	if c.cert != nil {
		// Half-replaced files are normal for a moment during a renewal. The
		// certificate in hand is still good; try again on a later handshake.
		slog.Warn("could not reload the TLS certificate; keeping the current one", "error", err)
		return c.cert, nil
	}
	return nil, err
}

func fileStamp(paths ...string) (string, error) {
	var b strings.Builder
	for _, p := range paths {
		// Stat follows the symlinks certbot points at each renewal.
		info, err := os.Stat(p)
		if err != nil {
			return "", err
		}
		fmt.Fprintf(&b, "%d/%d;", info.ModTime().UnixNano(), info.Size())
	}
	return b.String(), nil
}

// withPortal serves the built portal for everything that is not the API.
func withPortal(apiHandler http.Handler, dir string) (http.Handler, error) {
	index := filepath.Join(dir, "index.html")
	if _, err := os.Stat(index); err != nil {
		return nil, fmt.Errorf("SENTINEL_PORTAL_DIR: %w", err)
	}
	root := os.DirFS(dir)
	files := http.FileServerFS(root)
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/v1/") || r.URL.Path == "/healthz" || r.URL.Path == "/readyz" ||
			(r.Method != http.MethodGet && r.Method != http.MethodHead) {
			apiHandler.ServeHTTP(w, r)
			return
		}
		h := w.Header()
		// The portal holds a bearer token for borrower call content in the page.
		h.Set("X-Frame-Options", "DENY")
		h.Set("X-Content-Type-Options", "nosniff")
		h.Set("Referrer-Policy", "no-referrer")
		name := strings.TrimPrefix(path.Clean(r.URL.Path), "/")
		if info, err := fs.Stat(root, name); err != nil || info.IsDir() {
			// Client-side routes: any path the build does not contain is the app.
			h.Set("Cache-Control", "no-cache")
			http.ServeFileFS(w, r, root, "index.html")
			return
		}
		if strings.HasPrefix(name, "assets/") {
			// Vite puts a content hash in these names.
			h.Set("Cache-Control", "public, max-age=31536000, immutable")
		}
		files.ServeHTTP(w, r)
	}), nil
}

// staleSweeper closes abandoned calls, one tenant at a time.
//
// It is driven by heartbeats rather than by a timer over all tenants, because listing
// tenants is itself a read that no tenant context permits (see AGENTS.md on tenant
// isolation). A tenant with no desktop online has nobody waiting, and is swept as soon as
// one appears.
type staleSweeper struct {
	store *store.Store
	log   *slog.Logger
	every time.Duration

	mu   sync.Mutex
	last map[string]time.Time
}

func (s *staleSweeper) seen(tenantID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.last == nil {
		s.last = map[string]time.Time{}
	}
	if time.Since(s.last[tenantID]) < s.every {
		return
	}
	s.last[tenantID] = time.Now()
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
		defer cancel()
		finalized, discarded, err := s.store.FinalizeStaleCalls(ctx, tenantID)
		if err != nil {
			s.log.Error("stale call sweep", "tenant_id", tenantID, "error", err)
			return
		}
		if finalized+discarded > 0 {
			s.log.Warn("closed calls whose desktop never finished them",
				"tenant_id", tenantID, "transcribing", finalized, "discarded", discarded)
		}
	}()
}
