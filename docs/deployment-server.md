# Run the servers on one VM

Everything the desktops talk to, on one Linux machine: the gateway (API, call ingest and
portal), the transcription and compliance pipeline, Postgres, a message queue and storage
for the recordings.

**Three things to know first.**

1. **People sign in with Google accounts.** The desktop and the portal use Google sign-in
   through Google Cloud Identity Platform. Everyone needs a Google account whose address
   you add. Step 2 sets this up. Our half has been tested against a stand-in for Google.
   A sign-in against a real Google project **has not been done**. Do step 9 on one
   machine before you plan a rollout.
2. **Speech-to-text needs an API key.** The default, Google's Gemini, sends borrower
   audio to a global endpoint outside India and does not support Tamil. Sarvam is the
   India-hosted alternative. See `docs/open-decisions.md`, OPEN-4, and settle this with
   the bank before recording real calls.
3. **Nothing may terminate TLS in front of the gateway.** No nginx, Caddy or cloud HTTPS
   load balancer. The gateway identifies each desktop by a client certificate and has to
   see it. Plain TCP forwarding is fine.

## What you need

| | |
|---|---|
| VM | 2 vCPU, 4 GB RAM, Ubuntu 22.04 or later. The running stack used under 200 MB at rest in our test. The rest is for building the images and for decoding long calls, four at a time. |
| Disk | About 60 MB per hour of recorded call, as 7,200 small files: one per second for each side. **Format the data disk as XFS.** ext4 has a fixed number of files and would reach it with most of the space unused. Encrypt the disk; the bundled store does not encrypt. |
| Name | A DNS name you control, such as `sentinel.example.com`, pointing at the VM. |
| Ports | 443 open to the desktops. 80 as well while certbot fetches a certificate. Nothing else: every other port listens on 127.0.0.1. |
| Software | Docker Engine with Compose 2.24 or later, `git`, `openssl`, `certbot`. |

Put Docker's data on the XFS disk (`"data-root"` in `/etc/docker/daemon.json`) before you
start.

## 1. Get the code and create the credentials

```sh
git clone https://github.com/sapieonic/MagickSentinel.git && cd MagickSentinel
bash deploy/gen-dev-secrets.sh
```

This writes `deploy/.env` (random passwords) and `deploy/pki/device-ca.pem` and
`device-ca.key`, the authority that signs each desktop's certificate. **Copy both
`deploy/.env` and `deploy/pki` somewhere safe, off this machine** (`sudo cp -a`; the key
is readable only by the gateway and root). If the CA key is lost,
every desktop has to be enrolled again.

So that the commands below stay short:

```sh
export COMPOSE_FILE=deploy/compose.yaml:deploy/compose.vm.yaml
```

Every command here is run from this directory, with that set. A new login needs both
again, and `T` from step 6 as well.

## 2. Set up Google sign-in

In the Google Cloud console, in one project:

1. Enable **Identity Platform**. In its settings, allow **tenants**, and create one for
   this customer. Note the tenant ID, such as `acme-x1y2z`.
2. Under **APIs & Services → OAuth consent screen**, choose *Internal* if everyone is in
   one Google Workspace. Otherwise choose *External* and publish it.
3. Under **Credentials**, create two OAuth clients. One of type **Desktop app**, for the
   desktops. One of type **Web application**, for the portal, with the redirect URI
   `https://PROJECT_ID.firebaseapp.com/__/auth/handler`.
4. In Identity Platform, switch to the tenant and add **Google** as a provider, using the
   *Web application* client's ID and secret.
5. In Identity Platform's settings, add your DNS name to **Authorized domains**.
6. Under **Credentials**, note the project's **browser API key**. If you restrict it, allow
   the Identity Toolkit and Token Service APIs. The gateway uses it too, so an HTTP
   referrer restriction would break desktop sign-in.

Then fill in `deploy/.env`:

```sh
SENTINEL_HOSTNAME=sentinel.example.com
SENTINEL_GCP_PROJECT=your-project-id
SENTINEL_IDP_API_KEY=the browser API key
SENTINEL_IDP_TENANT=acme-x1y2z
SENTINEL_OIDC_CLIENT_ID=the DESKTOP client's ID
SENTINEL_OIDC_CLIENT_SECRET=the DESKTOP client's secret
```

The client secret stays on this server. Never put it in an installer; the gateway refuses
a desktop that sends one.

If sign-in fails, `docker compose logs gateway | grep "token endpoint"` shows what Google
said, after `"upstream"`. If that is about the ID token's audience, add the desktop client's ID to the Google provider's allowed client IDs in
Identity Platform. Both clients being in one project should make that unnecessary, and we
have not been able to confirm it.

Other providers, such as Microsoft, are not set up by these steps and are untested.

## 3. Choose the speech provider

In `deploy/.env`, one of:

```sh
SENTINEL_GOOGLE_API_KEY=...            # the default; no Tamil, not India-only
```
```sh
SENTINEL_ASR_PROVIDER=sarvam           # India-hosted
SENTINEL_SARVAM_API_KEY=...
PIPELINE_EXTRAS=sarvam,opus
```

Set `SENTINEL_ASR_LANGUAGES` to what the floor speaks. The pipeline refuses to start
without a key, or with a language its provider cannot read.

That is enough for transcripts and compliance findings. Summaries and promises to pay need
a language model as well: see `SENTINEL_ANALYSIS_PROVIDER` in the same file.

`SENTINEL_JUDGE_PROVIDER` turns on the second look at compliance findings, and at a random
5% of the other calls (`judge_sample_pct` in the rule set, 0 to switch the sample off). A
sampled call is one question to the model for each rule marked `judge`, so five by default.
Without a judge, findings that rest on two linked recordings stay marked **needs review**.

Before the pilot, read [Before the first findings](#before-the-first-findings): the word
lists a new customer starts with report ordinary sentences as critical.

## 4. Get the server certificate

Use a public authority such as Let's Encrypt. Then there is nothing to install on the
desktops.

A certificate from your own authority also works, if its root is in **Trusted Root
Certification Authorities** of the *computer* (not only of the user) on every desktop,
which group policy can do. The desktop program checks the server against the Windows trust
store. A PC that does not have the root cannot enrol or send anything. For a certificate of
your own, put `fullchain.pem` and `privkey.pem` in a directory and run the
`install-cert.sh` line below with that directory, at every renewal.

```sh
sudo certbot certonly --standalone -d sentinel.example.com
sudo deploy/tls/install-cert.sh /etc/letsencrypt/live/sentinel.example.com
sudo ln -s "$PWD/deploy/tls/install-cert.sh" /etc/letsencrypt/renewal-hooks/deploy/sentinel
```

The last line installs each renewal by itself. The gateway picks it up within half a
minute, without a restart.

## 5. Build, and create the database

```sh
docker compose build gateway pipeline
docker compose run --rm migrate
```

The portal is built into the gateway image with the names from step 2. Build again if you
change them.

## 6. Add the customer and the first people

```sh
docker compose run --rm --no-deps gateway admin create-tenant --name "Acme" --idp-tenant acme-x1y2z
```

It prints an ID. Put it in `deploy/.env` as `SENTINEL_TENANT_ID=`, and use it here:

```sh
T=the-id-it-printed
docker compose run --rm --no-deps gateway admin add-user --tenant $T --role admin --name "Asha" --email asha@example.com
docker compose run --rm --no-deps gateway admin create-team --tenant $T --name "North"
docker compose run --rm --no-deps gateway admin add-user --tenant $T --role agent --name "Ravi" --email ravi@example.com --team "North"
```

Roles are `agent`, `supervisor`, `qa`, `compliance`, `admin` and `client`. Someone who
signs in without having been added gets "user_not_provisioned" and sees nothing. How to
change or remove people later is under [Looking after it](#looking-after-it).

## 7. Start it

```sh
docker compose up -d --wait
docker compose ps
curl https://sentinel.example.com/readyz
```

Every service should be `healthy`, and `readyz` should say `"status":"ready"`. The portal
is at `https://sentinel.example.com/`. Everything restarts by itself after a crash or a
reboot, provided Docker itself starts at boot (`sudo systemctl enable docker`).

## 8. Install a desktop

Each machine needs its own token. A token works once and expires after 24 hours.

```sh
docker compose run --rm --no-deps gateway admin enrollment-token --tenant $T --count 5
```

On the Windows machine, in an administrator prompt, on one line:

```bat
msiexec /i Sentinel.msi /qn /l*v install.log APIBASEURL=https://sentinel.example.com ENROLLMENTTOKEN=TOKEN OIDCAUTHORIZEENDPOINT=https://accounts.google.com/o/oauth2/v2/auth OIDCCLIENTID=DESKTOP_CLIENT_ID TENANTHINT=acme-x1y2z
```

| Property | Value |
|---|---|
| `APIBASEURL` | `https://` and your DNS name, with no path. |
| `ENROLLMENTTOKEN` | One token from above. |
| `OIDCAUTHORIZEENDPOINT` | `https://accounts.google.com/o/oauth2/v2/auth` |
| `OIDCCLIENTID` | The **Desktop app** client's ID, as in `SENTINEL_OIDC_CLIENT_ID`. |
| `TENANTHINT` | The Identity Platform tenant ID. |
| `OIDCTENANT` | Leave out. It defaults to `TENANTHINT`. |
| `OIDCTOKENENDPOINT` | Leave out. It defaults to the gateway, which is where sign-in has to go. |
| `PORTALURL` | Leave out. The gateway serves the portal at `APIBASEURL`, which is where the desktop's *Open portal* goes. |

A device certificate lasts one year. Renewing it takes a fresh token on that machine.

## 9. Check one machine before the rest

1. Sign in on the desktop. This is the step nobody has done yet against real Google.
2. In the portal, as the admin, the machine is listed under devices.
3. Make a short call. It should appear in the portal, with a transcript, a minute or two
   after it ends.

If a call does not appear: `docker compose logs --tail 100 gateway pipeline`.

## Before the first findings

**The word lists are a first draft, and every finding they make is a suspicion.** These
ordinary calls are reported as critical:

| What was said | What it is reported as |
|---|---|
| Borrower: "Who is this?" Agent, within two minutes: "Your EMI is due" | third-party disclosure |
| Borrower: "I am not in town." Agent, within two minutes: "Your EMI is due" | third-party disclosure |
| Agent: "We will send a receipt to your home address" | threat of violence |
| Agent, in Hindi: "fir" (then) shortly before "today", "tomorrow" or "by" | threat of arrest |

Introductions and the purpose of the call are recognised **in English and Hindi only**. On
a Tamil, Telugu or Marathi floor every call would be reported for not having them. Switch
`missing_identification` and `no_purpose_disclosure` off there until somebody has written
the lists.

Repeated contact (`repeat_contact`) is **not assessed**: that needs to know which borrower a
call was to, and nothing on the desktop knows it. Every call says so, as `account_unknown`.

Do one of these before anybody acts on a finding. Both is better.

**Correct the rules**, together with the floor's own reviewers:

```sh
docker compose run --rm -T --no-deps gateway admin rules --tenant $T > rules.json
# edit rules.json: remove "who is this" and "i am not" from denial_terms, the pattern with
# "house|home" from threat_of_violence, "f\\.?i\\.?r\\.?" from the pattern in
# false_legal_threat; "enabled": false switches a rule off
docker compose run --rm -T --no-deps gateway admin set-rules --tenant $T < rules.json
```

What is removed is no longer found when it is meant, either. The new rules apply from the
next call on; earlier versions are kept, and every finding says which one made it. A rule
set that could not run is refused: an unknown rule, or a pattern that is not a valid
expression. Look-around and backreferences in patterns are refused too.

**Turn the judge on.** A language model then reads each finding of a rule marked `judge`
in the rules, which all of the above are, and withdraws the ones that do not hold. In
`deploy/.env`, for Anthropic (OpenAI is the other choice):

```sh
SENTINEL_JUDGE_PROVIDER=anthropic
SENTINEL_JUDGE_MODEL=<model>
SENTINEL_ANTHROPIC_API_KEY=...
SENTINEL_MODEL_PRICING=<model>=<paise per million tokens in>/<out>
PIPELINE_EXTRAS=google,opus,anthropic   # with Sarvam: sarvam,opus,anthropic
```

Then `docker compose build pipeline && docker compose up -d --wait`. What borrowers say is
sent to that company (OPEN-4). The judge has not been measured on real calls either: have
people review its first findings too.

## Looking after it

**Every day, look for PCs with a wrong clock.** The portal's fleet page shows them in the
Clock column; nothing else draws attention to them. Their calls are recorded and transcribed,
but from two minutes off the rule on calling hours is not applied, and the call says so.
Windows sets the clock itself if "Set time automatically" is on and the PC can reach a time
server. Agents should not be allowed to change it: by default an ordinary Windows user
cannot.

**Every day, look for calls that were given up on.** The pipeline retries a call for
about an hour and a half. After a longer outage of the speech provider, or with a wrong
key, the calls stay in the portal without a transcript and without findings, which is not
the same as having none. When the cause is fixed, hand them back:

```sh
docker compose run --rm --no-deps gateway admin requeue-calls --tenant $T
```

It prints how many calls that was. `0 calls requeued` is the normal answer.

**Back up** the database, the recordings and `deploy/pki`:

```sh
docker compose exec -T postgres sh -c 'pg_dump -Fc -U "$POSTGRES_USER" "$POSTGRES_DB"' > sentinel.dump
docker run --rm -v sentinel_objectstore-data:/data:ro -v "$PWD:/out" pgvector/pgvector:pg16 \
  tar czf /out/recordings.tgz --xattrs --xattrs-include='*' -C /data .
sudo cp -a deploy/pki deploy/.env /somewhere/else/
```

`--xattrs` matters: the store keeps who may read the bucket in extended attributes.

**Restore** onto a new machine, after steps 1 to 5 and with the old `deploy/.env` and
`deploy/pki` in place:

```sh
docker compose up -d --wait postgres
docker compose exec -T postgres sh -c 'dropdb -U "$POSTGRES_USER" --force "$POSTGRES_DB" && createdb -U "$POSTGRES_USER" "$POSTGRES_DB" && pg_restore -U "$POSTGRES_USER" -d "$POSTGRES_DB" --exit-on-error' < sentinel.dump
docker compose create objectstore
docker run --rm -v sentinel_objectstore-data:/data -v "$PWD:/in:ro" pgvector/pgvector:pg16 \
  tar xzf /in/recordings.tgz --xattrs --xattrs-include='*' -C /data
docker compose up -d --wait
```

**Upgrade.** Desktops keep calls on disk while the gateway is away and send them after:

```sh
git pull && docker compose build gateway pipeline && docker compose run --rm migrate && docker compose up -d --wait
```

**Change how calls are detected.** Desktops pick it up at their next heartbeat:

```sh
docker compose run --rm --no-deps gateway admin set-policy --tenant $T --json '{"vad":{"hangup_silence_ms":15000}}'
```

The same command with `{"idle_signout_minutes":0}` stops desktops from signing out an agent
who has not touched the PC for 30 minutes. Nothing is recorded while nobody is signed in.

**Delete old recordings.** Nothing is deleted until you schedule it. This shows what would
go; the periods are placeholders nobody has agreed with a bank (OPEN-6). Add
`retention --commit` at the end to do it.

```sh
docker compose run --rm --build retention
```

`--build` matters after an upgrade: this job has an image of its own, which the upgrade
commands above do not build.

**Change or remove somebody.** An administrator does it in the portal, under *Users and
roles*: another role or team, or *Suspend*. Suspended people keep their row, because their
calls belong to it, and *Reactivate* lets them back in. The same from the server, which is
also the way to add people:

```sh
docker compose run --rm --no-deps gateway admin add-user --tenant $T --role agent --name "Asha" --email asha@example.com --team "North"
docker compose run --rm --no-deps gateway admin users --tenant $T
```

`add-user` sets the role, the name and the team to what you give, so without `--team` the
person ends up in none. It prints what it did: `invited`, `changed` or `added`. `users`
lists everybody with their uid and the address they sign in with.

Both ways apply from the person's next request, also when they are signed in already. A
live floor view that is open closes within seconds, and a suspended agent's desktop stops
recording at its next heartbeat, within half a minute.

`add-user --email` changes nothing and says why in these cases:

- *The address of somebody here is not known.* Addresses are kept since migration 0012,
  from each person's next use of Sentinel. Until then the command cannot tell whether you
  mean one of them. Find the person with `users` and give `--uid` in place of `--email`, or
  add `--new-account` if it is somebody new.
- *The account with this address is suspended.* Give `--uid` to let the same person back
  in, or `--new-account` if the address belongs to somebody else now.
- *Several accounts sign in with this address.* Give `--uid`.

If somebody's account was deleted and made again at Google, Sentinel does not know the new
one and refuses it, although the address is the same. `--email` with `--new-account`
suspends the old account and invites the new one.

After upgrading from a version without `users`, look through its list once. `invited` or
`ignored` beside somebody who has long been signed in is a change that said `ok` and never
took effect. Give the command for that person again.

**Remove a machine.** Revoke it in the portal, under devices. It stops recording at its
next contact with the server.

## What has been tested

`bash deploy/smoke/run.sh` starts this same stack and drives it over TLS: enrolment,
client certificates, sign-in, a dropped connection, a call cut by silence and its
continuation, transcripts, compliance findings, a second customer who sees nothing, a
policy change, a certificate renewal and a revoked desktop. It needs no accounts. The
backup and restore above were also run once, by hand, against that stack.

It uses stand-ins for Google sign-in, for speech-to-text and for the language model, and a
test client in place of the Windows program. Not tested: those real services, certbot, and
a VM under the load of a whole floor.
