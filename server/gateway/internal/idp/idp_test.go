package idp

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/magickvoice/sentinel/server/gateway/internal/api"
)

// The first sign-in on a new deployment fails because of something in Google's console.
// The desktop must not be shown what, and the log has to say.
func TestAProviderRefusalSaysWhyInOurLogAndNotToTheCaller(t *testing.T) {
	token := strings.Repeat("eyJhbGciOi", 20)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/token" {
			io.WriteString(w, `{"id_token":"`+token+`"}`)
			return
		}
		w.WriteHeader(http.StatusBadRequest)
		io.WriteString(w, `{"error":{"message":"INVALID_IDP_RESPONSE : The audience in ID Token `+
			`[123.apps.googleusercontent.com] is not authorized for ravi@example.com `+token+`"}}`)
	}))
	defer upstream.Close()

	b, err := New(Config{APIKey: "key", ClientID: "c", OAuthTokenURL: upstream.URL + "/token",
		SignInWithIdP: upstream.URL + "/signin"})
	if err != nil {
		t.Fatal(err)
	}
	_, err = b.ExchangeCode(context.Background(), "code", "verifier", "http://127.0.0.1:1/callback", "c")
	var te *api.TokenError
	if !errors.As(err, &te) || te.Code != "invalid_grant" {
		t.Fatalf("got %v, want invalid_grant", err)
	}
	if !strings.Contains(te.Upstream, "audience") || !strings.Contains(te.Upstream, "123.apps") {
		t.Errorf("the reason is not in the log: %q", te.Upstream)
	}
	if strings.Contains(te.Upstream, "ravi@") || strings.Contains(te.Upstream, token) {
		t.Errorf("an address or a token reached the log: %q", te.Upstream)
	}
	if strings.Contains(te.Error()+te.Description, "audience") {
		t.Errorf("the provider's own words reached the caller: %q", te.Description)
	}
}
