package main

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"io"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func writePair(t *testing.T, dir, name string) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	tmpl := &x509.Certificate{SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: name},
		NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(time.Hour)}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}
	keyDER, _ := x509.MarshalPKCS8PrivateKey(key)
	for file, block := range map[string]*pem.Block{
		"cert.pem": {Type: "CERTIFICATE", Bytes: der}, "key.pem": {Type: "PRIVATE KEY", Bytes: keyDER},
	} {
		if err := os.WriteFile(filepath.Join(dir, file), pem.EncodeToMemory(block), 0o600); err != nil {
			t.Fatal(err)
		}
	}
}

func TestARenewedCertificateIsServedWithoutARestart(t *testing.T) {
	dir := t.TempDir()
	r := &certReloader{certPath: filepath.Join(dir, "cert.pem"), keyPath: filepath.Join(dir, "key.pem")}
	if _, err := r.get(nil); err == nil {
		t.Fatal("no certificate on disk must fail at startup")
	}
	serving := func() string {
		r.checked = time.Time{}
		pair, err := r.get(nil)
		if err != nil {
			t.Fatal(err)
		}
		leaf, _ := x509.ParseCertificate(pair.Certificate[0])
		return leaf.Subject.CommonName
	}
	writePair(t, dir, "first")
	if got := serving(); got != "first" {
		t.Fatal(got)
	}
	writePair(t, dir, "the-second-one")
	if got := serving(); got != "the-second-one" {
		t.Fatalf("still serving %q after renewal", got)
	}
	// Half-way through a renewal the pair does not match; the old one must keep working.
	if err := os.WriteFile(filepath.Join(dir, "key.pem"), []byte("partial"), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := serving(); got != "the-second-one" {
		t.Fatal(got)
	}
}

func TestThePortalAndTheAPIShareAnOrigin(t *testing.T) {
	dir := t.TempDir()
	if _, err := withPortal(http.NotFoundHandler(), dir); err == nil {
		t.Fatal("a portal directory with no build in it was accepted")
	}
	_ = os.MkdirAll(filepath.Join(dir, "assets"), 0o755)
	_ = os.WriteFile(filepath.Join(dir, "index.html"), []byte("<app>"), 0o644)
	_ = os.WriteFile(filepath.Join(dir, "assets", "a-1.js"), []byte("js"), 0o644)
	h, err := withPortal(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.WriteString(w, "api "+r.URL.Path)
	}), dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct{ method, path, want string }{
		{"GET", "/", "<app>"}, {"GET", "/calls/123", "<app>"}, {"GET", "/assets", "<app>"},
		{"GET", "/assets/a-1.js", "js"}, {"GET", "/../../etc/passwd", "invalid URL path\n"},
		{"GET", "/v1/calls", "api /v1/calls"}, {"GET", "/healthz", "api /healthz"}, {"POST", "/x", "api /x"},
	} {
		req := httptest.NewRequest(c.method, "http://gw/", nil)
		req.URL.Path = c.path
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if got := rec.Body.String(); got != c.want {
			t.Errorf("%s %s = %q, want %q", c.method, c.path, got, c.want)
		}
	}
}

func TestAdminRejectsBadInputBeforeTouchingTheDatabase(t *testing.T) {
	t.Setenv("SENTINEL_DATABASE_URL", "")
	const tenant = "11111111-1111-1111-1111-111111111111"
	for _, c := range []struct {
		args string
		want string
	}{
		{"", "usage"}, {"frobnicate", "unknown command"},
		{"create-tenant --name Acme", "--idp-tenant"},
		{"add-user --tenant " + tenant + " --name R --role agent", "exactly one of"},
		{"add-user --tenant " + tenant + " --name R --role boss --email a@b", "unknown role"},
		{"add-user --tenant acme --name R --role agent --email a@b", "--tenant must be"},
		{"add-user --tenant " + tenant + " --name R --role agent --uid email:a@b", "use --email"},
		{"add-user --tenant " + tenant + " --name R --role agent --uid u --new-account", "goes with --email"},
		{"users", "--tenant"},
		{"enrollment-token --tenant " + tenant + " --count 0", "--count"},
		{"rules", "--tenant"},
		{"set-rules --tenant " + tenant, "invalid rule set"},
		{"requeue-calls", "--tenant"},
		{"requeue-calls --tenant " + tenant + " --older-than 1m", "at least 5m"},
		{"enrollment-token --tenant " + tenant, "SENTINEL_DATABASE_URL"},
	} {
		var out bytes.Buffer
		err := runAdmin(context.Background(), strings.Fields(c.args), &out)
		if err == nil || !strings.Contains(err.Error(), c.want) {
			t.Errorf("%q: got %v, want %q", c.args, err, c.want)
		}
	}
}
