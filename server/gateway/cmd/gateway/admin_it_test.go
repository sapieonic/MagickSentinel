package main

import (
	"bytes"
	"context"
	"fmt"
	"strings"
	"testing"

	"github.com/magickvoice/sentinel/server/gateway/internal/store"
	"github.com/magickvoice/sentinel/server/gateway/internal/testdb"
)

// The provisioning command line against a real, migrated Postgres. Skipped without one;
// run through db/test/gateway_it.sh.

type cliFixture struct {
	*testing.T
	db     *testdb.Pools
	st     *store.Store
	tenant string
}

func newCLIFixture(t *testing.T) *cliFixture {
	db := testdb.Open(t, "cmd")
	c := db.App.Config().ConnConfig
	t.Setenv("SENTINEL_DATABASE_URL", fmt.Sprintf("host='%s' port=%d user='%s' password='%s' dbname='%s' sslmode=disable",
		c.Host, c.Port, c.User, c.Password, c.Database))
	f := &cliFixture{T: t, db: db, st: store.New(db.App)}
	f.exec(`TRUNCATE tenants, audit_log RESTART IDENTITY CASCADE`)
	f.tenant = strings.TrimSpace(f.admin("create-tenant", "--name", "Acme", "--idp-tenant", "acme"))
	f.admin("create-team", "--name", "North", "--tenant", f.tenant)
	return f
}

func (f *cliFixture) exec(sql string, args ...any) {
	f.Helper()
	if _, err := f.db.Admin.Exec(context.Background(), sql, args...); err != nil {
		f.Fatalf("%v\n%s", err, sql)
	}
}

func (f *cliFixture) try(args ...string) (string, error) {
	var out bytes.Buffer
	err := runAdmin(context.Background(), args, &out)
	return out.String(), err
}

func (f *cliFixture) admin(args ...string) string {
	f.Helper()
	out, err := f.try(args...)
	if err != nil {
		f.Fatalf("%v: %v", args, err)
	}
	return out
}

func (f *cliFixture) add(who, role string, more ...string) (string, error) {
	flag := "--uid"
	if strings.Contains(who, "@") {
		flag = "--email"
	}
	return f.try(append([]string{"add-user", "--tenant", f.tenant, "--name", "Asha", "--role", role, flag, who}, more...)...)
}

// must expects success and a message that contains want.
func (f *cliFixture) must(want string) func(string, error) {
	return func(out string, err error) {
		f.Helper()
		if err != nil || !strings.Contains(out, want) {
			f.Fatalf("got %q, %v; want %q", out, err, want)
		}
	}
}

// refused expects an error that contains every one of want, and nothing printed.
func (f *cliFixture) refused(want ...string) func(string, error) {
	return func(out string, err error) {
		f.Helper()
		if err == nil || out != "" {
			f.Fatalf("printed %q and was not refused", out)
		}
		for _, w := range want {
			if !strings.Contains(err.Error(), w) {
				f.Fatalf("the refusal does not mention %q: %v", w, err)
			}
		}
	}
}

// signIn is what a request with a verified address finds: role and status, or "refused".
func (f *cliFixture) signIn(uid, email string) string {
	u, err := f.st.ResolveUser(context.Background(), f.tenant, uid, email)
	if err != nil {
		return "refused"
	}
	return u.Role + "/" + u.Status
}

func (f *cliFixture) signsInAs(uid, email, want string) {
	f.Helper()
	if got := f.signIn(uid, email); got != want {
		f.Fatalf("%s signs in as %s, want %s", uid, got, want)
	}
}

func (f *cliFixture) invitations() (n int) {
	f.Helper()
	if err := f.db.Admin.QueryRow(context.Background(),
		`SELECT count(*) FROM users WHERE firebase_uid LIKE 'email:%'`).Scan(&n); err != nil {
		f.Fatal(err)
	}
	return n
}

func TestAddUserByEmailChangesThePersonWhoSignedIn(t *testing.T) {
	f := newCLIFixture(t)
	f.add("asha@example.com", "admin")
	f.signsInAs("idp-asha", "asha@example.com", "admin/active")

	out, err := f.add("Asha@Example.com", "agent", "--team", "North")
	if err != nil {
		t.Fatal(err)
	}
	f.signsInAs("idp-asha", "asha@example.com", "agent/active")
	if n := f.invitations(); n != 0 {
		t.Fatalf("%d invitations were left behind", n)
	}
	if !strings.Contains(out, "changed idp-asha") {
		t.Fatalf("printed %q", out)
	}
}

func TestAnInvitationCanBeChangedBeforeItIsUsed(t *testing.T) {
	f := newCLIFixture(t)
	f.must("invited")(f.add("asha@example.com", "admin"))
	f.must("changed the invitation")(f.add("asha@example.com", "agent"))
	f.signsInAs("idp-asha", "asha@example.com", "agent/active")
}

func TestAChangeDuringTheFirstSignInIsNotLost(t *testing.T) {
	f := newCLIFixture(t)
	for i := range 40 {
		email, uid := fmt.Sprintf("p%d@example.com", i), fmt.Sprintf("idp-%d", i)
		if _, err := f.add(email, "admin"); err != nil {
			t.Fatal(err)
		}
		signedIn := make(chan string)
		go func() { signedIn <- f.signIn(uid, email) }()
		_, err := f.add(email, "agent")
		<-signedIn
		if err != nil {
			t.Fatal(err)
		}
		f.signsInAs(uid, email, "agent/active")
	}
	if n := f.invitations(); n != 0 {
		t.Fatalf("%d invitations were left behind", n)
	}
}

func TestAddUserRefusesWhenThePersonMayBeSomebodyWithNoKnownAddress(t *testing.T) {
	f := newCLIFixture(t)
	f.must("invited")(f.add("asha@example.com", "admin"))
	f.signsInAs("idp-asha", "asha@example.com", "admin/active")
	// As it was left by the version before migration 0013, which then took the second
	// command for a new invitation.
	f.exec(`UPDATE users SET sign_in_email = NULL`)
	f.exec(`INSERT INTO users (firebase_uid, tenant_id, role, display_name) VALUES ('email:asha@example.com', $1, 'agent', 'Asha')`, f.tenant)

	for _, who := range []string{"asha@example.com", "ravi@example.com"} {
		f.refused("nothing was changed", "admin users --tenant "+f.tenant, "--uid", "--new-account")(f.add(who, "agent"))
	}
	if out := f.admin("users", "--tenant", f.tenant); !strings.Contains(out, "idp-asha  unknown") {
		t.Fatalf("the list does not lead to the uid:\n%s", out)
	}
	f.must("changed idp-asha")(f.add("idp-asha", "supervisor"))
	f.signsInAs("idp-asha", "", "supervisor/active")

	// Their next request tells the address. The invitation beside them is dead, is shown
	// as that, and goes with the next change.
	f.signsInAs("idp-asha", "asha@example.com", "supervisor/active")
	if out := f.admin("users", "--tenant", f.tenant); !strings.Contains(out, "ignored") {
		t.Fatalf("an invitation that nobody will claim is not shown as one:\n%s", out)
	}
	f.must("changed idp-asha")(f.add("asha@example.com", "agent"))
	f.signsInAs("idp-asha", "asha@example.com", "agent/active")
	if n := f.invitations(); n != 0 {
		t.Fatalf("%d invitations were left behind", n)
	}
	f.must("invited")(f.add("ravi@example.com", "agent"))
}

func TestAnAddressThatChangedHands(t *testing.T) {
	f := newCLIFixture(t)
	f.must("invited")(f.add("asha@example.com", "agent"))
	f.signsInAs("idp-one", "asha@example.com", "agent/active")

	// The account was made again at the provider. It is a stranger until somebody says so.
	f.signsInAs("idp-two", "asha@example.com", "refused")
	f.must("suspended idp-one")(f.add("asha@example.com", "agent", "--new-account"))
	f.signsInAs("idp-one", "asha@example.com", "agent/suspended")
	f.must("changed the invitation")(f.add("asha@example.com", "qa"))
	f.signsInAs("idp-two", "asha@example.com", "qa/active")
	f.must("changed idp-two")(f.add("asha@example.com", "agent"))

	// Somebody who was removed is not let back in, nor renamed, by an invitation.
	f.exec(`UPDATE users SET status = 'suspended' WHERE firebase_uid = 'idp-two'`)
	f.refused("suspended", "--uid", "--new-account")(f.add("asha@example.com", "agent"))
	f.must("changed idp-two")(f.add("idp-two", "agent"))
	f.signsInAs("idp-two", "asha@example.com", "agent/active")

	// Two accounts, one address.
	f.must("changed idp-one")(f.add("idp-one", "agent"))
	f.signsInAs("idp-one", "asha@example.com", "agent/active")
	f.refused("several accounts", "--uid")(f.add("asha@example.com", "agent"))

	// An address that the person changed at the provider.
	f.signsInAs("idp-one", "asha.new@example.com", "agent/active")
	f.must("changed idp-one")(f.add("asha.new@example.com", "qa"))
	f.must("changed idp-two")(f.add("asha@example.com", "qa"))
}

func TestOneAddressInTwoTenants(t *testing.T) {
	f := newCLIFixture(t)
	first := f.tenant
	f.must("invited")(f.add("asha@example.com", "admin"))

	f.tenant = strings.TrimSpace(f.admin("create-tenant", "--name", "Rival", "--idp-tenant", "rival"))
	f.refused("another customer")(f.add("asha@example.com", "agent"))
	f.tenant = first
	f.signsInAs("idp-asha", "asha@example.com", "admin/active")

	var rival string
	if err := f.db.Admin.QueryRow(context.Background(), `SELECT id::text FROM tenants WHERE name = 'Rival'`).Scan(&rival); err != nil {
		t.Fatal(err)
	}
	f.tenant = rival
	f.must("invited")(f.add("asha@example.com", "agent"))
	f.refused("another customer")(f.add("idp-asha", "agent"))
	f.signsInAs("idp-rival-asha", "asha@example.com", "agent/active")
	f.must("changed idp-rival-asha")(f.add("asha@example.com", "qa"))
	f.tenant = first
	f.signsInAs("idp-asha", "asha@example.com", "admin/active")
}
