// Package auth verifies the two identities Sentinel requires and turns them into a
// request context.
//
// Capture may not run unless **both** are valid:
//
//   - the device, proven by a client certificate issued at enrollment (mTLS), and
//   - the user, proven by a Google Cloud Identity Platform ID token.
//
// The single rule the rest of the server depends on: tenant and role are read from
// the verified token, never from a request body or path parameter. Everything else
// here exists to make that rule impossible to get wrong by accident.
package auth

import (
	"context"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/golang-jwt/jwt/v5"
)

var (
	ErrNoToken        = errors.New("auth: no bearer token")
	ErrTokenInvalid   = errors.New("auth: token invalid")
	ErrNoDeviceCert   = errors.New("auth: no client certificate")
	ErrDeviceRevoked  = errors.New("auth: device revoked")
	ErrTenantMismatch = errors.New("auth: certificate and token disagree on tenant")
	ErrForbidden      = errors.New("auth: role not permitted")
	ErrNotProvisioned = errors.New("auth: user is not provisioned in this tenant")
	ErrSuspended      = errors.New("auth: user is suspended")
)

// Role values, in the order the spec's matrix lists them.
type Role string

const (
	RoleAgent      Role = "agent"
	RoleSupervisor Role = "supervisor"
	RoleQA         Role = "qa"
	RoleCompliance Role = "compliance"
	RoleAdmin      Role = "admin"
	RoleClient     Role = "client"
)

// Valid reports whether r is one of the roles above.
func (r Role) Valid() bool {
	switch r {
	case RoleAgent, RoleSupervisor, RoleQA, RoleCompliance, RoleAdmin, RoleClient:
		return true
	}
	return false
}

// Identity is the verified caller. Constructed only by this package.
type Identity struct {
	UserUID  string
	TenantID string
	// Role is empty when the token carried none; see SingleTenant. The API's
	// Authenticate middleware resolves it from the users table before any handler
	// runs, and refuses the request if it cannot.
	Role   Role
	TeamID string
	// VerifiedEmail is the token's email, and is empty unless the identity provider
	// says it verified it. Used only to match an invitation; never to authorise.
	VerifiedEmail string
	// DisplayName comes from the users table, not from the token.
	DisplayName string
	// DeviceID is set only on connections that presented a device certificate.
	DeviceID string
	// CertFingerprint is the SHA-256 of the presented client certificate, used to
	// look the device up and to check revocation.
	CertFingerprint string
	ExpiresAt       time.Time
}

// Claims carried by an Identity Platform ID token. tenant_id, role and team_id are
// custom claims set by the provisioning path; they are authoritative because Google
// signed them.
type Claims struct {
	jwt.RegisteredClaims
	TenantID string `json:"tenant_id"`
	Role     Role   `json:"role"`
	TeamID   string `json:"team_id"`
	Email    string `json:"email"`
	// EmailVerified matters: with password sign-up enabled, an unverified email is
	// whatever the person typed.
	EmailVerified bool `json:"email_verified"`
	// Firebase-specific block; `tenant` here is the Identity Platform tenant, one
	// per BPO customer, which gives hard isolation at the auth layer.
	Firebase struct {
		Tenant string `json:"tenant"`
	} `json:"firebase"`
}

// KeySource supplies the public keys an ID token is verified against.
type KeySource interface {
	Key(ctx context.Context, kid string) (*rsa.PublicKey, error)
}

// Verifier validates ID tokens.
type Verifier struct {
	Keys     KeySource
	Issuer   string
	Audience string
	// Leeway absorbs clock skew between the endpoint and the gateway. Collections
	// desktops are not reliably time-synced.
	Leeway time.Duration
	// Now is injectable for tests.
	Now func() time.Time
	// SingleTenant, when set, accepts tokens that carry no custom claims.
	SingleTenant *SingleTenant
}

// SingleTenant maps one Identity Platform tenant onto one Sentinel tenant, for a
// deployment that serves a single customer.
//
// Identity Platform mints ID tokens without our tenant_id and role claims unless
// something with a service account sets them on each user after that user's first
// sign-in. Without that provisioning service every sign-in fails, so a deployment that
// has not built one could not be used at all. Here the tenant is taken instead from
// `firebase.tenant`, which Google signs and the user cannot choose, and the role from
// the users table.
//
// It grants nothing by itself. In particular a person who can sign in to the identity
// provider but has no users row gets a 403: with a Google provider enabled, that is
// anyone with a Google account.
type SingleTenant struct {
	TenantID  string
	IDPTenant string
}

func (v *Verifier) now() time.Time {
	if v.Now != nil {
		return v.Now()
	}
	return time.Now()
}

// Verify parses and validates a token, returning the identity it asserts.
func (v *Verifier) Verify(ctx context.Context, raw string) (*Identity, error) {
	claims := &Claims{}
	parser := jwt.NewParser(
		jwt.WithValidMethods([]string{"RS256"}),
		jwt.WithIssuer(v.Issuer),
		jwt.WithAudience(v.Audience),
		jwt.WithLeeway(v.Leeway),
		jwt.WithTimeFunc(v.now),
		jwt.WithExpirationRequired(),
	)
	_, err := parser.ParseWithClaims(raw, claims, func(t *jwt.Token) (any, error) {
		kid, _ := t.Header["kid"].(string)
		if kid == "" {
			return nil, errors.New("token has no kid")
		}
		return v.Keys.Key(ctx, kid)
	})
	if err != nil {
		return nil, fmt.Errorf("%w: %v", ErrTokenInvalid, err)
	}
	if claims.Subject == "" {
		return nil, fmt.Errorf("%w: no subject", ErrTokenInvalid)
	}
	if st := v.SingleTenant; st != nil && claims.TenantID == "" {
		if st.IDPTenant == "" || claims.Firebase.Tenant != st.IDPTenant {
			return nil, fmt.Errorf("%w: not issued under this deployment's identity tenant", ErrTokenInvalid)
		}
		claims.TenantID = st.TenantID
		// A role with no tenant_id beside it did not come from our provisioning, so
		// the users table decides.
		claims.Role, claims.TeamID = "", ""
	} else if claims.TenantID == "" {
		return nil, fmt.Errorf("%w: no tenant_id claim", ErrTokenInvalid)
	} else if !claims.Role.Valid() {
		return nil, fmt.Errorf("%w: role %q", ErrTokenInvalid, claims.Role)
	}
	exp, _ := claims.GetExpirationTime()
	id := &Identity{
		UserUID:  claims.Subject,
		TenantID: claims.TenantID,
		Role:     claims.Role,
		TeamID:   claims.TeamID,
	}
	if claims.EmailVerified {
		id.VerifiedEmail = strings.ToLower(strings.TrimSpace(claims.Email))
	}
	if exp != nil {
		id.ExpiresAt = exp.Time
	}
	return id, nil
}

// CertFingerprint is the device's stable identifier: the SHA-256 of its DER
// certificate, matched against devices.cert_fingerprint.
func CertFingerprint(cert *x509.Certificate) string {
	sum := sha256.Sum256(cert.Raw)
	return hex.EncodeToString(sum[:])
}

// DeviceLookup resolves a presented certificate to a device row.
type DeviceLookup interface {
	DeviceByCertFingerprint(ctx context.Context, fingerprint string) (deviceID, tenantID, status string, err error)
}

// BearerToken pulls the raw token out of an Authorization header.
func BearerToken(r *http.Request) (string, error) {
	h := r.Header.Get("Authorization")
	if h == "" {
		return "", ErrNoToken
	}
	const prefix = "Bearer "
	if len(h) <= len(prefix) || !strings.EqualFold(h[:len(prefix)], prefix) {
		return "", fmt.Errorf("%w: malformed Authorization header", ErrNoToken)
	}
	return strings.TrimSpace(h[len(prefix):]), nil
}

type ctxKey struct{}

// WithIdentity stores a verified identity on the context.
func WithIdentity(ctx context.Context, id *Identity) context.Context {
	return context.WithValue(ctx, ctxKey{}, id)
}

// FromContext returns the verified identity, or nil.
func FromContext(ctx context.Context) *Identity {
	id, _ := ctx.Value(ctxKey{}).(*Identity)
	return id
}

// MustFromContext panics when no identity is present.
//
// Reaching a handler with no identity means a route was mounted outside the
// authentication middleware. That is a wiring bug, not a runtime condition, and
// failing loudly in tests beats serving an unauthenticated request in production.
func MustFromContext(ctx context.Context) *Identity {
	id := FromContext(ctx)
	if id == nil {
		panic("auth: handler reached with no verified identity; check middleware wiring")
	}
	return id
}

// Capability names from the role matrix in spec section 13.4.
type Capability string

const (
	CapOwnCalls       Capability = "own_calls"
	CapTeamCalls      Capability = "team_calls"
	CapAllTenantCalls Capability = "all_tenant_calls"
	CapFlaggedOnly    Capability = "flagged_calls_only"
	CapResolveFlags   Capability = "resolve_flags"
	CapEditRules      Capability = "edit_rules"
	CapManageFleet    Capability = "manage_devices_users"
)

// matrix mirrors spec section 13.4 exactly. Audio playback is deliberately absent:
// it is a policy decision per tenant for agents and clients, so it is evaluated with
// the tenant row in hand rather than from the role alone (see CanPlayAudio).
var matrix = map[Capability]map[Role]bool{
	CapOwnCalls: {
		RoleAgent: true, RoleSupervisor: true, RoleQA: true, RoleCompliance: true, RoleAdmin: true,
	},
	CapTeamCalls: {
		RoleSupervisor: true, RoleQA: true, RoleCompliance: true, RoleAdmin: true,
	},
	CapAllTenantCalls: {
		RoleQA: true, RoleCompliance: true, RoleAdmin: true,
	},
	CapFlaggedOnly: {
		RoleClient: true,
	},
	CapResolveFlags: {
		RoleQA: true, RoleCompliance: true, RoleAdmin: true,
	},
	CapEditRules: {
		RoleCompliance: true, RoleAdmin: true,
	},
	CapManageFleet: {
		RoleAdmin: true,
	},
}

// Can reports whether a role holds a capability.
func (id *Identity) Can(c Capability) bool {
	if id == nil {
		return false
	}
	return matrix[c][id.Role]
}

// CanPlayAudio applies the two policy-gated cells of the matrix. Agents and bank
// clients get playback only when the tenant allows it; everyone else with call
// access always does.
func (id *Identity) CanPlayAudio(tenantAllowsAgentPlayback bool) bool {
	if id == nil {
		return false
	}
	switch id.Role {
	case RoleAgent, RoleClient:
		return tenantAllowsAgentPlayback
	case RoleSupervisor, RoleQA, RoleCompliance, RoleAdmin:
		return true
	}
	return false
}

// Require is middleware that rejects callers without a capability.
func Require(c Capability, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !FromContext(r.Context()).Can(c) {
			writeError(w, http.StatusForbidden, "forbidden", "role not permitted")
			return
		}
		next.ServeHTTP(w, r)
	})
}

func writeError(w http.ResponseWriter, status int, code, msg string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]string{"code": code, "message": msg})
}

// ------------------------------------------------------------------- JWKS

// GoogleIssuer is the Identity Platform issuer template; %s is the GCP project.
const GoogleIssuer = "https://securetoken.google.com/%s"

// GoogleJWKSURL serves the x509 certificates Identity Platform signs with.
const GoogleJWKSURL = "https://www.googleapis.com/robot/v1/metadata/x509/securetoken@system.gserviceaccount.com"

// CachingKeySource fetches and caches signing keys.
//
// When they cannot be fetched again, the last good ones go on being used until MaxStale
// after they were fetched, and then nothing verifies. In between, a key that the provider
// has withdrawn is still believed; that is weighed against refusing every desktop and
// every screen because the provider, or the way to it, is down for an hour.
type CachingKeySource struct {
	URL    string
	Client *http.Client
	// TTL is how long keys are used before they are fetched again.
	TTL time.Duration
	// MaxStale is how long they may be used if that fails. The default is a day.
	MaxStale time.Duration
	Now      func() time.Time

	mu        sync.RWMutex
	keys      map[string]*rsa.PublicKey
	fetchedAt time.Time
	// failure is what the last attempt met, if it failed. No other is made before
	// nextFetch: an endpoint that is down would otherwise hold up every request for its
	// timeout, and a made-up key id would send each one there.
	failure   error
	nextFetch time.Time

	fetching sync.Mutex
}

// keyRetry is the least time between two attempts to fetch the keys.
const keyRetry = 30 * time.Second

func (c *CachingKeySource) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

func (c *CachingKeySource) Key(ctx context.Context, kid string) (*rsa.PublicKey, error) {
	key, stale, err := c.cached(kid)
	if key != nil && !stale {
		return key, nil
	}
	if key == nil {
		c.fetching.Lock()
	} else if !c.fetching.TryLock() {
		return key, nil // Somebody is already asking, and this one will do meanwhile.
	}
	defer c.fetching.Unlock()
	if c.mayFetch() {
		c.refresh(ctx)
	}
	if key, _, err = c.cached(kid); key != nil {
		return key, nil
	}
	return nil, err
}

// cached returns the key if it may still be used, and whether it is time for a new one.
func (c *CachingKeySource) cached(kid string) (key *rsa.PublicKey, stale bool, err error) {
	c.mu.RLock()
	defer c.mu.RUnlock()
	age := c.now().Sub(c.fetchedAt)
	if key = c.keys[kid]; key != nil && age < c.maxStale() {
		return key, age >= c.ttl(), nil
	}
	if c.failure != nil {
		return nil, true, c.failure
	}
	return nil, true, fmt.Errorf("auth: no signing key for kid %q", kid)
}

func (c *CachingKeySource) mayFetch() bool {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return !c.now().Before(c.nextFetch)
}

func (c *CachingKeySource) maxStale() time.Duration {
	if c.MaxStale == 0 {
		return max(24*time.Hour, c.ttl())
	}
	return c.MaxStale
}

func (c *CachingKeySource) ttl() time.Duration {
	if c.TTL == 0 {
		return time.Hour
	}
	return c.TTL
}

// refresh fetches the keys, or notes why it could not and when to try again.
func (c *CachingKeySource) refresh(ctx context.Context) {
	keys, err := c.fetch(ctx)
	if err != nil && ctx.Err() != nil {
		return // The caller went away. That says nothing about the endpoint.
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.failure, c.nextFetch = err, c.now().Add(keyRetry)
	if err == nil {
		c.keys, c.fetchedAt = keys, c.now()
	}
}

func (c *CachingKeySource) fetch(ctx context.Context) (map[string]*rsa.PublicKey, error) {
	client := c.Client
	if client == nil {
		client = http.DefaultClient
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.URL, nil)
	if err != nil {
		return nil, err
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, fmt.Errorf("auth: fetch signing keys: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("auth: signing key endpoint returned %d", resp.StatusCode)
	}
	var pems map[string]string
	if err := json.NewDecoder(resp.Body).Decode(&pems); err != nil {
		return nil, fmt.Errorf("auth: parse signing keys: %w", err)
	}
	keys := make(map[string]*rsa.PublicKey, len(pems))
	for kid, pemStr := range pems {
		cert, err := parseCertPEM(pemStr)
		if err != nil {
			continue
		}
		if pub, ok := cert.PublicKey.(*rsa.PublicKey); ok {
			keys[kid] = pub
		}
	}
	if len(keys) == 0 {
		return nil, errors.New("auth: signing key set is empty")
	}
	return keys, nil
}
