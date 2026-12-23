"""Runs deploy/smoke/idp.py, the stand-in for Google's sign-in, over HTTPS.

The desktop opens nothing but https:// in the browser, as it should. Usage:
idp_tls.py CERT KEY PORT
"""

import http.server
import runpy
import ssl
import sys
from pathlib import Path

cert, key, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)


class Https(http.server.ThreadingHTTPServer):
    def __init__(self, _address, handler):
        super().__init__(("127.0.0.1", port), handler)

    def finish_request(self, request, client_address):
        # Here, in the connection's own thread, so that one that stalls holds up no other.
        with context.wrap_socket(request, server_side=True) as tls:
            super().finish_request(tls, client_address)

    def handle_error(self, request, client_address):
        print("idp:", client_address, repr(sys.exc_info()[1]), flush=True)


http.server.ThreadingHTTPServer = Https
# Where idp.py keeps its key.
Path("/tmp").mkdir(exist_ok=True)
runpy.run_path(str(Path(__file__).parents[2] / "deploy" / "smoke" / "idp.py"))
