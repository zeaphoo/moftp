#!/usr/bin/env python3
"""S4/S5 pyftpdlib TLS server (explicit AUTH TLS or implicit TLS on connect).

Requires pyOpenSSL (installed alongside pyftpdlib for TLS support).
"""

import argparse
import sys
from pathlib import Path

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers.ftp.control import FTPHandler
from pyftpdlib.handlers.ftps.control import TLS_FTPHandler
from pyftpdlib.servers import FTPServer


class ImplicitTLSHandler(TLS_FTPHandler):
    """Implicit FTPS: TLS handshake immediately upon TCP accept (990 style)."""

    def handle(self):
        self._prot = True
        self.secure_connection(self.ssl_context)

    def handle_ssl_established(self):
        # Send the 220 greeting only after the TLS handshake completes.
        FTPHandler.handle(self)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--root", type=Path, required=True)
    ap.add_argument("--user", default="testuser")
    ap.add_argument("--pass", dest="password", default="testpass")
    ap.add_argument("--cert", type=Path, required=True)
    ap.add_argument("--key", type=Path, required=True)
    ap.add_argument("--mode", choices=["explicit", "implicit"], default="explicit")
    args = ap.parse_args()

    authorizer = DummyAuthorizer()
    authorizer.add_user(args.user, args.password, str(args.root), perm="elradfmwMT")
    base = ImplicitTLSHandler if args.mode == "implicit" else TLS_FTPHandler
    handler = type("ConfiguredTLSHandler", (base,), {
        "authorizer": authorizer,
        "certfile": str(args.cert),
        "keyfile": str(args.key),
        "tls_control_required": args.mode == "implicit",
        "tls_data_required": args.mode == "implicit",
        "banner": f"moftp {args.mode} TLS test server ready",
    })
    server = FTPServer(("127.0.0.1", args.port), handler)
    server.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
