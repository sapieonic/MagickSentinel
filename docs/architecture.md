# Architecture

Sentinel captures both sides of a collections call at the agent's Windows desktop, ships
them to a server as two separate audio channels, and analyses them there. This document
describes the shape of the system and then explains three design decisions in detail,
because they are the ones that get questioned in every review: why the client is two
processes, why no AI keys live on the endpoint, and why the two audio channels are never
mixed.

## The system

```
┌──────────────────────── Windows endpoint ────────────────────────┐
│                                                                   │
│  SentinelService.exe (SYSTEM)       SentinelAgent.exe (user)      │
│  ├─ updater                         ├─ auth (PKCE + token cache)  │
│  ├─ config sync                     ├─ capture (WASAPI)           │
│  ├─ watchdog          ◄──pipe──►    ├─ detector (state machine)   │
│  ├─ crash reporting                 ├─ encoder (Opus)             │
│  └─ named pipe host                 ├─ spool (SQLCipher)          │
│                                     ├─ uplink (WSS + mTLS)        │
│                                     └─ ui (native window)         │
└───────────────────────────────┬───────────────────────────────────┘
                                │  WSS / HTTPS, mTLS + bearer token
                     ┌──────────▼──────────┐
                     │  API + ingest       │   Go
                     │  gateway            │
                     └──────────┬──────────┘
                                │
               ┌────────────────┼─────────────────┐
               │                │                 │
        ┌──────▼─────┐   ┌──────▼──────┐   ┌──────▼─────┐
        │ Object     │   │ NATS        │   │ Postgres   │
        │ store (S3) │   │ JetStream   │   │ + pgvector │
        └──────┬─────┘   └──────┬──────┘   └──────▲─────┘
               │                │                 │
               └────────►┌──────▼───────────┐─────┘
                         │ Pipeline workers │   Python
                         │ ASR → analysis   │
                         │ → compliance     │
                         └──────────────────┘
                                │
                         ┌──────▼───────┐
                         │ Portal (SPA) │   React
                         └──────────────┘
```

**How much of this exists.** This is a design diagram, not an inventory, but every edge
on it now has code behind it. The gateway runs, issues device certificates from a real
PEM-backed intermediate CA (`server/gateway/internal/ca`), brokers the agent's token
exchange server-side (`internal/api/token.go`), writes audio to S3 (`internal/blob/s3.go`,
defaulting to `ap-south-1`) and publishes `sentinel.call.finalize` from a transactional
outbox (`internal/outbox`, `db/migrations/0007_finalize_outbox.up.sql`). Postgres and its
row-level-security model are real and tested, and the pipeline now connects under it as
`sentinel_pipeline` with concrete storage and object-store implementations rather than
bare `Protocol` interfaces. `SentinelAgent` is no longer a placeholder: it signs in with
PKCE, presents a device certificate backed by a non-exportable CNG key, encodes Opus,
spools under a DPAPI-wrapped key and draws the recording indicator in a native window.
`client/installer/` holds a complete WiX package.

What has not happened is a call recorded on a real Windows PC. The agent's logic runs in
tests against a simulated PC, and the Windows binaries, the service and the installer have
run under Wine, which has neither of the two interfaces that matter most: the one that says
which application is using the microphone, and the one that records what it plays. The
README carries the component-by-component state and is the place to keep it current.

One edge on the diagram is thinner than it looks. The endpoint's OTLP log export is routed
through the gateway rather than to a collector directly — deliberately, since a desktop
should hold no collector credentials — but the gateway has no `/v1/telemetry/otlp` relay
endpoint yet, so those exports currently 404 and are dropped.

Data flows one way through the endpoint: two audio streams are captured, resampled to
16 kHz mono, encoded, framed with a sequence number and a call-relative timestamp,
written to the spool, and uploaded. Nothing is deleted from the spool until the server
acknowledges it. On the server, audio goes to object storage and metadata to Postgres;
the pipeline transcribes, analyses and evaluates compliance rules; the portal and the
widget read the results back through the same gateway.

## Why the client is two processes

The short answer is that a Windows service cannot capture a user's audio.

Windows services run in session 0, which has been isolated from interactive user
sessions since Windows Vista. WASAPI — the audio API Sentinel captures through — is
audio-session scoped, and those sessions belong to the interactive logon session. A
process in session 0 enumerating audio endpoints does not see the user's devices and
cannot open a capture stream on the user's softphone. There is no privilege that fixes
this; it is not a permissions problem but a namespace one.

So capture has to run in the user's session, as the user. That immediately gives up the
things a SYSTEM service is for: it cannot install its own updates, it cannot read
machine-scoped configuration that the user should not be able to edit, it cannot restart
itself after a crash, and it cannot write crash dumps to a location the user cannot
tamper with.

Hence two processes with a clean division:

**`SentinelService.exe`** runs as `LocalSystem`, `Automatic (Delayed Start)`, with
service recovery configured to restart after every failure. It stages and applies
updates, pulls tenant configuration, hosts the named pipe, watchdogs the agent, and ships
crash dumps. It must not touch audio at all — not as a policy preference but because it
cannot.

**`SentinelAgent.exe`** runs in the interactive session, as the logged-in user. It does
capture, call detection, encoding, spooling, upload, and the widget UI. One instance per
session, guarded by a session-scoped named mutex.

The service starts the agent from its session-change notification —
`SERVICE_CONTROL_SESSIONCHANGE` with `WTS_SESSION_LOGON` — rather than from a Run key. A
Run key is a registry value the user can delete in thirty seconds, and this is software
that scores the people it runs next to. On agent crash, the service relaunches with
exponential backoff and counts the restarts into the next heartbeat.

They talk over a named pipe, `\\.\pipe\magickvoice-sentinel-v1`, with a security
descriptor granting full control to `SYSTEM` and administrators, and to `BUILTIN\Users`
reading and writing but not creating further instances of the pipe, carrying
length-prefixed JSON.

One consequence worth spelling out, because it explains an otherwise odd choice
elsewhere: the two processes run as different principals, which is why the spool
encryption key is wrapped with DPAPI at **machine** scope rather than user scope. A
user-scoped wrap would leave one of the two unable to open the file.

### Inside the agent

The agent has three long-lived threads of its own (`client/sentinel-agent/src/`), and the
split is about who may wait for what:

- **Capture** (`audio.rs`, `pipeline.rs`) finds the call, reads the microphone and the application's
  output, encodes, and writes to the spool. It never waits for the network. While nobody is
  on a call it has no stream open and no encoder allocated; it asks Windows a few times a
  second whether an application is using a microphone, and sleeps.
- **Network** (`agent.rs`) does everything that can be slow: sign-in, token refresh, policy,
  heartbeats and the upload. It also owns the order in which things happen: capture stops,
  and says so, before the spool is flushed, before the tokens go, before the session ends.
- **Main** (`ui.rs`) runs the widget, a native window, and the end of the process, so that a call is closed
  properly at logoff even if the network thread is stuck in a request.

Capture and network share the spool file and one lock, held for database work only. Audio
is therefore on disk within about a second of being complete, whatever the network does.

Any application that holds the microphone may be on a call: a softphone, a browser tab, a
meeting. That is the one sign they all give, and it opens the streams. Speech confirms it:
the other side's, or the agent's while the application is also playing. Until then nothing
is written, and if nothing confirms it, what was heard is thrown away. A policy can name the
applications to record, or some never to.

An agent that loses its recording indicator, or whose capture thread fails, exits, and the
service starts another. Neither may continue in a state that looks healthy.

A record begins about a second before the first word and ends with a hangup, or after ten
seconds of silence on the agent's microphone. The other party may well go on talking after
that: a borrower can speak for minutes while the agent only listens. What they say is held
in memory and becomes a new record, which names the one before it in `continues_call_id`:

- when the agent speaks again, and then the record carries on from there;
- when the conversation ends without that, as a short record of the last words. It is cut
  where the application released the microphone or stopped playing, so that nothing the
  agent says to the room afterwards is in it;
- when five minutes are held, so that none of a longer monologue is lost.

Sign-out closes what is held in the name of the person it was captured for. If the device
has been revoked it is dropped.

If the application stopped playing for three seconds while the agent was quiet too, the
conversation is over and what comes next is another call, not linked. That is how two
calls are told apart in a dialer that never releases the microphone, even when the second
follows within the ten seconds. So it is if another application takes the microphone.

## Why no AI keys live on the endpoint

Every model invocation is server-side. No endpoint holds a provider API key, and no
endpoint talks to a model provider directly. This is not a deployment convenience; there
are four separate reasons, and the fourth is the one that matters commercially.

**Key security.** A key shipped to 200 desktops is a key that has been published. It sits
in a binary or a configuration file on machines that agents have physical access to, that
leave the building in laptop bags, and that are re-imaged by people who keep copies.
Rotating it means redeploying to the whole fleet. There is no version of endpoint key
distribution that survives a bank's security review.

**Per-tenant cost accounting.** Sentinel is multi-tenant, and model spend is the
dominant variable cost. Attributing that spend correctly requires the invocation to
happen somewhere the tenant is known from a verified identity rather than asserted by a
client. Server-side invocation is also what makes the cost controls enforceable at all:
per-tenant monthly budgets with alerts at 70% and 90%, a per-call token ceiling, skipping
analysis for calls under 15 seconds, and a kill switch that drops to tier-1 rules only
when spend spikes. None of those can be enforced by a client that holds its own key.

The accounting is one row in `model_spend` for every use of a model: analysis and judge,
re-runs, and answers that were rejected. The budget is the sum of this month's rows. A
model with no configured price is stored without a cost, and logged as an error each time,
so it is missing from the total rather than counted as free. The judge runs on the calls
tier 1 flagged and on a random sample of the rest (`judge_sample_pct`, 5 by default), which
stops first when a tenant passes 90% of its budget.

**Model swaps without redeploying 200 desktops.** Providers get replaced, prompts get
tuned, a model version is deprecated with three months' notice. Server-side, that is a
configuration change — prompts and rule sets are stored in Postgres, versioned, with an
active-version pointer per tenant, so changing one creates a new version rather than
mutating the old. Client-side, every one of those is an MSI rollout through the
customer's SCCM or Intune, scheduled against a floor that runs three shifts. The
difference between a config change and a fleet rollout is the difference between
improving the product weekly and improving it quarterly.

**A single auditable log of every prompt and response.** This is the one that decides
deals. A bank asks how a specific compliance flag was decided on a specific call. With
server-side invocation there is one place that holds the prompt version, the model
version, the transcript span that was sent, and the verdict that came back — and the
schema requires the judge to return the transcript span it relied on, with an upheld
verdict lacking a span discarded rather than stored
(`server/pipeline/sentinel_pipeline/compliance/judge.py`). The answer is a record.

With endpoint invocation, the answer is that the flag was produced on a desktop that has
since been re-imaged, by a model version nobody recorded, from a prompt that may or may
not have been the current one. That is not an answer a bank accepts, and a compliance
product that cannot explain its own conclusions is not a compliance product.

## Why the two channels are never mixed

Sentinel captures two independent streams and keeps them separate end to end:

| Channel | Source | Contains |
|---|---|---|
| `0` (`far`) | Render loopback | The borrower's voice |
| `1` (`near`) | Microphone capture | The agent's voice |

They are never summed into a mono recording. Not on the endpoint, not in the spool, not
in the wire protocol — the frame header carries a channel byte
(`contracts/wire.md`, `client/sentinel-core/src/protocol.rs`) — not in object storage,
where `blob.SegmentKey` includes the channel, and not in the database, where
`media_segments` and `transcripts` are both keyed by `(call_id, channel)`.

The reason is speaker attribution. A mono recording of a two-party call requires
diarization: a model that partitions the audio into speakers and guesses which is which.
Diarization is a source of errors, and its errors are the expensive kind. It confuses
speakers during overlapping speech, which on a collections call is precisely the moment
you care about — the interruption, the raised voice, the threat talked over. It performs
worse on short turns, worse on telephony-band audio, and worse on code-mixed speech, all
three of which describe every call this product will ever see.

With separate channels the speaker is known, not inferred. Channel 1 is the agent because
it came from the agent's microphone. There is no confidence score attached to that fact
and no failure mode.

That is not an incremental quality improvement; it is what makes several features
possible at all. Conduct rules apply to the agent and not to the borrower — flagging a
borrower's own swearing as `abusive_language` would flood the compliance queue with
noise and destroy trust in the tool within a week — and the rule engine can only make
that distinction because it knows which channel it is reading
(`server/pipeline/sentinel_pipeline/compliance/engine.py`). Per-speaker sentiment, and
the open-minus-close delta that supervisors actually use, needs two curves. Talk ratio
and interruption counts need to know who was talking. Each of these would be a derived
guess on a mono recording.

There is no diarization step in this pipeline and there must never be one. Where the two
channels are brought back together — `transcriptTurns` in
`server/gateway/internal/store/queries.go`, which merges them into one time-ordered
transcript for display — the speaker travels with the turn rather than being recomputed.

Two implementation details keep this true in practice. Both channels derive their
timestamps from a single call-scoped monotonic clock, because channel drift breaks
transcript alignment and therefore breaks the evidence spans that compliance flags depend
on. And when the audio engine reports a glitch gap
(`AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`), silence is inserted rather than the gap being
closed up, so a dropout on one channel does not shift everything after it relative to the
other.
