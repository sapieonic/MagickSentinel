package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"text/tabwriter"
	"time"

	"github.com/google/uuid"

	"github.com/magickvoice/sentinel/server/gateway/internal/api"
	"github.com/magickvoice/sentinel/server/gateway/internal/auth"
	"github.com/magickvoice/sentinel/server/gateway/internal/store"
)

const adminUsage = `usage: gateway admin <command> [flags]

  create-tenant     --name NAME --idp-tenant ID [--timezone Asia/Kolkata] [--id UUID]
  create-team       --tenant UUID --name NAME
  add-user          --tenant UUID --role ROLE --name NAME (--email ADDRESS [--new-account] | --uid UID) [--team NAME]
                    also changes somebody: they get the role, name and team given here
  users             --tenant UUID                list them: uid, address, state, role, team, name
  enrollment-token  --tenant UUID [--count 1] [--ttl 24h]
  set-policy        --tenant UUID --json '{"vad":{"hangup_silence_ms":10000}}'
  rules             --tenant UUID                print the compliance rules in use
  set-rules         --tenant UUID < rules.json   use these from the next call on
  requeue-calls     --tenant UUID [--older-than 3h]

Reads SENTINEL_DATABASE_URL. Results go to standard output, one per line.
Roles: agent, supervisor, qa, compliance, admin, client.`

// runAdmin is the provisioning command line.
//
// It exists because the API cannot create the first tenant, the first administrator or
// the first enrollment token: every admin route needs an administrator to be signed in
// already. It connects with the gateway's own database credential and stays inside
// row-level security; it adds no authority that the credential did not already carry.
func runAdmin(ctx context.Context, args []string, out io.Writer) error {
	if len(args) == 0 {
		return errors.New(adminUsage)
	}
	cmd := args[0]
	fs := flag.NewFlagSet(cmd, flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var (
		tenant   = fs.String("tenant", "", "")
		name     = fs.String("name", "", "")
		idpTen   = fs.String("idp-tenant", "", "")
		timezone = fs.String("timezone", "Asia/Kolkata", "")
		id       = fs.String("id", "", "")
		role     = fs.String("role", "", "")
		email    = fs.String("email", "", "")
		uid      = fs.String("uid", "", "")
		team     = fs.String("team", "", "")
		newAcct  = fs.Bool("new-account", false, "")
		count    = fs.Int("count", 1, "")
		ttl      = fs.Duration("ttl", 24*time.Hour, "")
		policy   = fs.String("json", "", "")
		older    = fs.Duration("older-than", 3*time.Hour, "")
	)
	if err := fs.Parse(args[1:]); err != nil {
		return fmt.Errorf("%w\n\n%s", err, adminUsage)
	}
	if fs.NArg() > 0 {
		return fmt.Errorf("unexpected argument %q\n\n%s", fs.Arg(0), adminUsage)
	}
	need := func(pairs ...string) error {
		for i := 0; i < len(pairs); i += 2 {
			if strings.TrimSpace(pairs[i+1]) == "" {
				return fmt.Errorf("%s needs --%s", cmd, pairs[i])
			}
		}
		if cmd != "create-tenant" {
			if _, err := uuid.Parse(*tenant); err != nil {
				return fmt.Errorf("--tenant must be the id create-tenant printed: %w", err)
			}
		}
		return nil
	}

	// Validated before the database is touched, so a typo is not reported as an outage.
	var run func(*store.Store) error
	switch cmd {
	case "create-tenant":
		if err := need("name", *name, "idp-tenant", *idpTen); err != nil {
			return err
		}
		run = func(st *store.Store) error {
			created, err := st.CreateTenant(ctx, store.NewTenant{
				ID: *id, Name: *name, IDPTenantID: *idpTen, Timezone: *timezone,
			})
			return printResult(out, created, err)
		}
	case "create-team":
		if err := need("tenant", *tenant, "name", *name); err != nil {
			return err
		}
		run = func(st *store.Store) error {
			created, err := st.CreateTeam(ctx, *tenant, *name)
			return printResult(out, created, err)
		}
	case "add-user":
		if err := need("tenant", *tenant, "name", *name, "role", *role); err != nil {
			return err
		}
		if (*email == "") == (*uid == "") {
			return errors.New("add-user needs exactly one of --email and --uid")
		}
		if !auth.Role(*role).Valid() {
			return fmt.Errorf("unknown role %q", *role)
		}
		if *email != "" && !strings.Contains(*email, "@") {
			return fmt.Errorf("%q is not an email address", *email)
		}
		if strings.HasPrefix(*uid, store.InviteUID("")) {
			return errors.New("that is an invitation, not a uid; use --email")
		}
		if *newAcct && *email == "" {
			return errors.New("--new-account goes with --email")
		}
		run = func(st *store.Store) error {
			done, err := st.AddUser(ctx, *tenant, store.NewUser{
				UID: *uid, Email: *email, Role: *role, DisplayName: *name, TeamName: *team, NewAccount: *newAcct,
			})
			return printResult(out, describeAdded(done), explainAdd(err, *tenant))
		}
	case "users":
		if err := need("tenant", *tenant); err != nil {
			return err
		}
		run = func(st *store.Store) error {
			people, err := st.People(ctx, *tenant)
			if err != nil {
				return err
			}
			return printPeople(out, people)
		}
	case "enrollment-token":
		if err := need("tenant", *tenant); err != nil {
			return err
		}
		if *count < 1 || *count > 1000 || *ttl <= 0 || *ttl > 30*24*time.Hour {
			return errors.New("--count must be 1 to 1000 and --ttl at most 720h")
		}
		run = func(st *store.Store) error {
			for i := 0; i < *count; i++ {
				token, _, err := st.ProvisionEnrollmentToken(ctx, *tenant, time.Now(), *ttl)
				if err := printResult(out, token, err); err != nil {
					return err
				}
			}
			return nil
		}
	case "set-policy":
		if err := need("tenant", *tenant, "json", *policy); err != nil {
			return err
		}
		var patch map[string]json.RawMessage
		if err := json.Unmarshal([]byte(*policy), &patch); err != nil {
			return fmt.Errorf("--json: %w", err)
		}
		run = func(st *store.Store) error {
			version, err := st.SetPolicy(ctx, *tenant, patch)
			return printResult(out, fmt.Sprintf("policy version %d", version), err)
		}
	case "rules":
		if err := need("tenant", *tenant); err != nil {
			return err
		}
		run = func(st *store.Store) error {
			rs, err := st.ActiveRuleSet(ctx, operator(*tenant))
			if err != nil {
				return err
			}
			// Indented, and in the script it was written in: this is for editing.
			enc := json.NewEncoder(out)
			enc.SetEscapeHTML(false)
			enc.SetIndent("", "  ")
			return enc.Encode(rs.Definition)
		}
	case "set-rules":
		if err := need("tenant", *tenant); err != nil {
			return err
		}
		definition, err := io.ReadAll(os.Stdin)
		if err != nil {
			return err
		}
		if err := api.CheckRuleSet(definition); err != nil {
			return fmt.Errorf("invalid rule set: %w", err)
		}
		run = func(st *store.Store) error {
			rs, err := st.PublishRuleSet(ctx, operator(*tenant), definition)
			if err != nil {
				return err
			}
			return printResult(out, fmt.Sprintf("rule set version %d", rs.Version), nil)
		}
	case "requeue-calls":
		if err := need("tenant", *tenant); err != nil {
			return err
		}
		// The broker drops a second message for the same call for two minutes, and would
		// report it as delivered.
		if *older < 5*time.Minute {
			return errors.New("--older-than must be at least 5m")
		}
		run = func(st *store.Store) error {
			n, err := st.RequeueCalls(ctx, *tenant, *older)
			return printResult(out, fmt.Sprintf("%d calls requeued", n), err)
		}
	default:
		return fmt.Errorf("unknown command %q\n\n%s", cmd, adminUsage)
	}

	dsn := os.Getenv("SENTINEL_DATABASE_URL")
	if dsn == "" {
		return errors.New("SENTINEL_DATABASE_URL is required")
	}
	st, err := store.Open(ctx, dsn)
	if err != nil {
		return fmt.Errorf("database: %w", err)
	}
	defer st.Close()
	return run(st)
}

// operator is whoever has the gateway's database credential, acting for one tenant.
func operator(tenant string) *auth.Identity {
	return &auth.Identity{TenantID: tenant, UserUID: "cli", Role: auth.RoleAdmin}
}

// describeAdded says which of the things add-user can do it did.
func describeAdded(done store.AddedUser) string {
	var b strings.Builder
	for _, uid := range done.Suspended {
		fmt.Fprintf(&b, "suspended %s, which had this address\n", uid)
	}
	switch {
	case done.UID == "" && done.Changed:
		b.WriteString("changed the invitation; it applies when they first sign in with this address")
	case done.UID == "":
		b.WriteString("invited; it applies when they first sign in with this address")
	case done.Changed:
		fmt.Fprintf(&b, "changed %s; it applies from their next request", done.UID)
	default:
		fmt.Fprintf(&b, "added %s; nobody here had that uid before", done.UID)
	}
	return b.String()
}

// explainAdd turns a refusal into what to do about it.
func explainAdd(err error, tenant string) error {
	list := "`gateway admin users --tenant " + tenant + "`"
	var why string
	switch {
	case errors.Is(err, store.ErrAddressUnknown):
		why = "there are people here whose sign-in address is not known yet, and this may be one of them.\n" +
			list + " lists them, with \"unknown\" for the address; it is filled in the next time they use Sentinel.\n" +
			"If it is one of them, repeat this with --uid UID in place of --email.\n" +
			"If it is not, repeat it with --new-account added."
	case errors.Is(err, store.ErrAddressSuspended):
		why = "the account with this address is suspended. " + list + " shows its uid.\n" +
			"To let the same person back in, repeat this with --uid UID in place of --email.\n" +
			"If the address belongs to another account now, repeat it with --new-account added."
	case errors.Is(err, store.ErrAddressAmbiguous):
		why = "several accounts sign in with this address. " + list + " shows them.\n" +
			"Repeat this with --uid UID in place of --email, for each one that has to change."
	case errors.Is(err, store.ErrOtherTenant):
		why = "another customer in this database has this uid, or an invitation to this address that nobody has used yet.\n" +
			"A person who has signed in before can be added with --uid."
	default:
		return err
	}
	return fmt.Errorf("nothing was changed: %s", why)
}

func printPeople(out io.Writer, people []store.Person) error {
	w := tabwriter.NewWriter(out, 0, 0, 2, ' ', 0)
	fmt.Fprintln(w, "UID\tADDRESS\tSTATE\tROLE\tTEAM\tNAME")
	for _, p := range people {
		uid, address, team := p.UID, "unknown", p.TeamName
		if uid == "" {
			uid = "-"
		}
		if p.Email != nil {
			address = *p.Email
		}
		if team == "" {
			team = "-"
		}
		fmt.Fprintf(w, "%s\t%s\t%s\t%s\t%s\t%s\n", uid, address, p.State, p.Role, team, p.DisplayName)
	}
	return w.Flush()
}

func printResult(out io.Writer, result string, err error) error {
	if err != nil {
		return err
	}
	_, err = fmt.Fprintln(out, result)
	return err
}
