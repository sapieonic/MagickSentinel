"""The desktop's and the portal's side of the smoke test. Run by run.sh.

It speaks what the Windows agent speaks: a CSR and an enrolment token, PKCE through the
gateway's token endpoint, TLS 1.3 with the issued certificate, and Opus over the ingest
socket framed as contracts/wire.md describes. Speech is tones. The stand-in transcriber
knows what each tone "says", so a transcript is right only if the right audio arrived.
"""

import base64
import hashlib
import json
import math
import os
import secrets
import ssl
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import wave
from array import array
from datetime import datetime, timedelta, timezone
from pathlib import Path

import boto3
import opuslib
from botocore.exceptions import ClientError
from websockets.exceptions import ConnectionClosed, InvalidStatus
from websockets.sync.client import connect

BASE = os.environ["BASE"]
STATE = Path("/state")
CA, CERT, KEY = STATE / "ca.pem", STATE / "device.pem", STATE / "device.key"
REDIRECT = "http://127.0.0.1:49712/callback"
FAR, NEAR = 0, 1
RATE = 16_000

SAYS = {line: int(hz) for hz, line in json.loads(os.environ["SMOKE_ASR_SCRIPT"]).items()}
INTRO, HELLO, DENIAL, DISCLOSURE, OKAY, BLUNT, THREAT = SAYS


# ------------------------------------------------------------------------------ helpers


def check(what: str, ok: object, detail: object = "") -> None:
    print(("  ok    " if ok else "  FAIL  ") + what, flush=True)
    if not ok:
        print(f"        {detail}", flush=True)
        sys.exit(1)


def tls(device: bool) -> ssl.SSLContext:
    ctx = ssl.create_default_context(cafile=str(CA))
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    if device:
        ctx.load_cert_chain(CERT, KEY)
    return ctx


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


def http(method, url, *, token=None, body=None, form=None, device=False):
    headers, data = {}, None
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"], data = "application/json", json.dumps(body).encode()
    if form is not None:
        data = urllib.parse.urlencode(form).encode()
    if url.startswith("/"):
        url = BASE + url
    opener = urllib.request.build_opener(
        NoRedirect, urllib.request.HTTPSHandler(context=tls(device)))
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with opener.open(request, timeout=20) as r:
            status, raw, got = r.status, r.read(), r.headers
    except urllib.error.HTTPError as e:
        status, raw, got = e.code, e.read(), e.headers
    try:
        return status, json.loads(raw) if raw else None, got
    except ValueError:
        return status, raw.decode(errors="replace"), got


def exchange(email, *, wrong_verifier=False, **extra):
    """The PKCE sign-in: a trip to the provider, then the code to the gateway."""
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
    client = os.environ["SENTINEL_OIDC_CLIENT_ID"]
    _, _, headers = http("GET", "http://idp:8000/authorize?" + urllib.parse.urlencode({
        "response_type": "code", "client_id": client, "redirect_uri": REDIRECT,
        "scope": "openid email profile", "state": "s", "login_hint": email,
        "code_challenge": challenge.rstrip(b"=").decode(), "code_challenge_method": "S256"}))
    code = urllib.parse.parse_qs(urllib.parse.urlsplit(headers["Location"]).query)["code"][0]
    return http("POST", "/v1/oauth/token", form={
        "grant_type": "authorization_code", "code": code, "redirect_uri": REDIRECT,
        "client_id": client, "code_verifier": "x" * 43 if wrong_verifier else verifier, **extra})


def sign_in(email):
    status, body, _ = exchange(email)
    check(f"{email.split('+')[0]} signs in", status == 200, (status, body))
    return body


def ulid() -> tuple[str, bytes]:
    raw = struct.pack(">Q", int(time.time() * 1000))[2:] + secrets.token_bytes(10)
    n, text = int.from_bytes(raw, "big"), ""
    for _ in range(26):
        text = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"[n & 31] + text
        n >>= 5
    return text, raw


def as_uuid(call_id: bytes) -> str:
    return str(uuid.UUID(bytes=call_id))


# ------------------------------------------------------------------------------- a call


def tones(lines, seconds):
    """One side of a call as samples: each line is its tone, for as long as it takes to say."""
    pcm = array("h", bytes(2 * RATE * seconds))
    for start, line in lines:
        for i in range(int(RATE * 0.4 * len(line.split()))):
            pcm[start * RATE + i] = int(9_000 * math.sin(2 * math.pi * SAYS[line] * i / RATE))
    return pcm


class Call:
    """One record: lines spoken at given seconds, encoded as the desktop encodes them."""

    def __init__(self, *lines, seconds, at, reason, continues=None, foreign=()):
        self.id, self.raw = ulid()
        self.seconds, self.at, self.reason = seconds, at, reason
        self.continues, self.foreign = continues, foreign
        pcm = {channel: tones([(start, line) for start, c, line in lines if c == channel], seconds)
               for channel in (FAR, NEAR)}
        self.records = []
        for channel, samples in pcm.items():
            encoder = opuslib.Encoder(RATE, 1, opuslib.APPLICATION_VOIP)
            for seq in range(seconds):
                payload = b""
                for frame in range(50):
                    first = seq * RATE + frame * 320
                    packet = encoder.encode(samples[first:first + 320].tobytes(), 320)
                    payload += struct.pack("<H", len(packet)) + packet
                flags = 1 if channel == FAR and seq in foreign else 0
                self.records.append(struct.pack("<BBBBIQ16sH", 1, channel, flags, 0, seq,
                                                seq * 1000, self.raw, len(payload)) + payload)

    def start(self, uid, device_id):
        message = {"t": "call.start", "call_id": self.id, "started_at": stamp(self.at),
                   "user_uid": uid, "device_id": device_id, "tier": "A", "account_ref": "LN-88213",
                   "dialer_call_id": None, "direction": "outbound", "codec": "opus", "rate": RATE}
        if self.continues:
            message["continues_call_id"] = self.continues.id
        return json.dumps(message)

    def end(self):
        last = self.seconds - 1
        return json.dumps({"t": "call.end", "call_id": self.id, "reason": self.reason,
                           "ended_at": stamp(self.at + timedelta(seconds=self.seconds)),
                           "last_seq": {"0": last, "1": last}})


def stamp(t: datetime) -> str:
    return t.strftime("%Y-%m-%dT%H:%M:%S.") + f"{t.microsecond // 1000:03d}Z"


def ingest(token):
    return connect("wss" + BASE.removeprefix("https") + "/v1/ingest", ssl=tls(True),
                   subprotocols=["sentinel.v1"],
                   additional_headers={"Authorization": f"Bearer {token}"})


def read_until(ws, wanted, timeout=15):
    deadline = time.time() + timeout
    while True:
        message = json.loads(ws.recv(timeout=max(0.1, deadline - time.time())))
        if message["t"] == "call.error":
            check("no call.error", False, message)
        if wanted(message):
            return message


def acked(call, through):
    """True once every channel in ``through`` is acknowledged that far, in any order."""
    waiting = dict(through)

    def seen(m):
        if m["t"] == "ack" and m["call_id"] == call.id:
            if m["through_seq"] >= waiting.get(m["channel"], math.inf):
                del waiting[m["channel"]]
        return not waiting
    return seen


def send(ws, call, records):
    for i in range(0, len(records), 10):
        ws.send(b"".join(records[i:i + 10]))


# ------------------------------------------------------------------------------- phases


def main_phase(tenant_b, enrolment_token):
    print("The server, seen by a machine with no certificate")
    status, body, _ = http("GET", "/healthz")
    check("TLS 1.3, and the process is alive", status == 200, (status, body))
    status, body, _ = http("GET", "/readyz")
    check("the database and the object store are reachable", status == 200, (status, body))
    for path in ("/", "/calls"):
        status, body, _ = http("GET", path)
        check(f"the portal is served at {path}", status == 200 and '<div id="root"' in body,
              (status, str(body)[:200]))
    check("an API route without a token is 401", http("GET", "/v1/calls")[0] == 401)

    print("Enrolment")
    subprocess.run(["openssl", "req", "-new", "-newkey", "ec", "-pkeyopt",
                    "ec_paramgen_curve:P-256", "-nodes", "-sha256", "-keyout", KEY,
                    "-out", STATE / "device.csr", "-subj", "/O=MagickVoice Sentinel/CN=smoke-machine"],
                   check=True, capture_output=True)
    request = {"enrollment_token": enrolment_token, "csr_pem": (STATE / "device.csr").read_text(),
               "machine_guid": "smoke-machine", "hw_fingerprint": "smoke-hw",
               "os_build": "10.0.22631", "capture_tier": "A", "agent_version": "0.0.0-smoke"}
    status, body, _ = http("POST", "/v1/devices/enroll", body=request)
    check("a token and a CSR get a certificate", status == 201, (status, body))
    CERT.write_text(body["certificate_pem"])
    device = body["device_id"]
    status, body, _ = http("POST", "/v1/devices/enroll", body=request)
    check("the token does not work twice", status == 401, (status, body))

    print("Sign-in")
    session = sign_in("agent@a.test")
    agent = session["id_token"]
    status, body, _ = exchange("agent@a.test", wrong_verifier=True)
    check("a stolen code is no use without its verifier",
          status == 400 and body["error"] == "invalid_grant", (status, body))
    status, body, _ = exchange("agent@a.test", client_secret="anything")
    check("a desktop that sends a client secret is refused", status in (400, 401), (status, body))
    stranger = sign_in("stranger@a.test")["id_token"]
    status, body, _ = http("GET", "/v1/calls", token=stranger)
    check("an account nobody added gets 403 user_not_provisioned",
          status == 403 and "user_not_provisioned" in json.dumps(body), (status, body))
    status, body, _ = http("POST", "/v1/oauth/token", form={
        "grant_type": "refresh_token", "refresh_token": session["refresh_token"]})
    check("the session refreshes", status == 200, (status, body))
    agent = body["id_token"]
    status, body, _ = http("POST", "/v1/sessions", token=agent, device=True)
    check("a session opens", status == 200 and body["user"]["role"] == "agent", (status, body))
    uid = body["user"]["firebase_uid"]

    print("The device certificate")
    status, body, _ = http("GET", "/v1/policy", token=agent)
    check("policy without it is refused", status in (401, 403), (status, body))
    status, body, _ = http("GET", "/v1/policy", token=agent, device=True)
    check("policy with it is served", status == 200, (status, body))
    # The desktop's own default is 10 s, so an unset value is right and any other is not.
    check("nothing overrides the 10 s silence rule",
          body.get("vad", {}).get("hangup_silence_ms", 10_000) == 10_000, body)
    beat = heartbeat(agent, device)
    check("a heartbeat reports the same policy version", beat["policy_version"] == body["version"],
          (beat, body["version"]))
    try:
        ws = connect("wss" + BASE.removeprefix("https") + "/v1/ingest", ssl=tls(False),
                     subprotocols=["sentinel.v1"],
                     additional_headers={"Authorization": f"Bearer {agent}"})
        ws.recv(timeout=5)
        check("ingest without it is refused", False)
    except (InvalidStatus, ConnectionClosed):
        check("ingest without it is refused", True)

    print("Calls")
    # Eleven in the morning yesterday, in India: inside calling hours on any day.
    start = (datetime.now(timezone.utc) - timedelta(days=1)).replace(
        hour=5, minute=30, second=0, microsecond=0)
    # A neighbour answers, then the agent goes quiet for ten seconds and the desktop
    # closes the record. The agent comes back and says too much.
    part1 = Call((1, FAR, HELLO), (3, NEAR, INTRO), (16, FAR, DENIAL),
                 seconds=32, at=start, reason="silence")
    part2 = Call((1, NEAR, DISCLOSURE), (9, FAR, OKAY), seconds=20,
                 at=start + timedelta(seconds=55), reason="hangup", continues=part1)
    # No introduction at all, and a video playing on the agent's speakers. Late enough
    # for the one-minute window on stating a purpose to have closed.
    rude = Call((1, FAR, HELLO), (3, NEAR, BLUNT), (40, FAR, THREAT), seconds=75,
                at=start + timedelta(minutes=40), reason="hangup", foreign=range(38, 75))
    # From a PC whose clock is two days and eleven hours fast: ten in the evening, there.
    fast = Call((1, FAR, HELLO), (3, NEAR, INTRO), seconds=14,
                at=start + timedelta(days=3, hours=11), reason="hangup")
    with ingest(agent) as ws:
        ws.send(part1.start(uid, device))
        send(ws, part1, part1.records)
        read_until(ws, acked(part1, {FAR: 31, NEAR: 31}))
        ws.send(part1.end())
        check("a call cut by silence is acknowledged to its last second", True)
    with ingest(agent) as ws:
        ws.send(part2.start(uid, device))
        far = [r for r in part2.records if r[1] == FAR]
        send(ws, part2, far[:12])
        read_until(ws, acked(part2, {FAR: 11}))
    with ingest(agent) as ws:  # the network dropped
        ws.send(part2.start(uid, device))
        at = read_until(ws, lambda m: m["t"] == "resume")["acked"]
        check("after a dropped connection the server says where to resume", at.get("0") == 11, at)
        # A few of them again: a replay must not be stored twice.
        send(ws, part2, [r for r in part2.records if r[1] == NEAR] + far[8:])
        read_until(ws, acked(part2, {FAR: 19, NEAR: 19}))
        ws.send(part2.end())
        ws.send(rude.start(uid, device))
        send(ws, rude, rude.records)
        read_until(ws, acked(rude, {FAR: 74, NEAR: 74}))
        ws.send(rude.end())
        ws.send(fast.start(uid, device))
        send(ws, fast, fast.records)
        read_until(ws, acked(fast, {FAR: 13, NEAR: 13}))
        ws.send(fast.end())
        ws.send(json.dumps({"t": "heartbeat", "sent_at": stamp(datetime.now(timezone.utc)),
                            "capture_state": "SIGNED_IN", "spool_depth": 0}))
        read_until(ws, lambda m: m["t"] == "heartbeat.ack")

    print("What the compliance officer sees")
    officer = sign_in("officer@a.test")["id_token"]
    one, two, three, ahead = (wait_for(officer, c) for c in (part1, part2, rude, fast))
    check("part one's transcript is what was said, by whom, in order",
          [(t["speaker"], t["text"]) for t in one["transcript"]]
          == [("borrower", HELLO), ("agent", INTRO), ("borrower", DENIAL)], one["transcript"])
    check("the two parts are linked both ways",
          two["continues_call_id"] == one["id"] and one["continued_by_call_id"] == two["id"],
          (one.get("continued_by_call_id"), two.get("continues_call_id")))
    check("part two is analysed", two.get("summary"), two)
    fired = [{f["rule_id"] for f in call["flags"]} for call in (one, two, three)]
    opening = {"missing_identification", "no_purpose_disclosure"}
    check("part one has no findings", not fired[0], one["flags"])
    check("part two is not flagged for an introduction made in part one",
          not fired[1] & opening, two["flags"])
    check("part two is not a second call to the borrower",
          {"rule_id": "repeat_contact", "reason": "judged_on_earlier_record"}
          in two["rules_skipped"], two["rules_skipped"])
    check("part two IS flagged for telling the neighbour, whom part one identified",
          "third_party_disclosure" in fired[1], two["flags"])
    disclosure = next(f for f in two["flags"] if f["rule_id"] == "third_party_disclosure")
    check("and only after the judge reviewed it, because it rests on both parts",
          disclosure["cross_record"] and disclosure["tier"] == 2
          and not disclosure["needs_review"], disclosure)
    check("the call with no introduction is flagged", opening <= fired[2], three["flags"])
    check("audio marked as not the call's is stored and never transcribed",
          THREAT not in json.dumps(three["transcript"]) and not fired[2] & {
              "threat_of_violence", "abusive_language"}, three["transcript"])
    check("a call sent a day late is judged on its own time",
          not one["clock_fault"] and "outside_call_hours" not in json.dumps(one["rules_skipped"]), one)
    check("a call from a PC with a wrong clock is transcribed, and not judged on its hour",
          ahead["clock_fault"] == "future" and len(ahead["transcript"]) == 2 and not ahead["flags"]
          and {"rule_id": "outside_call_hours", "reason": "clock_wrong"} in ahead["rules_skipped"], ahead)
    queue, cursor = [], ""
    while cursor is not None:
        _, page, _ = http("GET", f"/v1/compliance/flags?limit=1&cursor={cursor}", token=officer)
        queue, cursor = queue + page["items"], page.get("next_cursor")
    check("the flag queue lists them, a page at a time",
          {f["call_id"] for f in queue} == {two["id"], three["id"]}
          and sorted(f["id"] for f in queue) == sorted(f["id"] for c in (two, three) for f in c["flags"]),
          queue)

    print("Who else sees it")
    status, mine, _ = http("GET", "/v1/me/calls", token=agent)
    check("the agent sees their own four", status == 200 and len(mine["items"]) == 4, mine)
    check("the agent does not get the flag queue",
          http("GET", "/v1/compliance/flags", token=agent)[0] == 403)
    other = sign_in(f"other+{tenant_b}@b.test")["id_token"]
    status, theirs, _ = http("GET", "/v1/calls", token=other)
    check("another customer's admin sees no calls", status == 200 and theirs["items"] == [], theirs)
    check("nor any call by its id", http("GET", f"/v1/calls/{two['id']}", token=other)[0] == 404)
    status, body, _ = http("GET", "/v1/policy", token=other, device=True)
    check("nor can they use this customer's device", status == 403, (status, body))

    print("The object store")
    s3 = boto3.client("s3", endpoint_url=os.environ["S3_ENDPOINT"], region_name=os.environ["S3_REGION"],
                      aws_access_key_id=os.environ["S3_KEY"], aws_secret_access_key=os.environ["S3_SECRET"])
    bucket = os.environ["S3_BUCKET"]
    stored = [o["Key"] for page in s3.get_paginator("list_objects_v2").paginate(Bucket=bucket)
              for o in page.get("Contents", [])]
    # Counted, foreign ones included: one object per second per channel, none lost, none twice.
    check("every second of every call is stored once", len(stored) == 2 * (32 + 20 + 75 + 14),
          len(stored))
    for what, call in {
        "delete the bucket": lambda: s3.delete_bucket(Bucket=bucket),
        "change who may read it": lambda: s3.put_bucket_policy(Bucket=bucket, Policy=json.dumps(
            {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": "*",
             "Action": "s3:GetObject", "Resource": f"arn:aws:s3:::{bucket}/*"}]})),
        "create another": lambda: s3.create_bucket(Bucket="somewhere-else"),
    }.items():
        try:
            call()
            check(f"the application cannot {what}", False)
        except ClientError as e:
            check(f"the application cannot {what}", e.response["Error"]["Code"] == "AccessDenied", e)

    (STATE / "state.json").write_text(json.dumps({
        "device": device, "uid": uid, "policy_version": beat["policy_version"], "serial": serial()}))


def heartbeat(token, device, slow=timedelta()):
    status, body, _ = http("POST", "/v1/heartbeat", token=token, device=True, body={
        "device_id": device, "capture_state": "SIGNED_IN", "capture_tier": "A",
        "os_build": "10.0.22631", "agent_version": "0.0.0-smoke", "spool_depth": 0,
        "sent_at": stamp(datetime.now(timezone.utc) - slow)})
    check("a heartbeat is accepted", status == 200, (status, body))
    return body


def wait_for(token, call, timeout=90):
    deadline = time.time() + timeout
    while True:
        status, body, _ = http("GET", f"/v1/calls/{as_uuid(call.raw)}", token=token)
        if status == 200 and body["status"] in ("complete", "failed"):
            check(f"a {call.seconds} s call is processed", body["status"] == "complete", body)
            return body
        if time.time() > deadline:
            check(f"a {call.seconds} s call is processed", False, (status, body))
        time.sleep(1)


def serial() -> int:
    host, port = urllib.parse.urlsplit(BASE).hostname, urllib.parse.urlsplit(BASE).port
    pem = ssl.get_server_certificate((host, port), ca_certs=str(CA))
    out = subprocess.run(["openssl", "x509", "-noout", "-serial"], input=pem.encode(),
                         capture_output=True, check=True).stdout
    return int(out.decode().strip().split("=")[1], 16)


def policy_phase():
    """After run.sh has changed the policy and installed a new server certificate."""
    state = json.loads((STATE / "state.json").read_text())
    agent = sign_in("agent@a.test")["id_token"]
    beat = heartbeat(agent, state["device"])
    check("the next heartbeat carries a newer policy version",
          beat["policy_version"] > state["policy_version"], (beat, state))
    _, body, _ = http("GET", "/v1/policy", token=agent, device=True)
    check("and the policy has the new settings",
          body["version"] == beat["policy_version"] and body["vad"]["hangup_silence_ms"] == 15_000
          and body["softphone"]["process_names"] == ["dialer.exe"], body)

    deadline = time.time() + 60
    while serial() == state["serial"] and time.time() < deadline:
        time.sleep(2)
    check("a renewed server certificate is served without a restart", serial() != state["serial"])

    admin = sign_in("admin@a.test")["id_token"]
    heartbeat(agent, state["device"], slow=timedelta(hours=3))
    _, body, _ = http("GET", "/v1/admin/devices", token=admin)
    check("the fleet shows an admin which PC's clock is wrong",
          abs(body["items"][0]["clock_offset_ms"] - 3 * 3_600_000) < 60_000, body)
    status, body, _ = http("POST", f"/v1/admin/devices/{state['device']}/revoke", token=admin, body={})
    check("an admin revokes the desktop", status in (200, 204), (status, body))
    status, body, _ = http("GET", "/v1/policy", token=agent, device=True)
    check("a revoked desktop is refused", status == 403, (status, body))
    try:
        with ingest(agent) as ws:
            ws.recv(timeout=5)
        check("and cannot send calls", False)
    except InvalidStatus as e:
        check("and cannot send calls", e.response.status_code == 403, e)
    except ConnectionClosed as e:
        check("and cannot send calls", e.rcvd and e.rcvd.code == 4403, e)


def wav_phase():
    """A call for a real desktop to replay: introduction, a debt, a goodbye."""
    seconds = 75
    for name, lines in {"near": [(3, INTRO), (40, DISCLOSURE)], "far": [(1, HELLO), (55, OKAY)]}.items():
        with wave.open(str(STATE / f"{name}.wav"), "wb") as out:
            out.setparams((1, 2, RATE, 0, "NONE", ""))
            out.writeframes(tones(lines, seconds).tobytes())


{"main": main_phase, "policy": policy_phase, "wav": wav_phase,
 "token": lambda email: print(exchange(email)[1]["id_token"])}[sys.argv[1]](*sys.argv[2:])
