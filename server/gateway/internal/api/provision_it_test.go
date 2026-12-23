package api_test

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/golang-jwt/jwt/v5"

	"github.com/magickvoice/sentinel/server/gateway/internal/auth"
	"github.com/magickvoice/sentinel/server/gateway/internal/store"
)

// plainToken is what Identity Platform mints with no provisioning service: no tenant_id,
// role or team_id.
func (f *fixture) plainToken(uid, email string, verified bool) string {
	f.t.Helper()
	c := &auth.Claims{RegisteredClaims: jwt.RegisteredClaims{
		Subject: uid, Issuer: "https://securetoken.google.com/sentinel-test",
		Audience:  jwt.ClaimStrings{"sentinel-test"},
		ExpiresAt: jwt.NewNumericDate(f.now.Add(time.Hour)), IssuedAt: jwt.NewNumericDate(f.now),
	}, Email: email, EmailVerified: verified}
	c.Firebase.Tenant = "acme"
	tok := jwt.NewWithClaims(jwt.SigningMethodRS256, c)
	tok.Header["kid"] = "test-key"
	s, err := tok.SignedString(f.priv)
	if err != nil {
		f.t.Fatal(err)
	}
	return s
}

func (f *fixture) session(token string) (int, map[string]any) {
	f.t.Helper()
	resp, body := f.do(http.MethodPost, "/v1/sessions", token, nil)
	var out struct {
		User map[string]any `json:"user"`
		Code string         `json:"code"`
	}
	_ = json.Unmarshal(body, &out)
	if out.User == nil {
		out.User = map[string]any{"code": out.Code}
	}
	return resp.StatusCode, out.User
}

// knowAddresses gives the seeded people the addresses they would have after signing in.
func (f *fixture) knowAddresses() {
	f.t.Helper()
	if _, err := f.admin.Exec(context.Background(),
		`UPDATE users SET sign_in_email = firebase_uid || '@seed.example'`); err != nil {
		f.t.Fatal(err)
	}
}

func TestAnInvitedPersonSignsInWithoutCustomClaims(t *testing.T) {
	f := newFixture(t)
	f.verifier.SingleTenant = &auth.SingleTenant{TenantID: acmeTenant, IDPTenant: "acme"}
	ctx := context.Background()
	f.knowAddresses()
	if _, err := f.store.AddUser(ctx, acmeTenant, store.NewUser{
		Email: "Ravi@Example.com", Role: "agent", DisplayName: "Ravi", TeamName: "North"}); err != nil {
		t.Fatal(err)
	}

	// Anyone with an account at the identity provider gets this far.
	if code, u := f.session(f.plainToken("idp-stranger", "stranger@example.com", true)); code != http.StatusForbidden || u["code"] != "user_not_provisioned" {
		t.Fatalf("a stranger got %d %v", code, u)
	}
	// With password sign-up on, an unverified address is whatever somebody typed.
	if code, _ := f.session(f.plainToken("idp-imposter", "ravi@example.com", false)); code != http.StatusForbidden {
		t.Fatalf("an unverified address claimed the invitation: %d", code)
	}
	code, u := f.session(f.plainToken("idp-ravi", "ravi@example.com", true))
	if code != http.StatusOK || u["role"] != "agent" || u["team_id"] != teamNorth || u["display_name"] != "Ravi" {
		t.Fatalf("got %d %v", code, u)
	}
	// The invitation is spent.
	if code, _ := f.session(f.plainToken("idp-other", "ravi@example.com", true)); code != http.StatusForbidden {
		t.Fatalf("an invitation was claimed twice: %d", code)
	}
	if code, _ := f.session(f.plainToken(store.InviteUID("x@example.com"), "", false)); code != http.StatusForbidden {
		t.Fatalf("a placeholder id was accepted as a user: %d", code)
	}
}

func TestTheUsersTableOutranksTheToken(t *testing.T) {
	f := newFixture(t)
	admin := f.token("admin-1", acmeTenant, auth.RoleAdmin, "")
	agent := f.token("agent-a", acmeTenant, auth.RoleAgent, teamNorth)

	// A role somebody no longer holds, in a token that has not expired.
	stale := f.token("agent-b", acmeTenant, auth.RoleAdmin, "")
	if resp, _ := f.do(http.MethodGet, "/v1/admin/users", stale, nil); resp.StatusCode != http.StatusForbidden {
		t.Fatalf("a stale admin claim still works: %d", resp.StatusCode)
	}
	if resp, body := f.do(http.MethodPatch, "/v1/admin/users/agent-a", admin, map[string]any{"status": "suspended"}); resp.StatusCode != http.StatusOK {
		t.Fatalf("suspend: %d %s", resp.StatusCode, body)
	}
	if resp, body := f.do(http.MethodGet, "/v1/me/calls", agent, nil); resp.StatusCode != http.StatusForbidden || !strings.Contains(string(body), "user_suspended") {
		t.Fatalf("a suspended agent still has access: %d %s", resp.StatusCode, body)
	}
}

func TestADemotionAppliesToATokenAlreadyIssued(t *testing.T) {
	f := newFixture(t)
	f.verifier.SingleTenant = &auth.SingleTenant{TenantID: acmeTenant, IDPTenant: "acme"}
	f.knowAddresses()
	ctx := context.Background()
	add := func(email, role string) store.AddedUser {
		t.Helper()
		done, err := f.store.AddUser(ctx, acmeTenant, store.NewUser{Email: email, Role: role, DisplayName: "Asha"})
		if err != nil {
			t.Fatal(err)
		}
		return done
	}
	users := func(token string) int {
		resp, _ := f.do(http.MethodGet, "/v1/admin/users", token, nil)
		return resp.StatusCode
	}

	add("asha@example.com", "admin")
	token := f.plainToken("idp-asha", "Asha@Example.com", true)
	if code := users(token); code != http.StatusOK {
		t.Fatalf("the invited admin got %d", code)
	}
	if done := add("ASHA@example.com ", "agent"); done.UID != "idp-asha" || !done.Changed {
		t.Fatalf("changed %+v", done)
	}
	if code := users(token); code != http.StatusForbidden {
		t.Fatalf("a demoted admin still has admin access: %d", code)
	}

	// Somebody whose role came in the token, and who was never in the table.
	c := &auth.Claims{RegisteredClaims: jwt.RegisteredClaims{
		Subject: "claims-admin", Issuer: "https://securetoken.google.com/sentinel-test",
		Audience: jwt.ClaimStrings{"sentinel-test"}, ExpiresAt: jwt.NewNumericDate(f.now.Add(time.Hour)),
	}, TenantID: acmeTenant, Role: auth.RoleAdmin, Email: "claims@example.com", EmailVerified: true}
	tok := jwt.NewWithClaims(jwt.SigningMethodRS256, c)
	tok.Header["kid"] = "test-key"
	claims, err := tok.SignedString(f.priv)
	if err != nil {
		t.Fatal(err)
	}
	if code := users(claims); code != http.StatusOK {
		t.Fatalf("an admin by claims got %d", code)
	}
	add("claims@example.com", "agent")
	if code := users(claims); code != http.StatusForbidden {
		t.Fatalf("a role in the token outlived the table's: %d", code)
	}

	// No address in the audit log, neither from here nor from the portal's own route.
	add("later@example.com", "agent")
	resp, body := f.do(http.MethodPatch, "/v1/admin/users/"+store.InviteUID("later@example.com"),
		f.token("admin-1", acmeTenant, auth.RoleAdmin, ""), map[string]any{"status": "suspended"})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("withdrawing an invitation: %d %s", resp.StatusCode, body)
	}
	var leaked int
	if err := f.admin.QueryRow(ctx, `SELECT count(*) FROM audit_log
		WHERE entity_id LIKE '%@%' OR detail::text LIKE '%@%'`).Scan(&leaked); err != nil || leaked != 0 {
		t.Fatalf("%d audit entries hold an address, %v", leaked, err)
	}
}

func TestALiveViewEndsWhenItsViewerMayNoLongerWatch(t *testing.T) {
	for change, sql := range map[string]string{
		"demoted":   `UPDATE users SET role = 'agent' WHERE firebase_uid = 'sup-1'`,
		"suspended": `UPDATE users SET status = 'suspended' WHERE firebase_uid = 'sup-1'`,
	} {
		f := newFixture(t)
		ticket := func() string {
			_, body := f.do(http.MethodPost, "/v1/teams/"+teamNorth+"/live/ticket",
				f.token("sup-1", acmeTenant, auth.RoleSupervisor, teamNorth), nil)
			var minted struct {
				Ticket string `json:"ticket"`
			}
			if err := json.Unmarshal(body, &minted); err != nil || minted.Ticket == "" {
				t.Fatalf("no ticket: %s", body)
			}
			return "/v1/teams/" + teamNorth + "/live?ticket=" + minted.Ticket
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		watch := func(path string) *http.Response {
			req, _ := http.NewRequestWithContext(ctx, http.MethodGet, f.server.URL+path, nil)
			resp, err := f.server.Client().Do(req)
			if err != nil {
				t.Fatal(err)
			}
			return resp
		}
		open, unused := ticket(), ticket()
		resp := watch(open)
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("open the stream: %d", resp.StatusCode)
		}
		if _, err := f.admin.Exec(ctx, sql); err != nil {
			t.Fatal(err)
		}
		late := watch(unused)
		if late.StatusCode != http.StatusForbidden {
			t.Errorf("%s: a ticket from before still opens a stream: %d", change, late.StatusCode)
		}
		_ = late.Body.Close()
		if _, err := io.Copy(io.Discard, resp.Body); err != nil {
			t.Errorf("%s: the stream was still open after five seconds: %v", change, err)
		}
		_ = resp.Body.Close()
		cancel()
	}
}

func TestANewTenantIsUsable(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	id, err := f.store.CreateTenant(ctx, store.NewTenant{Name: "New BPO", IDPTenantID: "new-bpo"})
	if err != nil {
		t.Fatal(err)
	}
	policy, err := f.store.PolicyForTenant(ctx, id)
	if err != nil || policy.RulesVersion < 1 {
		t.Fatalf("a new tenant has no active rule set: %+v %v", policy, err)
	}
	if _, err := f.store.CreateTenant(ctx, store.NewTenant{Name: "X", IDPTenantID: "x", Timezone: "Asia/Kolkatta"}); err == nil {
		t.Fatal("a misspelt time zone was accepted; every calling-hours finding would be wrong")
	}
	token, _, err := f.store.ProvisionEnrollmentToken(ctx, id, f.now, time.Hour)
	if err != nil {
		t.Fatal(err)
	}
	if got, err := f.store.ConsumeEnrollmentToken(ctx, token, f.now); err != nil || got != id {
		t.Fatalf("token belongs to %q, %v", got, err)
	}
}

func TestPolicyEditsReachTheDesktop(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	patch := func(s string) (int64, error) {
		var m map[string]json.RawMessage
		if err := json.Unmarshal([]byte(s), &m); err != nil {
			t.Fatal(err)
		}
		return f.store.SetPolicy(ctx, acmeTenant, m)
	}
	v, err := patch(`{"vad":{"hangup_silence_ms":15000},"offline_grace_hours":4,"idle_signout_minutes":0,"allow_agent_audio_playback":true}`)
	if err != nil || v != 2 {
		t.Fatalf("version %d, %v", v, err)
	}
	if v, err = patch(`{"softphone":{"detection":"configured","process_names":["Dialer.exe"]}}`); err != nil || v != 3 {
		t.Fatalf("version %d, %v", v, err)
	}
	for _, bad := range []string{`{"retention":{"audio_days":1}}`, `{"vda":{}}`, `{"offline_grace_hours":"many"}`,
		`{"offline_grace_hours":-1}`, `{"vad":{"hangup_silence_ms":0}}`, `{"vad":{"hangup_silence_ms":-5}}`,
		`{"vad":{"hangup_silence_ms":99999999999}}`, `{"vad":{"hangup_silence_ms":"10000"}}`,
		`{"vad":{"hangup_silence":10000}}`, `{"vad":null}`, `{"vad":[]}`,
		`{"softphone":{"detection":"configured"}}`, `{"softphone":{"detection":"some"}}`} {
		if _, err := patch(bad); err == nil {
			t.Errorf("accepted %s", bad)
		}
	}

	// createSession returns the same policy body as GET /v1/policy, without needing a
	// device certificate.
	_, body := f.do(http.MethodPost, "/v1/sessions", f.token("agent-a", acmeTenant, auth.RoleAgent, teamNorth), nil)
	var got struct {
		Policy struct {
			Version  int  `json:"version"`
			Grace    int  `json:"offline_grace_hours"`
			Idle     *int `json:"idle_signout_minutes"`
			Playback bool `json:"allow_agent_audio_playback"`
			VAD      struct {
				Silence int `json:"hangup_silence_ms"`
			} `json:"vad"`
			Softphone struct {
				Detection string   `json:"detection"`
				Names     []string `json:"process_names"`
			} `json:"softphone"`
		} `json:"policy"`
	}
	if err := json.Unmarshal(body, &got); err != nil {
		t.Fatal(err)
	}
	p := got.Policy
	if p.Version != 3 || p.Grace != 4 || p.Idle == nil || *p.Idle != 0 || !p.Playback || p.VAD.Silence != 15000 ||
		p.Softphone.Detection != "configured" || len(p.Softphone.Names) != 1 {
		t.Fatalf("policy as served: %s", body)
	}
}

func TestLinkedRecordsAreShownAndCountedAsOneConversation(t *testing.T) {
	f := newFixture(t)
	ctx := context.Background()
	const partOne, partTwo = "c0000000-0000-0000-0000-00000000000a", "c0000000-0000-0000-0000-0000000000a2"
	for _, sql := range []string{
		`INSERT INTO calls (id, tenant_id, device_id, user_uid, team_id, started_at, ended_at,
		                    duration_ms, capture_tier, status, continues_call_id, rules_skipped)
		 VALUES ('` + partTwo + `','` + acmeTenant + `','dddddddd-0000-0000-0000-000000000001','agent-a','` + teamNorth + `',
		         '2026-09-01T10:06:00Z','2026-09-01T10:07:00Z',60000,'A','complete','` + partOne + `',
		         '[{"rule_id":"missing_identification","reason":"judged_on_earlier_record"}]')`,
		`INSERT INTO analyses (call_id, tenant_id, prompt_version, model, summary, disposition, sentiment)
		 VALUES ('` + partTwo + `','` + acmeTenant + `','v1','test','Repeated the promise.','ptp','{}')`,
		`INSERT INTO ptps (tenant_id, call_id, amount_paise, confidence)
		 VALUES ('` + acmeTenant + `','` + partTwo + `',1500000,0.9)`,
	} {
		if _, err := f.admin.Exec(ctx, sql); err != nil {
			t.Fatal(err)
		}
	}
	agent := f.token("agent-a", acmeTenant, auth.RoleAgent, teamNorth)
	detail := func(id string) (d struct {
		Continues   *string          `json:"continues_call_id"`
		ContinuedBy *string          `json:"continued_by_call_id"`
		Skipped     []map[string]any `json:"rules_skipped"`
	}) {
		_, body := f.do(http.MethodGet, "/v1/me/calls/"+id, agent, nil)
		if err := json.Unmarshal(body, &d); err != nil {
			t.Fatalf("%v: %s", err, body)
		}
		return d
	}
	one, two := detail(partOne), detail(partTwo)
	if one.Continues != nil || one.ContinuedBy == nil || *one.ContinuedBy != partTwo {
		t.Fatalf("part one: %+v", one)
	}
	if two.Continues == nil || *two.Continues != partOne || two.ContinuedBy != nil || len(two.Skipped) != 1 {
		t.Fatalf("part two: %+v", two)
	}

	_, body := f.do(http.MethodGet, "/v1/me/stats?from=2026-09-01&to=2026-09-02", agent, nil)
	var stats struct {
		Calls   int     `json:"calls"`
		PTPRate float64 `json:"ptp_rate"`
		Paise   int64   `json:"ptp_amount_paise"`
	}
	if err := json.Unmarshal(body, &stats); err != nil {
		// The endpoint nests the agent beside the median.
		t.Fatalf("%v: %s", err, body)
	}
	if !strings.Contains(string(body), `"calls":1`) || !strings.Contains(string(body), `"ptp_amount_paise":1500000`) {
		t.Fatalf("two records of one conversation were counted twice: %s", body)
	}
}

func TestScorecardFiguresArePerConversation(t *testing.T) {
	f := newFixture(t)
	// agent-a: the seeded five-minute call, a one-minute continuation of it, and one
	// separate call.
	const one, two, other = "c0000000-0000-0000-0000-00000000000a", "c0000000-0000-0000-0000-0000000000a2",
		"c0000000-0000-0000-0000-0000000000a3"
	for _, sql := range []string{
		`INSERT INTO calls (id, tenant_id, device_id, user_uid, team_id, started_at, ended_at,
		                    duration_ms, capture_tier, status, continues_call_id) VALUES
		 ('` + two + `','` + acmeTenant + `','dddddddd-0000-0000-0000-000000000001','agent-a','` + teamNorth + `',
		  '2026-09-01T10:06:00Z','2026-09-01T10:07:00Z',60000,'A','complete','` + one + `'),
		 ('` + other + `','` + acmeTenant + `','dddddddd-0000-0000-0000-000000000001','agent-a','` + teamNorth + `',
		  '2026-09-01T11:06:00Z','2026-09-01T11:07:00Z',60000,'A','complete',NULL)`,
		`INSERT INTO analyses (call_id, tenant_id, prompt_version, model, summary, disposition, sentiment, talk_ratio) VALUES
		 ('` + two + `','` + acmeTenant + `','v1','test','.','other','{"far_open":-0.5,"far_close":0.1,"delta":0.6}',0.9),
		 ('` + other + `','` + acmeTenant + `','v1','test','.','other','{"far_open":0,"far_close":0.5,"delta":0.5}',0.2)`,
		// The same rule on both parts, and by both tiers, is one flag; a second rule is
		// another. A suspicion nobody has confirmed is none.
		`INSERT INTO flags (tenant_id, call_id, rule_id, rule_set_version, severity, tier, cross_record)
		 SELECT '` + acmeTenant + `', v.call::uuid, v.rule, 1, 'high', v.tier, v.linked
		   FROM (VALUES ('` + one + `','abusive_language',1,false), ('` + two + `','abusive_language',1,false),
		                ('` + two + `','abusive_language',2,false), ('` + two + `','false_legal_threat',1,false),
		                ('` + two + `','third_party_disclosure',1,true), ('` + other + `','abusive_language',1,false)
		        ) AS v(call, rule, tier, linked)`,
	} {
		if _, err := f.admin.Exec(context.Background(), sql); err != nil {
			t.Fatal(err)
		}
	}

	type figures struct {
		UserUID   string  `json:"user_uid"`
		Calls     int     `json:"calls"`
		Sentiment float64 `json:"avg_sentiment_delta"`
		TalkRatio float64 `json:"talk_ratio"`
		Flags     float64 `json:"flags_per_1000"`
	}
	var mine struct {
		Self figures `json:"self"`
	}
	var team struct {
		Agents []figures `json:"agents"`
	}
	const period = "?from=2026-09-01&to=2026-09-02"
	for path, c := range map[string]struct {
		token string
		into  any
	}{
		"/v1/me/stats" + period:                           {f.token("agent-a", acmeTenant, auth.RoleAgent, teamNorth), &mine},
		"/v1/teams/" + teamNorth + "/scorecards" + period: {f.token("sup-1", acmeTenant, auth.RoleSupervisor, teamNorth), &team},
	} {
		resp, body := f.do(http.MethodGet, path, c.token, nil)
		if err := json.Unmarshal(body, c.into); err != nil || resp.StatusCode != http.StatusOK {
			t.Fatalf("%s: %d %v %s", path, resp.StatusCode, err, body)
		}
	}
	got := []figures{mine.Self}
	for _, a := range team.Agents {
		if a.UserUID == "agent-a" {
			got = append(got, a)
		}
	}
	if len(got) != 2 {
		t.Fatalf("agent-a is not on the scorecards: %+v", team)
	}
	// Three rules broken in two conversations. Talk: (0.6 of 5 min and 0.9 of 1) and 0.2.
	// Sentiment: from -0.1 to 0.1, and 0.5.
	near := func(a, b float64) bool { return math.Abs(a-b) < 1e-6 }
	for _, g := range got {
		if g.Calls != 2 || !near(g.Flags, 1500) || !near(g.TalkRatio, (0.65+0.2)/2) || !near(g.Sentiment, (0.2+0.5)/2) {
			t.Errorf("got %+v", g)
		}
	}
}

func TestADatabaseFaultIsNotReportedToADesktopAsRevocation(t *testing.T) {
	f := newFixture(t)
	beat := func() int {
		req := httptest.NewRequest(http.MethodPost, "/v1/heartbeat", strings.NewReader("{}"))
		req.Header.Set("Authorization", "Bearer "+f.token("agent-a", acmeTenant, auth.RoleAgent, teamNorth))
		req.TLS = &tls.ConnectionState{PeerCertificates: []*x509.Certificate{{Raw: []byte("some certificate")}}}
		rec := httptest.NewRecorder()
		f.server.Config.Handler.ServeHTTP(rec, req)
		return rec.Code
	}
	if code := beat(); code != http.StatusForbidden {
		t.Fatalf("an unknown certificate got %d", code)
	}
	// The package shares this database, so the grant goes back.
	t.Cleanup(func() {
		if _, err := f.admin.Exec(context.Background(),
			`GRANT EXECUTE ON FUNCTION sentinel_device_by_cert(text) TO sentinel_app`); err != nil {
			t.Error(err)
		}
	})
	if _, err := f.admin.Exec(context.Background(),
		`REVOKE EXECUTE ON FUNCTION sentinel_device_by_cert(text) FROM sentinel_app, PUBLIC`); err != nil {
		t.Fatal(err)
	}
	if code := beat(); code != http.StatusInternalServerError {
		t.Fatalf("a failed lookup got %d; the desktop stops recording on a 403", code)
	}
}
