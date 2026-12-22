// Command healthprobe is the gateway image's HEALTHCHECK.
//
// WHY A BINARY AND NOT `curl` OR `wget`.
//
// The gateway image's final stage is distroless: no shell, no busybox, no package
// manager, nothing but the statically linked gateway. That is the right base for a
// service that terminates TLS, holds database credentials and answers requests from
// the public internet — the attack surface is one binary, and there is nothing for a
// remote-code-execution primitive to exec.
//
// Docker's HEALTHCHECK, though, runs a command inside the container. With no shell
// and no HTTP client there is nothing to run. The usual workarounds are all worse
// than this file:
//
//   - Switch the base to alpine so busybox wget is available. That adds a shell to a
//     production image for the sole benefit of the orchestrator, which is a poor
//     trade — and the shell is the first thing a security reviewer asks about.
//   - Drop HEALTHCHECK and rely on the orchestrator's own probe. Fine on Kubernetes,
//     useless with `docker compose`, which is the local/dev stack this repository has.
//   - Have the gateway probe itself with a `-healthcheck` flag. That means editing
//     server/gateway, which this work stream does not own.
//
// So: a few hundred lines of standard library, compiled in the same builder stage
// from the same toolchain, copied into the final image, no dependencies.
//
// WHAT IT PROBES.
//
// Both `/healthz` and `/readyz` exist in server/gateway/internal/api/server.go and both
// are required by the gateway image's HEALTHCHECK. The distinction between them is the
// point, and the gateway's own comment on `readyz` puts it well: liveness asks "is the
// process wedged", readiness asks "can it actually do the job".
//
// For this product the second question is the one that matters, because the job
// includes accepting ingest. A gateway that is up and cannot reach its object store
// answers the WebSocket, takes the audio, fails the blob write and loses the call —
// and that is silent from the desktop's point of view, because the segment simply goes
// unacked and sits in the spool until the 72-hour bound evicts it. `/readyz` returns
// 503 in that state and `/healthz` returns 200, so probing only liveness would report
// a container that is destroying audio as healthy.
//
// TLS.
//
// With SENTINEL_TLS_CERT set the gateway's only listener is HTTPS, so the probe is too.
// It connects to loopback and verifies against the certificate file the gateway itself
// is configured with, under the name in that file. Nothing is skipped, so an expired
// certificate makes the container unhealthy, which is what it is: every desktop on the
// floor is refusing it at the same moment.
//
// THE `-tolerate-404` FLAG is retained and NOT used by the gateway image any more. It
// existed because /readyz was being written by another work stream while this probe
// was: requiring an endpoint that did not exist yet would have reported every gateway
// image unhealthy, and ignoring it would have meant still ignoring it a year later, so
// a 404 from an optional path counted as "not implemented yet". /readyz has landed and
// the flag is gone from the Dockerfile. It is kept here for the next endpoint in the
// same position — and note that it tolerates 404 only: a 500, a 503 or a timeout on an
// optional path is still unhealthy, because those mean "implemented and broken".
package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"strings"
	"time"
)

func main() {
	var (
		base     = flag.String("base", "", "base URL to probe (default: loopback, from SENTINEL_ADDR and SENTINEL_TLS_CERT)")
		required = flag.String("required", "/healthz", "comma-separated paths that must return 2xx")
		optional = flag.String("optional", "", "comma-separated paths that may be absent")
		tolerate = flag.Bool("tolerate-404", false, "treat 404 on an optional path as not-yet-implemented rather than unhealthy")
		timeout  = flag.Duration("timeout", 3*time.Second, "per-request timeout")
	)
	flag.Parse()

	target, tlsCfg, err := local(os.Getenv("SENTINEL_ADDR"), os.Getenv("SENTINEL_TLS_CERT"))
	if err != nil {
		fmt.Fprintf(os.Stderr, "unhealthy: %v\n", err)
		os.Exit(1)
	}
	if *base == "" {
		*base = target
	}

	// One client, no redirects followed. A health endpoint that 302s is a
	// misconfiguration and should read as unhealthy rather than being chased.
	client := &http.Client{
		Timeout: *timeout,
		CheckRedirect: func(*http.Request, []*http.Request) error {
			return errors.New("health endpoint redirected; treating as unhealthy")
		},
		Transport: &http.Transport{
			DialContext:       (&net.Dialer{Timeout: *timeout}).DialContext,
			DisableKeepAlives: true,
			TLSClientConfig:   tlsCfg,
		},
	}

	var failures []string

	for _, p := range split(*required) {
		if err := probe(client, *base+p, *timeout, false, false); err != nil {
			failures = append(failures, fmt.Sprintf("%s: %v", p, err))
		}
	}
	for _, p := range split(*optional) {
		if err := probe(client, *base+p, *timeout, true, *tolerate); err != nil {
			failures = append(failures, fmt.Sprintf("%s: %v", p, err))
		}
	}

	if len(failures) > 0 {
		// stderr, and exit 1: `docker inspect` surfaces the last few health-check
		// outputs, and "which path failed and why" is the whole diagnostic value of
		// having run a probe at all.
		fmt.Fprintf(os.Stderr, "unhealthy: %s\n", strings.Join(failures, "; "))
		os.Exit(1)
	}
	fmt.Println("ok")
}

// local works out where this container's gateway listens and how to trust it.
func local(addr, certPath string) (string, *tls.Config, error) {
	port := "8080"
	if addr != "" {
		_, p, err := net.SplitHostPort(addr)
		if err != nil {
			return "", nil, fmt.Errorf("SENTINEL_ADDR: %w", err)
		}
		port = p
	}
	host := net.JoinHostPort("127.0.0.1", port)
	if certPath == "" {
		return "http://" + host, nil, nil
	}
	raw, err := os.ReadFile(certPath)
	if err != nil {
		return "", nil, err
	}
	roots := x509.NewCertPool()
	name := ""
	for block, rest := pem.Decode(raw); block != nil; block, rest = pem.Decode(rest) {
		cert, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			return "", nil, fmt.Errorf("%s: %w", certPath, err)
		}
		roots.AddCert(cert)
		if name == "" && len(cert.DNSNames) > 0 {
			name = strings.Replace(cert.DNSNames[0], "*", "probe", 1)
		}
	}
	if name == "" {
		return "", nil, fmt.Errorf("%s names no host", certPath)
	}
	return "https://" + host, &tls.Config{RootCAs: roots, ServerName: name, MinVersion: tls.VersionTLS13}, nil
}

func probe(client *http.Client, url string, timeout time.Duration, optional, tolerate404 bool) error {
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return err
	}
	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	// Drain so the connection can be reused or closed cleanly rather than being
	// abandoned mid-response, which shows up in the gateway's logs as a client error
	// every health-check interval.
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))

	if resp.StatusCode >= 200 && resp.StatusCode < 300 {
		return nil
	}
	if optional && tolerate404 && resp.StatusCode == http.StatusNotFound {
		// Not yet implemented. Deliberately noisy on stdout so it is visible in
		// `docker inspect` output that the container is passing with a tolerance
		// applied, rather than passing outright.
		fmt.Printf("note: %s returned 404 and is treated as not-yet-implemented\n", url)
		return nil
	}
	return fmt.Errorf("status %d", resp.StatusCode)
}

func split(s string) []string {
	var out []string
	for _, p := range strings.Split(s, ",") {
		if p = strings.TrimSpace(p); p != "" {
			out = append(out, p)
		}
	}
	return out
}
