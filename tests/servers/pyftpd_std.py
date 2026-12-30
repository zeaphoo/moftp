#!/usr/bin/env python3
"""S1 standard pyftpdlib server with RFC-3659 MLSD + unix.mode facts in FEAT.

Upstream pyftpdlib 2.2 implements MLSD but omits `MLSD` and `unix.mode*`
from the default FEAT reply, which makes clients fall back to LIST and
prevents lftp from restoring UNIX permissions during `mirror`.
"""

import argparse
import re
import sys
from pathlib import Path

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.filesystems import AbstractedFS
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer


class StandardFS(AbstractedFS):
    def format_mlsx(self, basedir, listing, perms, facts, ignore_err=True):
        # pyftpdlib emits Python's `0o644` for unix.mode; RFC 3659 expects `0644`.
        for line in super().format_mlsx(basedir, listing, perms, facts, ignore_err):
            if isinstance(line, bytes):
                yield re.sub(rb"unix\.mode=0o([0-7]+)", rb"unix.mode=0\1", line)
            else:
                yield re.sub(r"unix\.mode=0o([0-7]+)", r"unix.mode=0\1", line)


class StandardHandler(FTPHandler):
    abstracted_fs = StandardFS

    def __init__(self, conn, server, ioloop=None):
        super().__init__(conn, server, ioloop)
        if self.connected:
            self._current_facts = ["type", "perm", "size", "modify", "unix.mode"]

    def ftp_FEAT(self, line):
        features = {"TVFS", "MLSD"}
        if self.encoding.lower() in ("utf8", "utf-8"):
            features.add("UTF8")
        features.update(
            f for f in ("EPRT", "EPSV", "MDTM", "MFMT", "SIZE") if f in self.proto_cmds
        )
        features.update(self._extra_feats)
        if "MLST" in self.proto_cmds or "MLSD" in self.proto_cmds:
            facts = ";".join(
                fact + ("*" if fact in self._current_facts else "")
                for fact in self._available_facts
            ) + ";"
            features.add("MLST " + facts)
        if "REST" in self.proto_cmds:
            features.add("REST STREAM")
        self.push("211-Features supported:\r\n")
        self.push("".join(f" {x}\r\n" for x in sorted(features)))
        self.respond("211 End FEAT.")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--root", type=Path, required=True)
    ap.add_argument("--user", default="testuser")
    ap.add_argument("--pass", dest="password", default="testpass")
    args = ap.parse_args()

    authorizer = DummyAuthorizer()
    authorizer.add_user(args.user, args.password, str(args.root), perm="elradfmwMT")
    handler = type("ConfiguredStandardHandler", (StandardHandler,), {
        "authorizer": authorizer,
        "banner": "moftp standard test server ready",
    })
    server = FTPServer(("127.0.0.1", args.port), handler)
    server.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
