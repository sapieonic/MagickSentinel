"""A stand-in for Google sign-in and Identity Platform, for run.sh only.

It is strict where the real ones are, because that is what makes the test worth running:
a code works once, only with the verifier whose challenge started the sign-in, only with
the client secret, and only at the redirect address it was issued for.
"""

import base64
import hashlib
import json
import secrets
import ssl
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlencode, urlsplit

PROJECT, API_KEY = "sentinel-smoke", "smoke-key"
CLIENT_ID, CLIENT_SECRET = "smoke-client", "smoke-secret"
KEY, CERT = Path("/tmp/key.pem"), Path("/tmp/cert.pem")

codes: dict[str, dict] = {}
refresh_tokens: dict[str, dict] = {}


def b64(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def sign(claims: dict) -> str:
    head = {"alg": "RS256", "kid": "smoke", "typ": "JWT"}
    body = ".".join(b64(json.dumps(part).encode()) for part in (head, claims))
    sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", str(KEY)],
                         input=body.encode(), capture_output=True, check=True).stdout
    return f"{body}.{b64(sig)}"


def identity_token(who: dict) -> dict:
    now = int(time.time())
    claims = {"iss": f"https://securetoken.google.com/{PROJECT}", "aud": PROJECT,
              "sub": "uid-" + who["email"].split("@")[0], "iat": now, "exp": now + 3600,
              "auth_time": now, "email": who["email"], "email_verified": True,
              "firebase": {"tenant": who["tenant"], "sign_in_provider": "google.com"},
              **who.get("claims", {})}
    refresh = secrets.token_urlsafe(24)
    refresh_tokens[refresh] = who
    return {"idToken": sign(claims), "refreshToken": refresh, "expiresIn": "3600"}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status: int, body: dict | None = None, **headers) -> None:
        raw = json.dumps(body or {}).encode()
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        url = urlsplit(self.path)
        q = {k: v[0] for k, v in parse_qs(url.query).items()}
        if url.path == "/jwks":
            return self.reply(200, {"smoke": CERT.read_text()})
        if url.path == "/authorize":
            if q.get("client_id") != CLIENT_ID or q.get("code_challenge_method") != "S256":
                return self.reply(400, {"error": "invalid_request"})
            # login_hint chooses the account, where a person would click on one.
            q.setdefault("login_hint", "agent@a.test")
            code = secrets.token_urlsafe(16)
            codes[code] = q
            return self.reply(302, Location=q["redirect_uri"] + "?" + urlencode(
                {"code": code, "state": q["state"]}))
        self.reply(404)

    def do_POST(self):
        url = urlsplit(self.path)
        raw = self.rfile.read(int(self.headers["Content-Length"])).decode()
        if url.path == "/token":
            form = {k: v[0] for k, v in parse_qs(raw).items()}
            q = codes.pop(form.get("code"), None)
            challenge = b64(hashlib.sha256(form.get("code_verifier", "").encode()).digest())
            if (q is None or challenge != q["code_challenge"]
                    or form["redirect_uri"] != q["redirect_uri"]
                    or form.get("client_secret") != CLIENT_SECRET):
                return self.reply(400, {"error": "invalid_grant", "error_description": "Bad Request"})
            return self.reply(200, {"id_token": q["login_hint"], "access_token": "x"})

        if parse_qs(url.query).get("key") != [API_KEY]:
            return self.reply(400, {"error": {"message": "API key not valid"}})
        if url.path == "/signin":
            body = json.loads(raw)
            email = parse_qs(body["postBody"])["id_token"][0]
            who = {"email": email, "tenant": body["tenantId"]}
            # One account carries custom claims for a second customer, which is how a
            # multi-tenant deployment provisions people.
            if email.startswith("other+"):
                tenant = email.split("+")[1].split("@")[0]
                who = {"email": "other@b.test", "tenant": "smoke-b",
                       "claims": {"tenant_id": tenant, "role": "admin"}}
            return self.reply(200, identity_token(who))
        if url.path == "/refresh":
            who = refresh_tokens.get(parse_qs(raw).get("refresh_token", [""])[0])
            if who is None:
                return self.reply(400, {"error": {"message": "INVALID_REFRESH_TOKEN"}})
            token = identity_token(who)
            return self.reply(200, {"id_token": token["idToken"], "expires_in": "3600",
                                    "refresh_token": token["refreshToken"]})
        self.reply(404)


subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
                "-subj", "/CN=smoke-idp", "-keyout", KEY, "-out", CERT],
               check=True, capture_output=True)


class Https(ThreadingHTTPServer):
    """For the browser on a desktop: the agent opens nothing but https:// in it."""

    def finish_request(self, request, client_address):
        # In the connection's own thread, so that one that stalls holds up no other. The
        # certificate is read each time because run.sh renews it.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain("/tls/fullchain.pem", "/tls/privkey.pem")
        with context.wrap_socket(request, server_side=True) as tls:
            super().finish_request(tls, client_address)


if Path("/tls/fullchain.pem").exists():
    threading.Thread(target=Https(("0.0.0.0", 8443), Handler).serve_forever, daemon=True).start()
ThreadingHTTPServer(("0.0.0.0", 8000), Handler).serve_forever()
